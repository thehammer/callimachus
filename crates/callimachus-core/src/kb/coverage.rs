//! The coverage join: static code map × facts × evidence runs → [`Snapshot`].
//!
//! Pure and deterministic: no I/O, sorted collections only.

use std::collections::{BTreeMap, BTreeSet};

use crate::corrections::FactRecord;
use crate::corrections::address::{apply_mask, parse_address};

use super::code_map::{CodeFunction, CodeMap, extent};
use super::condition::{Condition, INPUT_VAR};
use super::config::{ANY_STATE, KbConfig};
use super::evidence::{EvidenceRun, Watch};
use super::snapshot::*;

/// Gap (bytes) above which executed hidden pcs start a new region.
pub const REGION_GAP: u64 = 0x20;
/// Entering edges kept per routine or region.
pub const MAX_ENTERED_FROM: usize = 8;

/// A current fact with its anchor entity ids.
#[derive(Debug, Clone)]
pub struct FactInput {
    pub fact: FactRecord,
    pub anchors: Vec<String>,
}

/// A static edge of the corpus graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StaticEdge {
    pub from: String,
    pub kind: String,
    pub to: String,
}

/// A registered run: verified, or not with a reason.
#[derive(Debug, Clone)]
pub enum RunInput {
    Resolved(Box<EvidenceRun>),
    Unresolved {
        id: String,
        path: String,
        reason: String,
    },
}

impl RunInput {
    pub fn id(&self) -> &str {
        match self {
            RunInput::Resolved(r) => &r.id,
            RunInput::Unresolved { id, .. } => id,
        }
    }
}

pub struct JoinInput<'a> {
    pub corpus_id: &'a str,
    pub code: &'a CodeMap,
    pub facts: &'a [FactInput],
    pub edges: &'a [StaticEdge],
    pub config: &'a KbConfig,
    pub runs: &'a [RunInput],
    pub address_mask: Option<u64>,
    pub input_digest: String,
}

/// Masked addresses of `variable` facts, by fact id.
pub fn variable_addresses(facts: &[FactInput], mask: Option<u64>) -> BTreeMap<String, u64> {
    facts
        .iter()
        .filter(|f| f.fact.kind == "variable")
        .filter_map(|f| {
            let a = parse_address(f.fact.address()?)?;
            Some((f.fact.id.clone(), apply_mask(a, mask)))
        })
        .collect()
}

/// The watch id a condition variable reads in a run, or why it cannot.
pub fn resolve_var(
    var: &str,
    watch: &[Watch],
    variables: &BTreeMap<String, u64>,
    mask: Option<u64>,
) -> Result<String, String> {
    let found = if var == INPUT_VAR {
        watch.iter().find(|w| w.id == INPUT_VAR)
    } else {
        let Some(&addr) = variables.get(var) else {
            return Err(format!("`{var}` is not a variable fact"));
        };
        watch
            .iter()
            .find(|w| w.address.is_some_and(|a| apply_mask(a, mask) == addr))
    };
    match found {
        None => Err(format!("does not watch {var}")),
        Some(w) if !w.state => Err(format!("watches {var} but not as part of the state")),
        Some(w) => Ok(w.id.clone()),
    }
}

/// The run states (ids) satisfying `cond`, or why the run cannot evaluate it.
pub fn matching_states(
    cond: &Condition,
    watch: &[Watch],
    states: &BTreeMap<u32, BTreeMap<String, i64>>,
    variables: &BTreeMap<String, u64>,
    mask: Option<u64>,
) -> Result<BTreeSet<u32>, String> {
    let mut ids = BTreeMap::new();
    for var in cond.variables() {
        let id = resolve_var(&var, watch, variables, mask)?;
        ids.insert(var, id);
    }
    Ok(states
        .iter()
        .filter(|(_, values)| {
            cond.eval(&|v| ids.get(v).and_then(|id| values.get(id)).copied())
                .unwrap_or(false)
        })
        .map(|(k, _)| *k)
        .collect())
}

/// Per-block aggregate over the observations whose `(run, state)` `select` accepts.
pub fn block_stats(
    observations: &[RunObservations],
    select: &dyn Fn(&str, u32) -> bool,
) -> BTreeMap<usize, Stat> {
    let mut out: BTreeMap<usize, Stat> = BTreeMap::new();
    for obs in observations {
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        for &(b, k, frames, first) in &obs.rows {
            if !select(&obs.run, k) {
                continue;
            }
            let b = b as usize;
            let here = FirstSeen {
                frame: first,
                run: obs.run.clone(),
            };
            let stat = out.entry(b).or_insert_with(|| Stat {
                runs: 0,
                frames: 0,
                first: here.clone(),
            });
            if seen.insert(b) {
                stat.runs += 1;
            }
            stat.frames += frames;
            if here < stat.first {
                stat.first = here;
            }
        }
    }
    out
}

