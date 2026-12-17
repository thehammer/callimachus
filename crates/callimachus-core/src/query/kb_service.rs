//! Knowledge-base queries: `coverage`, `code_by_state` and the coverage
//! section of `entity`. They read the latest stored build snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::corrections::address::mask_from_config;
use crate::kb::build::{STATIC_EDGE_KINDS, load_facts};
use crate::kb::condition::{Condition, INPUT_VAR};
use crate::kb::config::ANY_STATE;
use crate::kb::coverage::{block_stats, matching_states, variable_addresses};
use crate::kb::report::{self, ExpandOptions};
use crate::kb::snapshot::{FirstSeen, Snapshot, fmt_addr};
use crate::query::service::QueryService;
use crate::query::types::{CodeByStateInput, CoverageInput, EntityInput};
use crate::storage::EdgeDirection;
use crate::types::ToolResult;

/// Latest snapshot (and the one before) per corpus, keyed by `(seq, digest)`.
pub type KbCache = Mutex<BTreeMap<String, ((i64, String), Arc<Loaded>)>>;

/// A loaded snapshot with its predecessor.
#[derive(Debug)]
pub struct Loaded {
    pub snapshot: Snapshot,
    pub previous: Option<Snapshot>,
}

fn no_build(corpus_id: &str) -> String {
    format!(
        "corpus {corpus_id:?} has no knowledge-base build; run `calli kb build {corpus_id} --config <file>`"
    )
}

impl QueryService {
    /// The latest snapshot of a corpus, cached by its sequence and input digest.
    pub fn kb_latest(&self, corpus_id: &str) -> anyhow::Result<Option<Arc<Loaded>>> {
        let Some(head) = self.backend().kb_snapshot_head(corpus_id)? else {
            return Ok(None);
        };
        if let Some((key, loaded)) = self.kb_cache.lock().unwrap().get(corpus_id)
            && *key == head
        {
            return Ok(Some(loaded.clone()));
        }
        let Some((snapshot, previous)) =
            crate::kb::build::latest(self.backend().as_ref(), corpus_id)?
        else {
            return Ok(None);
        };
        let loaded = Arc::new(Loaded { snapshot, previous });
        self.kb_cache
            .lock()
            .unwrap()
            .insert(corpus_id.to_string(), (head, loaded.clone()));
        Ok(Some(loaded))
    }

    /// `coverage`: the report JSON, or one expansion.
    pub fn coverage(&self, input: CoverageInput) -> ToolResult<Value> {
        let loaded = match self.kb_latest(&input.corpus_id) {
            Ok(Some(l)) => l,
            Ok(None) => return ToolResult::error("no_build", no_build(&input.corpus_id), false),
            Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
        };
        let s = &loaded.snapshot;
        match &input.expand {
            None => ToolResult::ok(report::report_json(
                s,
                loaded.previous.as_ref(),
                input.topic.as_deref(),
            )),
            Some(key) => {
                let opts = ExpandOptions {
                    topic: input.topic.clone(),
                    player_facing: input.player_facing.unwrap_or(false),
                    limit: input.limit.map(|n| n as usize),
                };
                match report::expand(s, key, &opts) {
                    Ok(v) => ToolResult::ok(v),
                    Err(e) => ToolResult::invalid_input(e),
                }
            }
        }
    }

    /// The `coverage` section of a function entity, from the latest build.
    pub(crate) fn entity_coverage(&self, corpus_id: &str, entity_id: &str) -> Option<Value> {
        let loaded = self.kb_latest(corpus_id).ok()??;
        let r = loaded.snapshot.routine_by_entity(entity_id)?;
        Some(report::routine_coverage(&loaded.snapshot, r))
    }

