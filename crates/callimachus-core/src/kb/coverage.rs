//! The coverage join: static code map × facts × evidence runs → [`Snapshot`].
//!
//! Pure and deterministic: no I/O, sorted collections only.

use std::collections::{BTreeMap, BTreeSet};

use crate::corrections::FactRecord;
use crate::corrections::address::{apply_mask, parse_address};

use super::code_map::{CodeFunction, CodeMap};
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
    let mut sum = 0;
    for f in fields {
        sum += match f.get("size") {
            Some(_) => data_int(f, "size")?,
            None => match f.get("type").and_then(|t| t.as_str())? {
                "u8" | "s8" | "i8" => 1,
                "u16" | "s16" | "i16" => 2,
                "u32" | "s32" | "i32" => 4,
                _ => return None,
            },
        };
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

/// Run the join.
pub fn join(input: &JoinInput) -> Snapshot {
    let code = input.code;
    let mask = input.address_mask;
    let config = input.config;
    let variables = variable_addresses(input.facts, mask);

    // ── Runs ────────────────────────────────────────────────────────────────
    let mut runs: Vec<&RunInput> = input.runs.iter().collect();
    runs.sort_by(|a, b| a.id().cmp(b.id()));
    let resolved: Vec<&EvidenceRun> = runs
        .iter()
        .filter_map(|r| match r {
            RunInput::Resolved(r) => Some(r.as_ref()),
            RunInput::Unresolved { .. } => None,
        })
        .collect();
    let mut summaries = Vec::new();
    for r in &runs {
        summaries.push(match r {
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
                    run.states.keys().map(|k| (*k, vec![])).collect();
                let mut unevaluable = BTreeMap::new();
                for s in &config.states {
                    match matching_states(&s.when, &run.watch, &run.states, &variables, mask) {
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
                    path: run.path.display().to_string(),
                    unresolved: None,
                    truncated: run.truncated.clone(),
                    poked: !run.pokes.is_empty(),
                    bytes: run.bytes(),
                    frames: run.frames,
                    watch: run.watch.clone(),
                    states: run.states.clone(),
                    named,
                    unevaluable,
                }
            }
        });
    }

    // ── Blocks ──────────────────────────────────────────────────────────────
    let functions: &[CodeFunction] = &code.functions;
    let func_index: BTreeMap<u64, usize> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.address, i))
        .collect();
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
                    stats: BTreeMap::new(),
                });
            }
        }
        None => {
            let mut sorted: Vec<&CodeFunction> = functions.iter().collect();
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
                    stats: BTreeMap::new(),
                });
            }
        }
    }
    let block_index = BlockIndex::new(spans);

    // ── Bytes ───────────────────────────────────────────────────────────────
    let in_program =
        |space: Option<&str>| space.is_some_and(|s| config.program_spaces.iter().any(|p| p == s));
    let mut claims: Vec<Claim> = Vec::new();
    let fname = |addr: u64| {
        func_index
            .get(&addr)
            .map(|&i| functions[i].name.clone())
            .unwrap_or_default()
    };
    if code.blocks.is_some() {
        for b in &blocks {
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
    let table_facts: Vec<&FactRecord> = input
        .facts
        .iter()
        .map(|f| &f.fact)
        .filter(|f| f.kind == "table" && in_program(f.space()))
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
    let mut table_widths: BTreeMap<u64, Option<u64>> = BTreeMap::new();
    for t in &code.tables {
        let width = t
            .width
            .or_else(|| fact_at(t.address).and_then(table_fact_width));
        table_widths.insert(t.address, width);
        if let (Some(w), Some(n)) = (width, t.count)
            && w * n > 0
        {
            claims.push(Claim {
                start: t.address,
                end: t.address + w * n - 1,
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
        if w * n > 0 {
            let a = apply_mask(a, mask);
            claims.push(Claim {
                start: a,
                end: a + w * n - 1,
                class: TABLE,
                label: format!("table fact {}", f.id),
            });
        }
    }
    for f in input.facts.iter().map(|f| &f.fact) {
        if f.kind != "asset" || !in_program(f.space()) {
            continue;
        }
        let range = match (data_int(&f.data, "start"), data_int(&f.data, "end")) {
            (Some(s), Some(e)) if e >= s => Some((s, e)),
            _ => match (data_int(&f.data, "address"), data_int(&f.data, "size")) {
                (Some(a), Some(n)) if n > 0 => Some((a, a + n - 1)),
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

    // Overlaps between claims of different classes.
    let mut overlaps: Vec<Overlap> = Vec::new();
    {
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
    }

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
        size: code.program_size,
        overlaps,
        ..Default::default()
    };
    for (class, ranges) in class_ranges.iter().enumerate() {
        let name = BYTE_CLASSES[class];
        bytes
            .counts
            .insert(name.to_string(), intervals::total(ranges));
        bytes.ranges.insert(
            name.to_string(),
            ranges
                .iter()
                .map(|&(start, end)| ByteRange {
                    start,
                    end,
                    claimant: None,
                })
                .collect(),
        );
    }
    bytes.counts.insert("unreached".into(), 0);
    bytes.ranges.insert("unreached".into(), vec![]);
    if let Some(size) = code.program_size {
        let rest = if size == 0 {
            vec![]
        } else {
            intervals::subtract(&[(0, size - 1)], &claimed)
        };
        bytes
            .counts
            .insert("unclassified".into(), intervals::total(&rest));
        bytes.ranges.insert(
            "unclassified".into(),
            rest.into_iter()
                .map(|(start, end)| ByteRange {
                    start,
                    end,
                    claimant: None,
                })
                .collect(),
        );
    }
    // Data-class lookup for executed pcs.
    let mut data_spans: Vec<(u64, u64, usize)> = Vec::new();
    for class in [TABLE, ASSET, FILL] {
        for &(a, b) in &class_ranges[class] {
            data_spans.push((a, b, class));
        }
    }
    data_spans.sort_unstable();
    let data_class_at = |pc: u64| -> Option<usize> {
        let i = data_spans.partition_point(|s| s.0 <= pc);
        (i > 0 && data_spans[i - 1].1 >= pc).then(|| data_spans[i - 1].2)
    };

    // ── Coverage rows ───────────────────────────────────────────────────────
    let mut observations: Vec<RunObservations> = Vec::new();
    let mut hidden_pcs: BTreeMap<u64, (BTreeSet<String>, FirstSeen)> = BTreeMap::new();
    let mut outside: BTreeMap<u64, (BTreeSet<String>, FirstSeen)> = BTreeMap::new();
    let mut mid: BTreeMap<usize, (u64, String, u64)> = BTreeMap::new(); // block → (frame, run, pc)
    let mut in_data: BTreeMap<u64, (usize, FirstSeen)> = BTreeMap::new();
    for run in &resolved {
        let mut rows: Vec<(u32, u32, u64, u64)> = Vec::new();
        for row in &run.coverage {
            let here = FirstSeen {
                frame: row.first,
                run: run.id.clone(),
            };
            if row.pc < run.code_range.0 || row.pc > run.code_range.1 {
                let e = outside
                    .entry(row.pc)
                    .or_insert_with(|| (BTreeSet::new(), here.clone()));
                e.0.insert(run.id.clone());
                if here < e.1 {
                    e.1 = here;
                }
                continue;
            }
            if let Some(class) = data_class_at(row.pc) {
                let e = in_data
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
                    match mid.get(&b) {
                        Some(cur) if *cur <= cand => {}
                        _ => {
                            mid.insert(b, cand);
                        }
                    }
                }
            }
            if !any {
                let e = hidden_pcs
                    .entry(row.pc)
                    .or_insert_with(|| (BTreeSet::new(), here.clone()));
                e.0.insert(run.id.clone());
                if here < e.1 {
                    e.1 = here;
                }
            }
        }
        rows.sort_unstable();
        rows.dedup();
        observations.push(RunObservations {
            run: run.id.clone(),
            rows,
        });
    }

    // Block stats: `any` and each named state.
    let named_of: BTreeMap<&str, &BTreeMap<u32, Vec<String>>> = summaries
        .iter()
        .filter(|s| s.resolved())
        .map(|s| (s.id.as_str(), &s.named))
        .collect();
    for (b, stat) in block_stats(&observations, &|_, _| true) {
        blocks[b].reached = true;
        blocks[b].stats.insert(ANY_STATE.to_string(), stat);
    }
    for s in &config.states {
        let name = s.name.as_str();
        let select = |run: &str, k: u32| {
            named_of
                .get(run)
                .and_then(|m| m.get(&k))
                .is_some_and(|names| names.iter().any(|n| n == name))
        };
        for (b, stat) in block_stats(&observations, &select) {
            blocks[b].stats.insert(name.to_string(), stat);
        }
    }

    // ── Hidden regions ──────────────────────────────────────────────────────
    let mut hidden: Vec<HiddenRegion> = Vec::new();
    for (pc, (runs_set, first)) in hidden_pcs {
        match hidden.last_mut() {
            Some(r) if pc - r.highest <= REGION_GAP => {
                r.highest = pc;
                r.pcs += 1;
                for id in runs_set {
                    if !r.runs.contains(&id) {
                        r.runs.push(id);
                    }
                }
                if first < r.first {
                    r.first = first;
                }
            }
            _ => hidden.push(HiddenRegion {
                lowest: pc,
                highest: pc,
                pcs: 1,
                runs: runs_set.into_iter().collect(),
                first,
                entered_from: vec![],
                inside: None,
                entry: pc,
            }),
        }
    }
    for r in &mut hidden {
        r.runs.sort();
        r.inside = functions
            .iter()
            .filter(|f| {
                f.ranges
                    .iter()
                    .any(|&(a, b)| a <= r.highest && b >= r.lowest)
            })
            .min_by_key(|f| f.address)
            .map(|f| RoutineRef {
                address: f.address,
                name: f.name.clone(),
            });
    }

    // ── Edges: routine entries, region entries, dispatch ───────────────────
    let mut routine_entries: BTreeMap<u64, BTreeMap<u64, (u64, String, u64)>> = BTreeMap::new();
    let mut region_entries: BTreeMap<usize, BTreeMap<u64, (u64, String, u64)>> = BTreeMap::new();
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
    let in_reader = |ti: usize, pc: u64| {
        code_tables[ti].readers.iter().any(|r| {
            func_index
                .get(r)
                .is_some_and(|&i| functions[i].contains(pc))
        })
    };
    let region_of = |pc: u64| -> Option<usize> {
        let i = hidden.partition_point(|r| r.lowest <= pc);
        (i > 0 && hidden[i - 1].highest >= pc).then(|| i - 1)
    };
    let routine_blocks: BTreeMap<u64, Vec<usize>> = {
        let mut m: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (i, b) in blocks.iter().enumerate() {
            m.entry(b.function).or_default().push(i);
        }
        m
    };
    let inside_routine = |f: &CodeFunction, pc: u64| {
        f.contains(pc)
            || routine_blocks.get(&f.address).is_some_and(|bs| {
                bs.iter()
                    .any(|&b| blocks[b].start <= pc && pc <= blocks[b].end)
            })
    };
    for run in &resolved {
        for e in &run.edges {
            if let Some(&fi) = func_index.get(&e.to)
                && !inside_routine(&functions[fi], e.from)
            {
                keep_earliest(
                    routine_entries.entry(e.to).or_default(),
                    e.from,
                    e.to,
                    &run.id,
                    e.first,
                );
            }
            if let Some(ri) = region_of(e.to) {
                let r = &hidden[ri];
                if e.from < r.lowest || e.from > r.highest {
                    keep_earliest(
                        region_entries.entry(ri).or_default(),
                        e.from,
                        e.to,
                        &run.id,
                        e.first,
                    );
                }
            }
            if let Some(hits) = dispatch_targets.get(&e.to) {
                for &(ti, i) in hits {
                    if in_reader(ti, e.from) {
                        dispatch_seen[ti].insert(i);
                    }
                }
            }
        }
    }
    for (ri, m) in region_entries {
        let list = entered_list(m);
        if let Some(first) = list.first() {
            hidden[ri].entry = first.to;
        }
        hidden[ri].entered_from = list;
    }
    let dispatch: Vec<DispatchObservation> = code_tables
        .iter()
        .zip(dispatch_seen)
        .map(|(t, seen)| DispatchObservation {
            address: t.address,
            name: t.name.clone(),
            count: t.targets.as_ref().map_or(0, |v| v.len() as u64),
            highest: seen.iter().next_back().copied(),
            observed: seen.into_iter().collect(),
        })
        .collect();

    // ── Topics ──────────────────────────────────────────────────────────────
    let mut topics_of_entity: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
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
    let mut edge_topics: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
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

    // ── Routines ────────────────────────────────────────────────────────────
    let poked: BTreeSet<&str> = summaries
        .iter()
        .filter(|s| s.poked && s.resolved())
        .map(|s| s.id.as_str())
        .collect();
    let mut routine_runs: BTreeMap<u64, BTreeSet<&str>> = BTreeMap::new();
    for obs in &observations {
        for &(b, ..) in &obs.rows {
            routine_runs
                .entry(blocks[b as usize].function)
                .or_default()
                .insert(obs.run.as_str());
        }
    }
    let mut routines: Vec<Routine> = Vec::new();
    let mut sorted_funcs: Vec<&CodeFunction> = functions.iter().collect();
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
        let player_facing = topics
            .iter()
            .any(|t| config.player_facing_topics.contains(&t.topic));
        let run_set = routine_runs.remove(&f.address).unwrap_or_default();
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
            states,
            first,
            entered_from: entered_list(routine_entries.remove(&f.address).unwrap_or_default()),
            runs: run_set.len() as u32,
            poked_runs: run_set.iter().filter(|r| poked.contains(*r)).count() as u32,
        });
    }

    // ── Review items ────────────────────────────────────────────────────────
    let mid_block: Vec<MidBlock> = mid
        .into_iter()
        .filter(|(b, _)| !blocks[*b].reached)
        .map(|(b, (frame, run, pc))| MidBlock {
            function: blocks[b].function,
            block_start: blocks[b].start,
            block_end: blocks[b].end,
            pc,
            run,
            frame,
        })
        .collect();
    let executed_in_data: Vec<ExecutedInData> = in_data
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
        .collect();
    let outside_image: Vec<OutsidePc> = outside
        .into_iter()
        .map(|(pc, (runs, first))| OutsidePc {
            pc,
            runs: runs.into_iter().collect(),
            first,
        })
        .collect();

    Snapshot {
        format: SNAPSHOT_FORMAT,
        corpus_id: input.corpus_id.to_string(),
        input_digest: input.input_digest.clone(),
        blocks_in_bundle: code.blocks.is_some(),
        states: config.states.iter().map(|s| s.name.clone()).collect(),
        player_facing_topics: config.player_facing_topics.clone(),
        runs: summaries,
        routines,
        blocks,
        hidden,
        outside_image,
        mid_block,
        dispatch,
        bytes,
        executed_in_data,
        observations,
    }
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