/// Inclusive interval helpers.
pub(crate) mod intervals {
    /// Sort and merge overlapping or adjacent inclusive ranges.
    pub fn merge(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
        for (a, b) in v {
            match out.last_mut() {
                Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        out
    }

    /// `a` minus `b`; both merged.
    pub fn subtract(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut j = 0;
        for &(mut s, e) in a {
            while j < b.len() && b[j].1 < s {
                j += 1;
            }
            let mut k = j;
            let mut alive = true;
            while k < b.len() && b[k].0 <= e {
                if b[k].0 > s {
                    out.push((s, b[k].0 - 1));
                }
                if b[k].1 >= e {
                    alive = false;
                    break;
                }
                s = b[k].1 + 1;
                k += 1;
            }
            if alive {
                out.push((s, e));
            }
        }
        out
    }

    pub fn total(v: &[(u64, u64)]) -> u64 {
        v.iter().map(|(a, b)| b - a + 1).sum()
    }
}

struct Claim {
    start: u64,
    end: u64,
    class: usize,
    label: String,
}

const CODE: usize = 0;
const TABLE: usize = 1;
const ASSET: usize = 2;
const FILL: usize = 3;

/// Integer-valued `data` field: JSON integer or hex string.
fn data_int(data: &serde_json::Value, key: &str) -> Option<u64> {
    match data.get(key)? {
        serde_json::Value::String(s) => parse_address(s).or_else(|| s.parse().ok()),
        v => v.as_u64(),
    }
}

/// Entry width from a dossier `table` fact: `stride`, or the sum of the
/// `record` field sizes.
pub fn table_fact_width(fact: &FactRecord) -> Option<u64> {
    if let Some(s) = data_int(&fact.data, "stride") {
        return Some(s);
    }
    let fields = fact.data.get("record")?.as_array()?;
    let mut sum: u64 = 0;
    for f in fields {
        sum = sum.checked_add(match f.get("size") {
            Some(_) => data_int(f, "size")?,
            None => match f.get("type").and_then(|t| t.as_str())? {
                "u8" | "s8" | "i8" => 1,
                "u16" | "s16" | "i16" => 2,
                "u32" | "s32" | "i32" => 4,
                _ => return None,
            },
        })?;
    }
    (sum > 0).then_some(sum)
}

/// Maps a pc to the blocks containing it.
struct BlockIndex {
    /// `(start, end, block index)`, sorted.
    spans: Vec<(u64, u64, usize)>,
    max_len: u64,
}

impl BlockIndex {
    fn new(mut spans: Vec<(u64, u64, usize)>) -> Self {
        spans.sort_unstable();
        let max_len = spans.iter().map(|s| s.1 - s.0).max().unwrap_or(0);
        Self { spans, max_len }
    }

    fn containing(&self, pc: u64) -> impl Iterator<Item = usize> + '_ {
        let hi = self.spans.partition_point(|s| s.0 <= pc);
        let lo_start = pc.saturating_sub(self.max_len);
        let lo = self.spans.partition_point(|s| s.0 < lo_start);
        self.spans[lo..hi]
            .iter()
            .filter(move |s| s.1 >= pc)
            .map(|s| s.2)
    }
}

fn keep_earliest(
    list: &mut BTreeMap<u64, (u64, String, u64)>,
    from: u64,
    to: u64,
    run: &str,
    frame: u64,
) {
    let candidate = (frame, run.to_string(), to);
    match list.get(&from) {
        Some(cur) if (cur.0, &cur.1) <= (frame, &candidate.1) => {}
        _ => {
            list.insert(from, candidate);
        }
    }
}

fn entered_list(m: BTreeMap<u64, (u64, String, u64)>) -> Vec<EnteredFrom> {
    let mut v: Vec<EnteredFrom> = m
        .into_iter()
        .map(|(from, (frame, run, to))| EnteredFrom {
            from,
            to,
            run,
            frame,
        })
        .collect();
    v.sort_by(|a, b| (a.frame, &a.run, a.from).cmp(&(b.frame, &b.run, b.from)));
    v.truncate(MAX_ENTERED_FROM);
    v
}

/// First sightings of a pc: the runs that executed it and the earliest of them.
type PcSightings = BTreeMap<u64, (BTreeSet<String>, FirstSeen)>;
/// Entering edges by source pc: `(frame, run, target pc)`.
type EntryMap = BTreeMap<u64, (u64, String, u64)>;
/// A function's blocks, by function address.
type RoutineBlocks = BTreeMap<u64, Vec<usize>>;
/// Topics by entity or routine id.
type TopicMap<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

/// Record that `run` executed `pc` (first seen at `here`).
fn note_pc(sightings: &mut PcSightings, pc: u64, run: &str, here: FirstSeen) {
    let e = sightings
        .entry(pc)
        .or_insert_with(|| (BTreeSet::new(), here.clone()));
    e.0.insert(run.to_string());
    if here < e.1 {
        e.1 = here;
    }
}

/// Run the join.
pub fn join(input: &JoinInput) -> Snapshot {
    let code = input.code;
    let config = input.config;
    let functions: &[CodeFunction] = &code.functions;
    let func_index: BTreeMap<u64, usize> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.address, i))
        .collect();

    let variables = variable_addresses(input.facts, input.address_mask);
    let mut runs: Vec<&RunInput> = input.runs.iter().collect();
    runs.sort_by(|a, b| a.id().cmp(b.id()));
    let resolved: Vec<&EvidenceRun> = runs
        .iter()
        .filter_map(|r| match r {
            RunInput::Resolved(r) => Some(r.as_ref()),
            RunInput::Unresolved { .. } => None,
        })
        .collect();
    let summaries = summarize_runs(&runs, config, &variables, input.address_mask);

    let (mut blocks, block_index) = build_blocks(code);

    let claims = collect_claims(input, &blocks, &func_index);
    let overlaps = find_overlaps(&claims);
    let (bytes, class_ranges) = classify_bytes(&claims, overlaps, code.program_size);
    let data_spans = data_spans(&class_ranges);

    let observed = observe_coverage(
        &resolved,
        &blocks,
        &block_index,
        &data_spans,
        code.program_size,
    );
    apply_block_stats(&mut blocks, &observed.observations, &summaries, config);

    let (mut hidden, region_pcs) = group_hidden_regions(observed.hidden_pcs, functions);
    let routine_blocks = routine_blocks(&blocks);
    let calls = static_calls(input);
    let (routine_entries, dispatch, interrupt_entered) = trace_edges(
        &resolved,
        code,
        &calls,
        &func_index,
        &blocks,
        &routine_blocks,
        &mut hidden,
        &region_pcs,
    );

    let routines = build_routines(
        input,
        &blocks,
        &routine_blocks,
        &observed.observations,
        &summaries,
        routine_entries,
        &interrupt_entered,
    );

    let mid_block = mid_blocks(observed.mid, &blocks);
    let executed_in_data = executed_in_data(observed.in_data, &claims);
    let outside_image: Vec<OutsidePc> = observed
        .outside
        .into_iter()
        .map(|(pc, (runs, first))| OutsidePc {
            pc,
            runs: runs.into_iter().collect(),
            first,
        })
        .collect();

    let value_changes = value_changes(&resolved, &variables, input.address_mask, &summaries);
    Snapshot {
        format: SNAPSHOT_FORMAT,
        corpus_id: input.corpus_id.to_string(),
        input_digest: input.input_digest.clone(),
        blocks_in_bundle: code.blocks.is_some(),
        states: config.states.iter().map(|s| s.name.clone()).collect(),
        player_facing_topics: config.player_facing_topics.clone(),
        player_facing_exempt: config.player_facing_exempt.clone(),
        variables: variables.clone(),
        address_mask: input.address_mask,
        runs: summaries,
        routines,
        blocks,
        hidden,
        outside_image,
        mid_block,
        dispatch,
        bytes,
        executed_in_data,
        observations: observed.observations,
        claims: Vec::new(),
        llm_artifacts: 0,
        value_changes,
        state_sources: config
            .states
            .iter()
            .map(|s| (s.name.clone(), s.source.clone()))
            .collect(),
        review: Vec::new(),
        warnings: Vec::new(),
        inputs: None,
    }
}

// ── Value changes ───────────────────────────────────────────────────────────