    /// `code_by_state`: routines (and blocks) observed in a named state or an
    /// inline condition.
    pub fn code_by_state(&self, input: CodeByStateInput) -> ToolResult<Value> {
        let loaded = match self.kb_latest(&input.corpus_id) {
            Ok(Some(l)) => l,
            Ok(None) => return ToolResult::error("no_build", no_build(&input.corpus_id), false),
            Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
        };
        let s = &loaded.snapshot;

        // Which (run, state id) pairs are in the requested state.
        let mut selected: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        let mut unevaluable: Vec<Value> = Vec::new();
        let state_label: Value;
        match &input.state {
            Value::String(name) => {
                if name != ANY_STATE && !s.states.contains(name) {
                    return ToolResult::invalid_input(format!(
                        "unknown state `{name}` (named states: {}; or pass a condition object)",
                        if s.states.is_empty() {
                            "none".to_string()
                        } else {
                            s.states.join(", ")
                        }
                    ));
                }
                state_label = json!(name);
                for r in s.runs.iter().filter(|r| r.resolved()) {
                    if let Some(reason) = r.unevaluable.get(name) {
                        unevaluable.push(json!({"run": r.id, "reason": reason}));
                        continue;
                    }
                    // `named` lists every state id of the run, so `any` takes all.
                    let ks = r
                        .named
                        .iter()
                        .filter(|(_, names)| name == ANY_STATE || names.contains(name))
                        .map(|(k, _)| *k);
                    selected.insert(r.id.clone(), ks.collect());
                }
            }
            obj @ Value::Object(_) => {
                let cond = match Condition::parse(obj) {
                    Ok(c) => c,
                    Err(e) => return ToolResult::invalid_input(format!("state: {e}")),
                };
                let corpus = match self.backend().corpus_require(&input.corpus_id) {
                    Ok(c) => c,
                    Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
                };
                let mask = mask_from_config(&corpus.config);
                let facts = match load_facts(self.backend().as_ref(), &input.corpus_id) {
                    Ok(f) => f,
                    Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
                };
                let vars = variable_addresses(&facts, mask);
                for v in cond.variables() {
                    if v != INPUT_VAR && !vars.contains_key(&v) {
                        return ToolResult::invalid_input(format!(
                            "state: `{v}` is not a variable fact"
                        ));
                    }
                }
                state_label = obj.clone();
                for r in s.runs.iter().filter(|r| r.resolved()) {
                    match matching_states(&cond, &r.watch, &r.states, &vars, mask) {
                        Ok(ks) => {
                            selected.insert(r.id.clone(), ks);
                        }
                        Err(reason) => unevaluable.push(json!({"run": r.id, "reason": reason})),
                    }
                }
            }
            _ => {
                return ToolResult::invalid_input(
                    "state must be a named state or a condition object",
                );
            }
        }
        let select = |run: &str, k: u32| selected.get(run).is_some_and(|ks| ks.contains(&k));
        let stats = block_stats(&s.observations, &select);

        // Routine → runs that observed it in the state.
        let mut routine_runs: BTreeMap<u64, BTreeSet<&str>> = BTreeMap::new();
        for obs in &s.observations {
            for &(b, k, ..) in &obs.rows {
                if select(&obs.run, k) {
                    routine_runs
                        .entry(s.blocks[b as usize].function)
                        .or_default()
                        .insert(obs.run.as_str());
                }
            }
        }

        // Optional `touches` filter.
        let mut touches_label = Value::Null;
        let touching: Option<BTreeSet<String>> = match &input.touches {
            None => None,
            Some(name) => {
                let entity = match self.entity_base(EntityInput {
                    corpus_id: input.corpus_id.clone(),
                    name_or_id: name.clone(),
                    kind: None,
                }) {
                    ToolResult::Ok(ok) => ok.data,
                    ToolResult::Err(e) => return ToolResult::Err(e),
                };
                touches_label = json!({"entity_id": entity.id, "name": entity.canonical_name});
                let edges = match self.backend().edge_get_for_entity(
                    &entity.id,
                    EdgeDirection::Inbound,
                    None,
                    100_000,
                ) {
                    Ok(e) => e,
                    Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
                };
                Some(
                    edges
                        .into_iter()
                        .filter(|e| STATIC_EDGE_KINDS.contains(&e.kind.as_str()))
                        .map(|e| e.from_entity_id)
                        .collect(),
                )
            }
        };

        let first_json = |f: &FirstSeen| json!({"run": f.run, "frame": f.frame});
        let mut routines: Vec<Value> = Vec::new();
        let mut not_observed: Vec<Value> = Vec::new();
        for r in &s.routines {
            if input.topic.as_deref().is_some_and(|t| !r.has_topic(t)) {
                continue;
            }
            if touching.as_ref().is_some_and(|t| !t.contains(&r.entity_id)) {
                continue;
            }
            let blocks: Vec<(usize, &crate::kb::snapshot::Stat)> = r
                .blocks
                .iter()
                .filter_map(|&b| stats.get(&b).map(|st| (b, st)))
                .collect();
            if blocks.is_empty() {
                not_observed.push(json!({
                    "entity_id": r.entity_id,
                    "name": r.name,
                    "address": fmt_addr(r.address),
                }));
                continue;
            }
            let first = blocks.iter().map(|(_, st)| st.first.clone()).min().unwrap();
            let frames = blocks.iter().map(|(_, st)| st.frames).max().unwrap_or(0);
            routines.push(json!({
                "entity_id": r.entity_id,
                "name": r.name,
                "address": fmt_addr(r.address),
                "runs": routine_runs.get(&r.address).map_or(0, |x| x.len()),
                "frames": frames,
                "first": first_json(&first),
                "blocks": blocks.iter().map(|(b, st)| {
                    let blk = &s.blocks[*b];
                    json!({
                        "start": fmt_addr(blk.start),
                        "end": fmt_addr(blk.end),
                        "runs": st.runs,
                        "frames": st.frames,
                        "first": first_json(&st.first),
                    })
                }).collect::<Vec<_>>(),
            }));
        }
        let total = routines.len();
        if let Some(n) = input.limit {
            routines.truncate(n as usize);
        }
        let mut out = json!({
            "corpus_id": s.corpus_id,
            "build": s.build_id(),
            "state": state_label,
            "topic": input.topic,
            "touches": touches_label,
            "total": total,
            "routines": routines,
            "unevaluable": unevaluable,
        });
        if touching.is_some() {
            out["not_observed"] = json!(not_observed);
        }
        ToolResult::ok(out)
    }
}