/// The watch id of a variable in a run: `input`, or the watch whose masked
/// address equals the variable's. Unlike [`resolve_var`] the watch need not
/// be part of the state (timeline segments carry every watched value).
pub fn watched_id(
    var: &str,
    watch: &[Watch],
    variables: &BTreeMap<String, u64>,
    mask: Option<u64>,
) -> Option<String> {
    let w = if var == INPUT_VAR {
        watch.iter().find(|w| w.id == INPUT_VAR)
    } else {
        let addr = *variables.get(var)?;
        watch
            .iter()
            .find(|w| w.address.is_some_and(|a| apply_mask(a, mask) == addr))
    };
    w.map(|w| w.id.clone())
}

/// Per variable fact watched in any run: each run's number of value changes
/// and the first [`MAX_VALUE_CHANGES`] of them.
fn value_changes(
    resolved: &[&EvidenceRun],
    variables: &BTreeMap<String, u64>,
    mask: Option<u64>,
    summaries: &[RunSummary],
) -> BTreeMap<String, Vec<RunValueChanges>> {
    let named_of: BTreeMap<&str, &BTreeMap<u32, Vec<String>>> = summaries
        .iter()
        .map(|s| (s.id.as_str(), &s.named))
        .collect();
    let mut out: BTreeMap<String, Vec<RunValueChanges>> = BTreeMap::new();
    for var in variables.keys() {
        for run in resolved {
            let Some(id) = watched_id(var, &run.watch, variables, mask) else {
                continue;
            };
            let named = named_of.get(run.id.as_str());
            let mut changes = 0u64;
            let mut first = Vec::new();
            let mut prev: Option<i64> = None;
            for seg in &run.data.timeline {
                let Some(&v) = seg.values.get(&id) else {
                    continue;
                };
                if let Some(old) = prev
                    && old != v
                {
                    changes += 1;
                    if first.len() < MAX_VALUE_CHANGES {
                        first.push(ValueChange {
                            frame: seg.first,
                            old,
                            new: v,
                            states: named
                                .and_then(|m| m.get(&seg.state))
                                .cloned()
                                .unwrap_or_default(),
                        });
                    }
                }
                prev = Some(v);
            }
            out.entry(var.clone()).or_default().push(RunValueChanges {
                run: run.id.clone(),
                changes,
                first,
            });
        }
    }
    out
}

// ── Runs ────────────────────────────────────────────────────────────────────

fn summarize_runs(
    runs: &[&RunInput],
    config: &KbConfig,
    variables: &BTreeMap<String, u64>,
    mask: Option<u64>,
) -> Vec<RunSummary> {
    runs.iter()
        .map(|r| match r {
            RunInput::Unresolved { id, path, reason } => RunSummary {
                id: id.clone(),
                path: path.clone(),
                unresolved: Some(reason.clone()),
                truncated: None,
                poked: false,
                bytes: 0,
                frames: 0,
                watch: vec![],
                states: BTreeMap::new(),
                named: BTreeMap::new(),
                unevaluable: BTreeMap::new(),
            },
            RunInput::Resolved(run) => {
                let mut named: BTreeMap<u32, Vec<String>> =
                    run.data.states.keys().map(|k| (*k, vec![])).collect();
                let mut unevaluable = BTreeMap::new();
                for s in &config.states {
                    match matching_states(&s.when, &run.watch, &run.data.states, variables, mask) {
                        Ok(ks) => {
                            for k in ks {
                                named.entry(k).or_default().push(s.name.clone());
                            }
                        }
                        Err(reason) => {
                            unevaluable.insert(s.name.clone(), reason);
                        }
                    }
                }
                RunSummary {
                    id: run.id.clone(),
                    path: run.location.clone(),
                    unresolved: None,
                    truncated: run.truncated.clone(),
                    poked: !run.pokes.is_empty(),
                    bytes: run.bytes(),
                    frames: run.frames,
                    watch: run.watch.clone(),
                    states: run.data.states.clone(),
                    named,
                    unevaluable,
                }
            }
        })
        .collect()
}

// ── Blocks ──────────────────────────────────────────────────────────────────

/// The static blocks (or one pseudo-block per function when the bundle has
/// none) and an index from pc to the blocks containing it.
fn build_blocks(code: &CodeMap) -> (Vec<Block>, BlockIndex) {
    let mut blocks: Vec<Block> = Vec::new();
    let mut spans = Vec::new();
    match &code.blocks {
        Some(list) => {
            let mut sorted: Vec<_> = list.iter().collect();
            sorted.sort_by_key(|b| (b.start, b.function, b.end));
            for b in sorted {
                spans.push((b.start, b.end, blocks.len()));
                blocks.push(Block {
                    function: b.function,
                    start: b.start,
                    end: b.end,
                    pseudo: false,
                    reached: false,
                    truncated_runs: Vec::new(),
                    stats: BTreeMap::new(),
                    reason: None,
                });
            }
        }
        None => {
            let mut sorted: Vec<&CodeFunction> = code.functions.iter().collect();
            sorted.sort_by_key(|f| f.address);
            for f in sorted {
                let end = f.ranges.iter().map(|r| r.1).max().unwrap_or(f.address);
                for &(a, b) in &f.ranges {
                    spans.push((a, b, blocks.len()));
                }
                blocks.push(Block {
                    function: f.address,
                    start: f.address,
                    end,
                    pseudo: true,
                    reached: false,
                    truncated_runs: Vec::new(),
                    stats: BTreeMap::new(),
                    reason: None,
                });
            }
        }
    }
    (blocks, BlockIndex::new(spans))
}

fn routine_blocks(blocks: &[Block]) -> RoutineBlocks {
    let mut m = RoutineBlocks::new();
    for (i, b) in blocks.iter().enumerate() {
        m.entry(b.function).or_default().push(i);
    }
    m
}

/// Fill in each block's `any` and named-state aggregates, and `reached`.
fn apply_block_stats(
    blocks: &mut [Block],
    observations: &[RunObservations],
    summaries: &[RunSummary],
    config: &KbConfig,
) {
    let named_of: BTreeMap<&str, &BTreeMap<u32, Vec<String>>> = summaries
        .iter()
        .filter(|s| s.resolved())
        .map(|s| (s.id.as_str(), &s.named))
        .collect();
    for (b, stat) in block_stats(observations, &|_, _| true) {
        blocks[b].reached = true;
        blocks[b].stats.insert(ANY_STATE.to_string(), stat);
    }
    // A truncated run could have reached more only when it stopped before
    // the run's end (or did not record where it stopped).
    let truncated_runs: Vec<String> = summaries
        .iter()
        .filter(|s| s.resolved())
        .filter(|s| {
            s.truncated
                .as_ref()
                .is_some_and(|t| t.frame.is_none_or(|f| f < s.frames))
        })
        .map(|s| s.id.clone())
        .collect();
    for b in blocks.iter_mut().filter(|b| !b.reached) {
        b.truncated_runs = truncated_runs.clone();
    }
    for s in &config.states {
        let name = s.name.as_str();
        let select = |run: &str, k: u32| {
            named_of
                .get(run)
                .and_then(|m| m.get(&k))
                .is_some_and(|names| names.iter().any(|n| n == name))
        };
        for (b, stat) in block_stats(observations, &select) {
            blocks[b].stats.insert(name.to_string(), stat);
        }
    }
}

// ── Bytes ───────────────────────────────────────────────────────────────────

fn in_program(config: &KbConfig, space: Option<&str>) -> bool {
    space.is_some_and(|s| config.program_spaces.iter().any(|p| p == s))
}

/// Every claim on the program image: code, tables, assets and fill, clipped
/// to the program size and sorted.
fn collect_claims(
    input: &JoinInput,
    blocks: &[Block],
    func_index: &BTreeMap<u64, usize>,
) -> Vec<Claim> {
    let code = input.code;
    let mut claims = code_claims(code, blocks, func_index);
    table_claims(input, &mut claims);
    asset_claims(input, &mut claims);
    for r in &code.fill {
        claims.push(Claim {
            start: r.start,
            end: r.end,
            class: FILL,
            label: format!("fill 0x{:02x}", r.byte),
        });
    }
    if let Some(size) = code.program_size {
        claims.retain(|c| c.start < size);
        for c in &mut claims {
            c.end = c.end.min(size.saturating_sub(1));
        }
    }
    claims.sort_by(|a, b| {
        (a.start, a.end, a.class, &a.label).cmp(&(b.start, b.end, b.class, &b.label))
    });
    claims
}

fn code_claims(code: &CodeMap, blocks: &[Block], func_index: &BTreeMap<u64, usize>) -> Vec<Claim> {
    let functions = &code.functions;
    let mut claims = Vec::new();
    if code.blocks.is_some() {
        let fname = |addr: u64| {
            func_index
                .get(&addr)
                .map(|&i| functions[i].name.clone())
                .unwrap_or_default()
        };
        for b in blocks {
            claims.push(Claim {
                start: b.start,
                end: b.end,
                class: CODE,
                label: format!("routine {} {}", fmt_addr(b.function), fname(b.function)),
            });
        }
    } else {
        for f in functions {
            for &(a, b) in &f.ranges {
                claims.push(Claim {
                    start: a,
                    end: b,
                    class: CODE,
                    label: format!("routine {} {}", fmt_addr(f.address), f.name),
                });
            }
        }
    }
    claims
}

/// Table claims from the code map's tables and from dossier `table` facts.
fn table_claims(input: &JoinInput, claims: &mut Vec<Claim>) {
    let mask = input.address_mask;
    let table_facts: Vec<&FactRecord> = input
        .facts
        .iter()
        .map(|f| &f.fact)
        .filter(|f| f.kind == "table" && in_program(input.config, f.space()))
        .collect();
    let fact_at = |addr: u64| {
        table_facts
            .iter()
            .find(|f| {
                f.address()
                    .and_then(parse_address)
                    .map(|a| apply_mask(a, mask))
                    == Some(apply_mask(addr, mask))
            })
            .copied()
    };
    for t in &input.code.tables {
        let width = t
            .width
            .or_else(|| fact_at(t.address).and_then(table_fact_width));
        if let (Some(w), Some(n)) = (width, t.count)
            && let Some(Some(end)) = extent(t.address, w, n)
        {
            claims.push(Claim {
                start: t.address,
                end,
                class: TABLE,
                label: format!("table {} {}", fmt_addr(t.address), t.name),
            });
        }
    }
    for f in &table_facts {
        let (Some(a), Some(w), Some(n)) = (
            f.address().and_then(parse_address),
            table_fact_width(f),
            data_int(&f.data, "count"),
        ) else {
            continue;
        };
        let a = apply_mask(a, mask);
        if let Some(Some(end)) = extent(a, w, n) {
            claims.push(Claim {
                start: a,
                end,
                class: TABLE,
                label: format!("table fact {}", f.id),
            });
        }
    }
}

/// Asset claims from dossier `asset` facts: `start`/`end`, else `address`/`size`.
fn asset_claims(input: &JoinInput, claims: &mut Vec<Claim>) {
    let mask = input.address_mask;
    for f in input.facts.iter().map(|f| &f.fact) {
        if f.kind != "asset" || !in_program(input.config, f.space()) {
            continue;
        }
        let range = match (data_int(&f.data, "start"), data_int(&f.data, "end")) {
            (Some(s), Some(e)) if e >= s => Some((s, e)),
            _ => match (data_int(&f.data, "address"), data_int(&f.data, "size")) {
                (Some(a), Some(n)) if n > 0 => a.checked_add(n - 1).map(|e| (a, e)),
                _ => None,
            },
        };
        if let Some((s, e)) = range {
            let (s, e) = (apply_mask(s, mask), apply_mask(e, mask));
            if e >= s {
                claims.push(Claim {
                    start: s,
                    end: e,
                    class: ASSET,
                    label: format!("asset {}", f.id),
                });
            }
        }
    }
}

/// Overlaps between claims of different classes (`claims` sorted by start).
fn find_overlaps(claims: &[Claim]) -> Vec<Overlap> {
    let mut overlaps: Vec<Overlap> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    for (i, c) in claims.iter().enumerate() {
        active.retain(|&j| claims[j].end >= c.start);
        for &j in &active {
            let o = &claims[j];
            if o.class != c.class {
                let (first, second) = if o.class < c.class { (o, c) } else { (c, o) };
                overlaps.push(Overlap {
                    start: c.start.max(o.start),
                    end: c.end.min(o.end),
                    first: first.label.clone(),
                    second: second.label.clone(),
                });
            }
        }
        active.push(i);
    }
    overlaps.sort_by(|a, b| {
        (a.start, a.end, &a.first, &a.second).cmp(&(b.start, b.end, &b.first, &b.second))
    });
    overlaps.dedup();
    overlaps
}

fn byte_ranges(ranges: &[(u64, u64)]) -> Vec<ByteRange> {
    ranges
        .iter()
        .map(|&(start, end)| ByteRange {
            start,
            end,
            claimant: None,
        })
        .collect()
}

/// Per-class byte counts and ranges. Earlier classes win overlapping bytes.
/// Also returns each class's own (post-precedence) ranges, indexed by class.
fn classify_bytes(
    claims: &[Claim],
    overlaps: Vec<Overlap>,
    program_size: Option<u64>,
) -> (Bytes, Vec<Vec<(u64, u64)>>) {
    let mut class_ranges: Vec<Vec<(u64, u64)>> = Vec::new();
    let mut claimed: Vec<(u64, u64)> = Vec::new();
    for class in [CODE, TABLE, ASSET, FILL] {
        let raw = intervals::merge(
            claims
                .iter()
                .filter(|c| c.class == class)
                .map(|c| (c.start, c.end))
                .collect(),
        );
        let own = intervals::subtract(&raw, &claimed);
        claimed = intervals::merge(claimed.into_iter().chain(raw).collect());
        class_ranges.push(own);
    }
    let mut bytes = Bytes {
        size: program_size,
        overlaps,
        ..Default::default()
    };
    for (class, ranges) in class_ranges.iter().enumerate() {
        let name = BYTE_CLASSES[class];
        bytes
            .counts
            .insert(name.to_string(), intervals::total(ranges));
        bytes.ranges.insert(name.to_string(), byte_ranges(ranges));
    }
    bytes.counts.insert("unreached".into(), 0);
    bytes.ranges.insert("unreached".into(), vec![]);
    if let Some(size) = program_size {
        let rest = if size == 0 {
            vec![]
        } else {
            intervals::subtract(&[(0, size - 1)], &claimed)
        };
        bytes
            .counts
            .insert("unclassified".into(), intervals::total(&rest));
        bytes
            .ranges
            .insert("unclassified".into(), byte_ranges(&rest));
    }
    (bytes, class_ranges)
}

/// Sorted `(start, end, class)` spans of the data classes, for pc lookup.
fn data_spans(class_ranges: &[Vec<(u64, u64)>]) -> Vec<(u64, u64, usize)> {
    let mut spans: Vec<(u64, u64, usize)> = Vec::new();
    for class in [TABLE, ASSET, FILL] {
        for &(a, b) in &class_ranges[class] {
            spans.push((a, b, class));
        }
    }
    spans.sort_unstable();
    spans
}

fn data_class_at(spans: &[(u64, u64, usize)], pc: u64) -> Option<usize> {
    let i = spans.partition_point(|s| s.0 <= pc);
    (i > 0 && spans[i - 1].1 >= pc).then(|| spans[i - 1].2)
}

// ── Coverage rows ───────────────────────────────────────────────────────────

/// What the runs' coverage rows say, before regions and edges are derived.
struct Observed {
    observations: Vec<RunObservations>,
    /// Executed pcs in no block.
    hidden_pcs: PcSightings,
    /// Executed pcs outside the run's code range or the program image.
    outside: PcSightings,
    /// Block → `(frame, run, pc)` of the earliest mid-block execution.
    mid: BTreeMap<usize, (u64, String, u64)>,
    /// Executed pcs inside data-class bytes: pc → `(class, first seen)`.
    in_data: BTreeMap<u64, (usize, FirstSeen)>,
}

fn observe_coverage(
    resolved: &[&EvidenceRun],
    blocks: &[Block],
    block_index: &BlockIndex,
    data_spans: &[(u64, u64, usize)],
    program_size: Option<u64>,
) -> Observed {
    let mut observed = Observed {
        observations: Vec::new(),
        hidden_pcs: BTreeMap::new(),
        outside: BTreeMap::new(),
        mid: BTreeMap::new(),
        in_data: BTreeMap::new(),
    };
    for run in resolved {
        let mut rows: Vec<(u32, u32, u64, u64)> = Vec::new();
        for row in &run.data.coverage {
            let here = FirstSeen {
                frame: row.first,
                run: run.id.clone(),
            };
            if row.pc < run.code_range.0
                || row.pc > run.code_range.1
                || program_size.is_some_and(|size| row.pc >= size)
            {
                note_pc(&mut observed.outside, row.pc, &run.id, here);
                continue;
            }
            if let Some(class) = data_class_at(data_spans, row.pc) {
                let e = observed
                    .in_data
                    .entry(row.pc)
                    .or_insert_with(|| (class, here.clone()));
                if here < e.1 {
                    e.1 = here.clone();
                }
            }
            let mut any = false;
            for b in block_index.containing(row.pc) {
                any = true;
                if blocks[b].start == row.pc {
                    rows.push((b as u32, row.state, row.frames, row.first));
                } else {
                    let cand = (row.first, run.id.clone(), row.pc);
                    match observed.mid.get(&b) {
                        Some(cur) if *cur <= cand => {}
                        _ => {
                            observed.mid.insert(b, cand);
                        }
                    }
                }
            }
            if !any {
                note_pc(&mut observed.hidden_pcs, row.pc, &run.id, here);
            }
        }
        rows.sort_unstable();
        rows.dedup();
        observed.observations.push(RunObservations {
            run: run.id.clone(),
            rows,
        });
    }
    observed
}

// ── Hidden regions ──────────────────────────────────────────────────────────

/// Group executed hidden pcs into regions (gaps up to [`REGION_GAP`] merge).
/// A region is tagged with the lowest-addressed function whose ranges hold
/// one of its executed pcs. Also returns each region's executed pcs.
fn group_hidden_regions(
    hidden_pcs: PcSightings,
    functions: &[CodeFunction],
) -> (Vec<HiddenRegion>, Vec<Vec<u64>>) {
    let mut hidden: Vec<HiddenRegion> = Vec::new();
    let mut region_pcs: Vec<Vec<u64>> = Vec::new();
    for (pc, (runs_set, first)) in hidden_pcs {
        match hidden.last_mut() {
            Some(r) if pc - r.highest <= REGION_GAP => {
                r.highest = pc;
                r.pcs += 1;
                region_pcs.last_mut().expect("parallel").push(pc);
                for id in runs_set {
                    if !r.runs.contains(&id) {
                        r.runs.push(id);
                    }
                }
                if first < r.first {
                    r.first = first;
                }
            }
            _ => {
                region_pcs.push(vec![pc]);
                hidden.push(HiddenRegion {
                    lowest: pc,
                    highest: pc,
                    pcs: 1,
                    runs: runs_set.into_iter().collect(),
                    first,
                    entered_from: vec![],
                    inside: None,
                    entry: pc,
                });
            }
        }
    }
    for (r, pcs) in hidden.iter_mut().zip(&region_pcs) {
        r.runs.sort();
        r.inside = functions
            .iter()
            .filter(|f| pcs.iter().any(|&pc| f.contains(pc)))
            .min_by_key(|f| f.address)
            .map(|f| RoutineRef {
                address: f.address,
                name: f.name.clone(),
            });
    }
    (hidden, region_pcs)
}

// ── Edges: routine entries, region entries, dispatch ───────────────────────

/// Walk the runs' edges. Sets `entered_from`/`entry` on `hidden` regions and
/// returns the entering edges per routine, dispatch-table observations and
/// the routines that an interrupt entered.
///
/// An edge whose source is an interrupted instruction is not a call. The
/// capture format records an interrupt as an edge from the interrupted
/// instruction to the handler's entry, so such an edge enters a routine the
/// exporter discovered as a vector target, from an instruction that is not
/// the last of its basic block (control transfers end a block). It is left
/// out of the entering edges and noted in the returned set. A source the code
/// map has no block for cannot be told from a call and stays one.
///
/// When the corpus has `calls` edges, an edge into a vector-target routine is
/// a call only when a static `calls` edge runs from the source routine to it;
/// otherwise it is an interrupt entry. A corpus with no `calls` edges at all
/// cannot say, so the instruction test above decides.
#[allow(clippy::too_many_arguments)]
fn trace_edges(
    resolved: &[&EvidenceRun],
    code: &CodeMap,
    calls: &StaticCalls,
    func_index: &BTreeMap<u64, usize>,
    blocks: &[Block],
    routine_blocks: &RoutineBlocks,
    hidden: &mut [HiddenRegion],
    region_pcs: &[Vec<u64>],
) -> (
    BTreeMap<u64, EntryMap>,
    Vec<DispatchObservation>,
    BTreeSet<u64>,
) {
    let functions = &code.functions;
    let mut routine_entries: BTreeMap<u64, EntryMap> = BTreeMap::new();
    let mut interrupt_entered: BTreeSet<u64> = BTreeSet::new();
    // (start, end, last instruction) of each block, by start.
    let spans: Vec<(u64, u64, u64)> = code
        .blocks
        .iter()
        .flatten()
        .map(|b| (b.start, b.end, b.last))
        .collect();
    let mid_block = |pc: u64| {
        let i = spans.partition_point(|s| s.0 <= pc);
        i > 0 && spans[i - 1].1 >= pc && spans[i - 1].2 != pc
    };
    let lookup = RoutineLookup::new(functions, blocks);
    let is_interrupt_entry = |from: u64, to: u64| {
        if !calls.known {
            return mid_block(from);
        }
        match lookup.routine_at(from) {
            Some(src) => !calls.pairs.contains(&(src, to)),
            None => false,
        }
    };
    let mut region_entries: BTreeMap<usize, EntryMap> = BTreeMap::new();
    let mut dispatch_targets: BTreeMap<u64, Vec<(usize, u32)>> = BTreeMap::new();
    let code_tables: Vec<_> = code
        .tables
        .iter()
        .filter(|t| t.code && t.targets.is_some())
        .collect();
    for (ti, t) in code_tables.iter().enumerate() {
        for (i, target) in t.targets.as_ref().unwrap().iter().enumerate() {
            if let Some(a) = target {
                dispatch_targets.entry(*a).or_default().push((ti, i as u32));
            }
        }
    }
    let mut dispatch_seen: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); code_tables.len()];
    let mut dispatch_ambiguous: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); code_tables.len()];
    // (table, index, target, run, first frame) of edges from a reader.
    let mut reader_hits: Vec<(usize, u32, u64, &str, u64)> = Vec::new();
    // (table, target) entered from code that does not read the table.
    let mut directly_entered: BTreeSet<(usize, u64)> = BTreeSet::new();
    // (table, target) → the distinct instructions of readers that enter the
    // target. A dispatch is one instruction; a second one is a path that is
    // not the dispatch (a direct call from the reader itself).
    let mut reader_sources: BTreeMap<(usize, u64), BTreeSet<u64>> = BTreeMap::new();
    // Per table: run → (highest index, first frame it dispatched there).
    let mut dispatch_runs: Vec<BTreeMap<String, (u32, u64)>> =
        vec![BTreeMap::new(); code_tables.len()];
    let in_reader = |ti: usize, pc: u64| {
        code_tables[ti].readers.iter().any(|r| {
            func_index
                .get(r)
                .is_some_and(|&i| functions[i].contains(pc))
        })
    };
    // The region whose executed hidden pcs include `pc`. The region's span
    // can hold known code merged across gaps, so membership is by pc.
    let region_of = |pc: u64| -> Option<usize> {
        let i = hidden.partition_point(|r| r.lowest <= pc);
        (i > 0 && region_pcs[i - 1].binary_search(&pc).is_ok()).then(|| i - 1)
    };
    let inside_routine = |f: &CodeFunction, pc: u64| {
        f.contains(pc)
            || routine_blocks.get(&f.address).is_some_and(|bs| {
                bs.iter()
                    .any(|&b| blocks[b].start <= pc && pc <= blocks[b].end)
            })
    };
    for run in resolved {
        for e in &run.data.edges {
            if let Some(&fi) = func_index.get(&e.to)
                && !inside_routine(&functions[fi], e.from)
            {
                if functions[fi].vector && is_interrupt_entry(e.from, e.to) {
                    interrupt_entered.insert(e.to);
                } else {
                    keep_earliest(
                        routine_entries.entry(e.to).or_default(),
                        e.from,
                        e.to,
                        &run.id,
                        e.first,
                    );
                }
            }
            if let Some(ri) = region_of(e.to)
                && region_of(e.from) != Some(ri)
            {
                keep_earliest(
                    region_entries.entry(ri).or_default(),
                    e.from,
                    e.to,
                    &run.id,
                    e.first,
                );
            }
            if let Some(hits) = dispatch_targets.get(&e.to) {
                for &(ti, i) in hits {
                    if in_reader(ti, e.from) {
                        reader_sources.entry((ti, e.to)).or_default().insert(e.from);
                        reader_hits.push((ti, i, e.to, run.id.as_str(), e.first));
                    } else {
                        // Entered by code that does not read the table: a
                        // direct call to a routine that is also a table target.
                        directly_entered.insert((ti, e.to));
                    }
                }
            }
        }
    }
    // An index is observed only when its target is unique in the table, the
    // routine at that target is not also entered directly, and the readers
    // enter it from one instruction only. Otherwise the entry cannot be told
    // from padding or a direct call: an ambiguous index.
    for (ti, i, target, run, frame) in reader_hits {
        let repeats = dispatch_targets[&target]
            .iter()
            .filter(|(t, _)| *t == ti)
            .count()
            > 1;
        let several_paths = reader_sources
            .get(&(ti, target))
            .is_some_and(|from| from.len() > 1);
        if repeats || several_paths || directly_entered.contains(&(ti, target)) {
            dispatch_ambiguous[ti].insert(i);
            continue;
        }
        dispatch_seen[ti].insert(i);
        let cur = dispatch_runs[ti]
            .entry(run.to_string())
            .or_insert((i, frame));
        if (i, std::cmp::Reverse(frame)) > (cur.0, std::cmp::Reverse(cur.1)) {
            *cur = (i, frame);
        }
    }
    for (ri, m) in region_entries {
        let list = entered_list(m);
        if let Some(first) = list.first() {
            hidden[ri].entry = first.to;
        }
        hidden[ri].entered_from = list;
    }
    let dispatch = code_tables
        .iter()
        .zip(dispatch_seen)
        .zip(dispatch_runs)
        .zip(dispatch_ambiguous)
        .map(|(((t, seen), runs), ambiguous)| DispatchObservation {
            address: t.address,
            name: t.name.clone(),
            count: t.targets.as_ref().map_or(0, |v| v.len() as u64),
            highest: seen.iter().next_back().copied(),
            observed: seen.into_iter().collect(),
            targets: t.targets.clone().unwrap_or_default(),
            ambiguous: ambiguous.into_iter().collect(),
            per_run: runs
                .into_iter()
                .map(|(run, (highest, frame))| DispatchRun {
                    run,
                    highest,
                    frame,
                })
                .collect(),
        })
        .collect();
    (routine_entries, dispatch, interrupt_entered)
}

// ── Topics ──────────────────────────────────────────────────────────────────

/// Topics of each entity via fact anchors (`fact`), and of each edge source
/// via `writes`/`uses_table` edges to such entities (`edge`).
fn topic_maps<'a>(input: &'a JoinInput) -> (TopicMap<'a>, TopicMap<'a>) {
    let mut topics_of_entity: TopicMap = BTreeMap::new();
    for f in input.facts {
        if let Some(t) = &f.fact.topic {
            for a in &f.anchors {
                topics_of_entity
                    .entry(a.as_str())
                    .or_default()
                    .insert(t.as_str());
            }
        }
    }
    let mut edge_topics: TopicMap = BTreeMap::new();
    for e in input.edges {
        if (e.kind == "writes" || e.kind == "uses_table")
            && let Some(ts) = topics_of_entity.get(e.to.as_str())
        {
            edge_topics
                .entry(e.from.as_str())
                .or_default()
                .extend(ts.iter().copied());
        }
    }
    (topics_of_entity, edge_topics)
}

/// How many `calls` hops player-facing status spreads from a routine that
/// touches player-facing state. Bounded so it stays a hint about the code
/// around the state, not a reachability closure of the whole program.
pub const PF_CALLEE_DEPTH: usize = 2;

/// Why each routine is player-facing, by entity id.
///
/// A routine is player-facing when it reads, writes or uses a table of a
/// variable or table whose fact has a player-facing topic, or is itself
/// anchored to such a topic. Callees of those routines, up to
/// [`PF_CALLEE_DEPTH`] `calls` hops away, are player-facing too when they
/// touch state of a player-facing topic (read, write or table), because the
/// helper that a player-facing routine calls to work on state belongs to the
/// same feature. State of a variable listed in `player_facing_exempt` counts
/// for nothing.
fn player_facing_basis(
    input: &JoinInput,
    topics_of_entity: &TopicMap,
) -> BTreeMap<String, Vec<PfBasis>> {
    let pf = &input.config.player_facing_topics;
    let mut basis: BTreeMap<String, BTreeSet<PfBasis>> = BTreeMap::new();
    // Routine → a player-facing topic of state it touches.
    let mut touches: BTreeMap<&str, &str> = BTreeMap::new();
    let mut calls: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let exempt: BTreeSet<&str> = input
        .facts
        .iter()
        .filter(|f| input.config.player_facing_exempt.contains(&f.fact.id))
        .flat_map(|f| f.anchors.iter().map(String::as_str))
        .collect();
    for (entity, ts) in topics_of_entity {
        for t in ts.iter().filter(|t| pf.iter().any(|p| p == *t)) {
            basis
                .entry(entity.to_string())
                .or_default()
                .insert(PfBasis {
                    kind: "fact".to_string(),
                    topic: t.to_string(),
                    via: entity.to_string(),
                });
        }
    }
    for e in input.edges {
        if e.kind == "calls" {
            calls
                .entry(e.from.as_str())
                .or_default()
                .push(e.to.as_str());
            continue;
        }
        let kind = match e.kind.as_str() {
            "reads" => "read",
            "writes" => "write",
            "uses_table" => "table",
            _ => continue,
        };
        if exempt.contains(e.to.as_str()) {
            continue;
        }
        let Some(ts) = topics_of_entity.get(e.to.as_str()) else {
            continue;
        };
        for t in ts.iter().filter(|t| pf.iter().any(|p| p == *t)) {
            touches.entry(e.from.as_str()).or_insert(t);
            basis.entry(e.from.clone()).or_default().insert(PfBasis {
                kind: kind.to_string(),
                topic: t.to_string(),
                via: e.to.clone(),
            });
        }
    }
    let direct: Vec<String> = basis.keys().cloned().collect();
    for start in &direct {
        let mut frontier = vec![start.as_str()];
        let mut seen: BTreeSet<&str> = BTreeSet::from([start.as_str()]);
        for _ in 0..PF_CALLEE_DEPTH {
            let mut next = Vec::new();
            for caller in frontier {
                for &callee in calls.get(caller).into_iter().flatten() {
                    if !seen.insert(callee) {
                        continue;
                    }
                    next.push(callee);
                    if !direct.iter().any(|d| d == callee)
                        && let Some(&topic) = touches.get(callee)
                    {
                        basis
                            .entry(callee.to_string())
                            .or_default()
                            .insert(PfBasis {
                                kind: "callee".to_string(),
                                topic: topic.to_string(),
                                via: caller.to_string(),
                            });
                    }
                }
            }
            frontier = next;
        }
    }
    basis
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

/// The static call graph over routine addresses.
struct StaticCalls {
    /// False when the corpus has no `calls` edge at all.
    known: bool,
    /// (caller address, callee address).
    pairs: BTreeSet<(u64, u64)>,
}

fn static_calls(input: &JoinInput) -> StaticCalls {
    let by_entity: BTreeMap<String, u64> = input
        .code
        .functions
        .iter()
        .map(|f| (format!("{}:{}", input.corpus_id, f.entity_key), f.address))
        .collect();
    let mut known = false;
    let mut pairs = BTreeSet::new();
    for e in input.edges.iter().filter(|e| e.kind == "calls") {
        known = true;
        if let (Some(&a), Some(&b)) = (by_entity.get(&e.from), by_entity.get(&e.to)) {
            pairs.insert((a, b));
        }
    }
    StaticCalls { known, pairs }
}

/// Maps a pc to the address of the routine holding it: by range first, then
/// by block extent.
struct RoutineLookup {
    ranges: Vec<(u64, u64, u64)>,
    blocks: Vec<(u64, u64, u64)>,
}

impl RoutineLookup {
    fn new(functions: &[CodeFunction], blocks: &[Block]) -> Self {
        let mut ranges: Vec<_> = functions
            .iter()
            .flat_map(|f| f.ranges.iter().map(|&(a, b)| (a, b, f.address)))
            .collect();
        let mut extents: Vec<_> = blocks
            .iter()
            .map(|b| (b.start, b.end, b.function))
            .collect();
        ranges.sort();
        extents.sort();
        Self {
            ranges,
            blocks: extents,
        }
    }

    fn find(spans: &[(u64, u64, u64)], pc: u64) -> Option<u64> {
        let end = spans.partition_point(|s| s.0 <= pc);
        spans[..end]
            .iter()
            .rev()
            .take(8)
            .find(|s| pc <= s.1)
            .map(|s| s.2)
    }

    fn routine_at(&self, pc: u64) -> Option<u64> {
        Self::find(&self.ranges, pc).or_else(|| Self::find(&self.blocks, pc))
    }
}

/// Every distinct routine, other than `entry`, holding an entering edge's source.
fn callers_of(entries: &EntryMap, entry: u64, lookup: &RoutineLookup) -> Vec<u64> {
    let set: BTreeSet<u64> = entries
        .keys()
        .filter_map(|&from| lookup.routine_at(from))
        .filter(|&a| a != entry)
        .collect();
    set.into_iter().collect()
}

// ── Routines ────────────────────────────────────────────────────────────────

fn build_routines(
    input: &JoinInput,
    blocks: &[Block],
    routine_blocks: &RoutineBlocks,
    observations: &[RunObservations],
    summaries: &[RunSummary],
    mut routine_entries: BTreeMap<u64, EntryMap>,
    interrupt_entered: &BTreeSet<u64>,
) -> Vec<Routine> {
    let config = input.config;
    let (topics_of_entity, edge_topics) = topic_maps(input);
    let mut pf_basis = player_facing_basis(input, &topics_of_entity);
    let poked: BTreeSet<&str> = summaries
        .iter()
        .filter(|s| s.poked && s.resolved())
        .map(|s| s.id.as_str())
        .collect();
    let mut routine_runs: BTreeMap<u64, BTreeSet<&str>> = BTreeMap::new();
    for obs in observations {
        for &(b, ..) in &obs.rows {
            routine_runs
                .entry(blocks[b as usize].function)
                .or_default()
                .insert(obs.run.as_str());
        }
    }
    let lookup = RoutineLookup::new(&input.code.functions, blocks);
    let mut routines: Vec<Routine> = Vec::new();
    let mut sorted_funcs: Vec<&CodeFunction> = input.code.functions.iter().collect();
    sorted_funcs.sort_by_key(|f| f.address);
    for f in sorted_funcs {
        let entity_id = format!("{}:{}", input.corpus_id, f.entity_key);
        let bs = routine_blocks.get(&f.address).cloned().unwrap_or_default();
        let reached = bs.iter().any(|&b| blocks[b].reached);
        let mut states: BTreeSet<String> = BTreeSet::new();
        let mut first: Option<FirstSeen> = None;
        for &b in &bs {
            for (name, stat) in &blocks[b].stats {
                if name == ANY_STATE {
                    first = Some(FirstSeen::earliest(first, stat.first.clone()));
                } else {
                    states.insert(name.clone());
                }
            }
        }
        let states: Vec<String> = config
            .states
            .iter()
            .filter(|s| states.contains(&s.name))
            .map(|s| s.name.clone())
            .collect();
        // Fact-derived topics win over edge-derived ones for the same topic.
        let mut topics: BTreeMap<&str, &str> = BTreeMap::new();
        if let Some(ts) = edge_topics.get(entity_id.as_str()) {
            for t in ts {
                topics.insert(t, "edge");
            }
        }
        if let Some(ts) = topics_of_entity.get(entity_id.as_str()) {
            for t in ts {
                topics.insert(t, "fact");
            }
        }
        let topics: Vec<TopicTag> = topics
            .into_iter()
            .map(|(t, b)| TopicTag {
                topic: t.to_string(),
                basis: b.to_string(),
            })
            .collect();
        let player_facing_basis = pf_basis.remove(&entity_id).unwrap_or_default();
        let player_facing = !player_facing_basis.is_empty();
        let run_set = routine_runs.remove(&f.address).unwrap_or_default();
        let entries = routine_entries.remove(&f.address).unwrap_or_default();
        routines.push(Routine {
            entity_id,
            name: f.name.clone(),
            address: f.address,
            ranges: f.ranges.clone(),
            has_c: f.has_c,
            reached,
            blocks: bs,
            topics,
            player_facing,
            player_facing_basis,
            states,
            first,
            entered_by_interrupt: entries.is_empty() && interrupt_entered.contains(&f.address),
            entered_by: callers_of(&entries, f.address, &lookup),
            entered_from: entered_list(entries),
            runs: run_set.len() as u32,
            poked_runs: run_set.iter().filter(|r| poked.contains(*r)).count() as u32,
            role: None,
            status: Status::Open,
            llm_purpose: false,
            reasons: Vec::new(),
            unreached: false,
        });
    }
    routines
}

// ── Review items ────────────────────────────────────────────────────────────

/// Mid-block executions in blocks never entered at their start.
fn mid_blocks(mid: BTreeMap<usize, (u64, String, u64)>, blocks: &[Block]) -> Vec<MidBlock> {
    mid.into_iter()
        .filter(|(b, _)| !blocks[*b].reached)
        .map(|(b, (frame, run, pc))| MidBlock {
            function: blocks[b].function,
            block_start: blocks[b].start,
            block_end: blocks[b].end,
            pc,
            run,
            frame,
        })
        .collect()
}

fn executed_in_data(
    in_data: BTreeMap<u64, (usize, FirstSeen)>,
    claims: &[Claim],
) -> Vec<ExecutedInData> {
    in_data
        .into_iter()
        .map(|(pc, (class, first))| {
            let claimant = claims
                .iter()
                .find(|c| c.class == class && c.start <= pc && pc <= c.end)
                .map(|c| c.label.clone())
                .unwrap_or_default();
            ExecutedInData {
                pc,
                class: BYTE_CLASSES[class].to_string(),
                claimant,
                run: first.run,
                frame: first.frame,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::intervals::*;

    #[test]
    fn interval_subtract() {
        assert_eq!(
            subtract(&[(0, 99)], &[(10, 19), (50, 59)]),
            vec![(0, 9), (20, 49), (60, 99)]
        );
        assert_eq!(subtract(&[(0, 9)], &[(0, 9)]), vec![]);
        assert_eq!(subtract(&[(5, 9)], &[(0, 6)]), vec![(7, 9)]);
        assert_eq!(
            merge(vec![(5, 9), (0, 4), (20, 30)]),
            vec![(0, 9), (20, 30)]
        );
    }
}
