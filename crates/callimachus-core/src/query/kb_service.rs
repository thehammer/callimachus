//! Knowledge-base queries: `coverage`, `code_by_state` and the coverage
//! section of `entity`. They read the latest stored build snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::kb::Status;
use crate::kb::build::STATIC_EDGE_KINDS;
use crate::kb::condition::{Condition, INPUT_VAR};
use crate::kb::config::ANY_STATE;
use crate::kb::coverage::{block_stats, matching_states};
use crate::kb::fresh::{ShownStatus, Staleness};
use crate::kb::report::{self, ExpandOptions};
use crate::kb::snapshot::{FirstSeen, Snapshot, fmt_addr};
use crate::query::service::QueryService;
use crate::query::types::{CodeByStateInput, CoverageInput, EntityInput, FactQueryInput};
use crate::storage::EdgeDirection;
use crate::types::ToolResult;

/// Latest snapshot (and the one before) per corpus, keyed by `(seq, digest)`.
pub type KbCache = Mutex<BTreeMap<String, ((i64, String), Arc<Loaded>)>>;

/// The last staleness computed per corpus, with the key it was computed for.
pub type KbStaleCache = Mutex<BTreeMap<String, (String, Staleness)>>;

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
    /// An entity's canonical name, or its id when it is not stored.
    fn entity_name(&self, id: &str) -> String {
        self.backend()
            .entity_get_by_id(id)
            .ok()
            .flatten()
            .map(|e| e.canonical_name)
            .unwrap_or_else(|| id.to_string())
    }

    /// The staleness of a loaded build against the facts, runs, config and
    /// claims files as they are now. When it cannot be checked, every status
    /// is stale.
    ///
    /// Cached by the snapshot, the corrections and the modification times of
    /// the run folders, config and claims files ([`crate::kb::fresh::staleness_key`]).
    fn kb_staleness(&self, corpus_id: &str, s: &Snapshot) -> Staleness {
        let db = self.backend();
        let Ok(key) = crate::kb::fresh::staleness_key(db.as_ref(), corpus_id, s) else {
            return Self::checked_staleness(db.as_ref(), corpus_id, s);
        };
        if let Some((k, stale)) = self.kb_stale_cache.lock().unwrap().get(corpus_id)
            && *k == key
        {
            return stale.clone();
        }
        let stale = Self::checked_staleness(db.as_ref(), corpus_id, s);
        self.kb_stale_cache
            .lock()
            .unwrap()
            .insert(corpus_id.to_string(), (key, stale.clone()));
        stale
    }

    fn checked_staleness(
        db: &dyn crate::storage::StorageBackend,
        corpus_id: &str,
        s: &Snapshot,
    ) -> Staleness {
        crate::kb::fresh::staleness(db, corpus_id, s).unwrap_or_else(|e| {
            Staleness::all_stale(format!("staleness could not be checked: {e}"))
        })
    }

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
                    basis: input.basis.clone().unwrap_or_default(),
                    limit: input.limit.map(|n| n as usize),
                };
                match report::expand_with(s, loaded.previous.as_ref(), key, &opts) {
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
                // Variables and the mask come from the build, not live facts.
                let vars = &s.variables;
                let mask = s.address_mask;
                for v in cond.variables() {
                    if v != INPUT_VAR && !vars.contains_key(&v) {
                        return ToolResult::invalid_input(format!(
                            "state: `{v}` is not a variable fact"
                        ));
                    }
                }
                state_label = obj.clone();
                for r in s.runs.iter().filter(|r| r.resolved()) {
                    match matching_states(&cond, &r.watch, &r.states, vars, mask) {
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
        out["claimed_not_observed"] = json!(claimed_not_observed(
            s,
            &input.state,
            input.topic.as_deref()
        ));
        ToolResult::ok(out)
    }
}

/// Claims whose check is `executes` with a `when` that is exactly this state
/// (`{"state": NAME}`, or the named state's condition as written), and that
/// are not verified: "claimed to run here, not observed".
fn claimed_not_observed(s: &Snapshot, state: &Value, topic: Option<&str>) -> Vec<Value> {
    // Every way of writing the requested state.
    let mut forms: Vec<Value> = vec![state.clone()];
    match state {
        Value::String(name) => {
            forms = vec![json!({"state": name})];
            if let Some(src) = s.state_sources.get(name) {
                forms.push(src.clone());
            }
        }
        obj => {
            for (name, src) in &s.state_sources {
                if src == obj {
                    forms.push(json!({"state": name}));
                }
            }
        }
    }
    report::claims_in(s, topic)
        .filter(|c| c.status != Status::Verified)
        .filter(|c| {
            c.check
                .as_ref()
                .and_then(|k| k.get("executes"))
                .and_then(|e| e.get("when"))
                .is_some_and(|w| forms.contains(w))
        })
        .map(|c| {
            json!({
                "id": c.id,
                "text": c.text,
                "status": c.status,
                "check": c.check,
                "anchors": c.anchors,
                "observations": c.evidence,
            })
        })
        .collect()
}

// ── Claims and statuses on the query surfaces ───────────────────────────────

/// A fact's status in the latest build as served, with its evidence.
#[derive(Debug, Clone)]
pub struct FactStanding {
    pub status: ShownStatus,
    /// Why the status is stale (`status` is then `stale`).
    pub stale: Option<String>,
    pub observations: Vec<crate::kb::snapshot::EvidenceRecord>,
}

/// Sentence for routines that never ran in any resolved run.
pub const NEVER_OBSERVED: &str = "never observed running";

/// What phase 1 does not capture, said wherever a component is explained.
pub const NOT_CAPTURED: &str = "sound requests and timing are not captured in this phase";

/// Per state (`any` first, then the named states in config order): the runs
/// that executed any block of the routine in that state, the most frames
/// any one block executed, and the first `(run, frame)`.
pub fn routine_state_stats(s: &Snapshot, r: &crate::kb::snapshot::Routine) -> Vec<Value> {
    let blocks: BTreeSet<u32> = r.blocks.iter().map(|&b| b as u32).collect();
    let named_of: BTreeMap<&str, &BTreeMap<u32, Vec<String>>> =
        s.runs.iter().map(|x| (x.id.as_str(), &x.named)).collect();
    // state → (runs, block → frames, first)
    type Acc<'a> = (BTreeSet<&'a str>, BTreeMap<u32, u64>, Option<FirstSeen>);
    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    for obs in &s.observations {
        for &(b, k, frames, first) in &obs.rows {
            if !blocks.contains(&b) {
                continue;
            }
            let mut names = vec![ANY_STATE.to_string()];
            if let Some(n) = named_of.get(obs.run.as_str()).and_then(|m| m.get(&k)) {
                names.extend(n.iter().cloned());
            }
            let here = FirstSeen {
                frame: first,
                run: obs.run.clone(),
            };
            for name in names {
                let e = acc.entry(name).or_default();
                e.0.insert(obs.run.as_str());
                *e.1.entry(b).or_default() += frames;
                e.2 = Some(FirstSeen::earliest(e.2.take(), here.clone()));
            }
        }
    }
    let order = std::iter::once(ANY_STATE.to_string()).chain(s.states.iter().cloned());
    order
        .filter_map(|name| {
            let (runs, frames, first) = acc.remove(&name)?;
            let first = first?;
            Some(json!({
                "state": name,
                "runs": runs.len(),
                "frames": frames.values().max().copied().unwrap_or(0),
                "first": {"run": first.run, "frame": first.frame},
            }))
        })
        .collect()
}

/// A routine (by entity id) as an observed reader or writer. Its role status
/// is `stale` when the build no longer matches its inputs.
fn observed_routine(
    s: &Snapshot,
    stale: &Staleness,
    entity_id: &str,
    name: &str,
    edge: &str,
) -> Value {
    match s.routine_by_entity(entity_id) {
        Some(r) if r.reached => json!({
            "entity_id": entity_id,
            "name": r.name,
            "address": fmt_addr(r.address),
            "edge": edge,
            "status": "observed",
            "role_status": stale.shown_routine(r).0,
            "states": routine_state_stats(s, r),
        }),
        Some(r) => json!({
            "entity_id": entity_id,
            "name": r.name,
            "address": fmt_addr(r.address),
            "edge": edge,
            "status": NEVER_OBSERVED,
            "role_status": stale.shown_routine(r).0,
            "states": [],
        }),
        None => json!({
            "entity_id": entity_id,
            "name": name,
            "edge": edge,
            "status": "not a routine of the code map",
            "states": [],
        }),
    }
}

/// A claim's summary for query output; the status is `stale` (with the
/// reason) when the build no longer matches its inputs.
fn claim_brief(stale: &Staleness, c: &crate::kb::snapshot::ClaimEntry) -> Value {
    let (status, reason) = stale.shown(c);
    let mut v = json!({
        "id": c.id,
        "origin": c.origin,
        "kind": c.kind,
        "topic": c.topic,
        "text": c.text,
        "status": status,

        "check": c.check,
        "observations": c.evidence,
        "supporting_runs": c.supporting_runs,
        "supporting_states": c.supporting_states,
        "perturbed_runs": c.perturbed_runs,
    });
    if let Some(r) = reason {
        v["stale"] = json!(crate::kb::fresh::stale_line(&c.id, r));
    }
    v
}

impl QueryService {
    /// Statuses for the entity's facts (in place, contradicted first), its
    /// claims-file claims and its routine status, from the latest build.
    pub(crate) fn entity_statuses(
        &self,
        corpus_id: &str,
        entity_id: &str,
        facts: &mut [crate::query::types::EntityFact],
    ) -> (Vec<crate::query::types::EntityClaim>, Option<Value>) {
        let Some(loaded) = self.kb_latest(corpus_id).ok().flatten() else {
            return (vec![], None);
        };
        let s = &loaded.snapshot;
        let stale = self.kb_staleness(corpus_id, s);
        for f in facts.iter_mut() {
            match s.claim(&f.id) {
                Some(c) => {
                    let (status, reason) = stale.shown(c);
                    f.status = Some(status);
                    f.stale = reason.map(str::to_string);
                    f.observations = c.evidence.clone();
                    f.perturbed_runs = c.perturbed_runs.clone();
                }
                // Imported after the build: nothing was checked.
                None => {
                    f.status = Some(ShownStatus::Stale);
                    f.stale = Some(
                        stale
                            .build_reason()
                            .unwrap_or("the fact was added after the build")
                            .to_string(),
                    );
                }
            }
        }
        facts.sort_by_key(|f| f.status != Some(ShownStatus::Contradicted));
        let claims = report::contradicted_first(
            s.claims
                .iter()
                .filter(|c| c.origin != "fact" && c.is_about(entity_id)),
        )
        .into_iter()
        .map(|c| crate::query::types::EntityClaim {
            id: c.id.clone(),
            origin: c.origin.clone(),
            source: c.source.clone(),
            topic: c.topic.clone(),
            text: c.text.clone(),
            status: stale.shown(c).0,
            stale: stale.shown(c).1.map(str::to_string),
            observations: c.evidence.clone(),
            perturbed_runs: c.perturbed_runs.clone(),
        })
        .collect();
        let routine = s.routine_by_entity(entity_id).map(|r| {
            let (status, reason) = stale.shown_routine(r);
            let mut v = json!({
                "status": status,
                "role": r.role,
                "llm_purpose": r.llm_purpose,
                "reached": r.reached,
                "unreached": r.unreached,
                "reasons": r.reasons,
            });
            if let Some(reason) = reason {
                v["stale"] = json!(reason);
            }
            v
        });
        (claims, routine)
    }

    /// The entity's summary, purpose and contract: LLM artifacts, `inferred`.
    pub(crate) fn entity_llm_artifacts(
        &self,
        corpus_id: &str,
        entity_id: &str,
    ) -> Vec<crate::query::types::EntityLlmArtifact> {
        use crate::types::SummaryTargetKind;
        let db = self.backend();
        let mut out = Vec::new();
        let mut push = |kind: &str, text: String| {
            if !text.trim().is_empty() {
                out.push(crate::query::types::EntityLlmArtifact {
                    kind: kind.into(),
                    text,
                    status: Status::Inferred,
                });
            }
        };
        if let Ok(Some(sm)) = db.summary_get(corpus_id, &SummaryTargetKind::Entity, entity_id) {
            push("summary", sm.text);
        }
        if let Ok(Some(p)) = db.purpose_get(corpus_id, entity_id) {
            push("purpose", p.purpose);
        }
        if let Ok(Some(c)) = db.contract_get(corpus_id, entity_id) {
            let mut parts = Vec::new();
            if !c.assumptions.is_empty() {
                parts.push(format!("assumptions: {}", c.assumptions.join("; ")));
            }
            if !c.risks.is_empty() {
                parts.push(format!("risks: {}", c.risks.join("; ")));
            }
            if let Some(g) = &c.intent_gap {
                parts.push(format!("intent gap: {g}"));
            }
            if let Some(n) = &c.caller_notes {
                parts.push(format!("caller notes: {n}"));
            }
            push("contract", parts.join(". "));
        }
        out
    }

    /// For a variable or table entity: static readers and writers with the
    /// states they were observed in, value changes and claims about it.
    pub(crate) fn edges_observed(&self, corpus_id: &str, entity_id: &str) -> Option<Value> {
        let loaded = self.kb_latest(corpus_id).ok().flatten()?;
        let s = &loaded.snapshot;
        let stale = self.kb_staleness(corpus_id, s);
        let db = self.backend();
        let inbound = db
            .edge_get_for_entity(entity_id, EdgeDirection::Inbound, None, 100_000)
            .ok()?;
        let statics: Vec<_> = inbound
            .into_iter()
            .filter(|e| STATIC_EDGE_KINDS.contains(&e.kind.as_str()))
            .collect();
        let about: Vec<&crate::kb::snapshot::ClaimEntry> =
            s.claims.iter().filter(|c| c.is_about(entity_id)).collect();
        let is_data = about
            .iter()
            .any(|c| matches!(c.kind.as_deref(), Some("variable") | Some("table")));
        if statics.is_empty() && !is_data {
            return None;
        }
        let name_of = |id: &str| self.entity_name(id);
        let mut readers: Vec<Value> = Vec::new();
        let mut writers: Vec<Value> = Vec::new();
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for e in &statics {
            if !seen.insert((e.from_entity_id.clone(), e.kind.clone())) {
                continue;
            }
            let v = observed_routine(
                s,
                &stale,
                &e.from_entity_id,
                &name_of(&e.from_entity_id),
                &e.kind,
            );
            if e.kind == "writes" {
                writers.push(v);
            } else {
                readers.push(v);
            }
        }
        let value_changes: Vec<Value> = about
            .iter()
            .filter(|c| c.kind.as_deref() == Some("variable"))
            .flat_map(|c| s.value_changes.get(&c.id).into_iter().flatten())
            .map(|v| json!(v))
            .collect();
        Some(json!({
            "build": s.build_id(),
            "readers": readers,
            "writers": writers,
            "value_changes": value_changes,
            "claims": report::contradicted_first(about.into_iter())
                .into_iter()
                .map(|c| claim_brief(&stale, c))
                .collect::<Vec<_>>(),
        }))
    }

    /// Routine entity ids of a topic in the latest build.
    pub(crate) fn kb_topic_routines(&self, corpus_id: &str, topic: &str) -> Vec<String> {
        self.kb_latest(corpus_id)
            .ok()
            .flatten()
            .map(|l| {
                l.snapshot
                    .routines
                    .iter()
                    .filter(|r| r.has_topic(topic))
                    .map(|r| r.entity_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The knowledge-base part of `explain_component` for some routines:
    /// role and status, the variables they read and write with the observed
    /// writers, and claims about them, contradicted first.
    pub(crate) fn explain_kb(&self, corpus_id: &str, entity_ids: &[String]) -> Option<Value> {
        let loaded = self.kb_latest(corpus_id).ok().flatten()?;
        let s = &loaded.snapshot;
        let stale = self.kb_staleness(corpus_id, s);
        let db = self.backend();
        let routines: Vec<&crate::kb::snapshot::Routine> = entity_ids
            .iter()
            .filter_map(|id| s.routine_by_entity(id))
            .collect();
        if routines.is_empty() {
            return None;
        }
        let name_of = |id: &str| self.entity_name(id);
        // A variable's writers, each with where it was observed.
        let writers_of = |var: &str| -> Vec<Value> {
            let mut seen = BTreeSet::new();
            db.edge_get_for_entity(var, EdgeDirection::Inbound, Some("writes"), 100_000)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| seen.insert(e.from_entity_id.clone()))
                .map(|e| {
                    observed_routine(
                        s,
                        &stale,
                        &e.from_entity_id,
                        &name_of(&e.from_entity_id),
                        "writes",
                    )
                })
                .collect()
        };
        let variables = |r: &crate::kb::snapshot::Routine, kind: &str| -> Vec<Value> {
            let mut seen = BTreeSet::new();
            db.edge_get_for_entity(&r.entity_id, EdgeDirection::Outbound, Some(kind), 100_000)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| seen.insert(e.to_entity_id.clone()))
                .map(|e| {
                    let facts: Vec<&str> = s
                        .claims
                        .iter()
                        .filter(|c| c.origin == "fact" && c.is_about(&e.to_entity_id))
                        .map(|c| c.id.as_str())
                        .collect();
                    json!({
                        "entity_id": e.to_entity_id,
                        "name": name_of(&e.to_entity_id),
                        "facts": facts,
                        "writers": writers_of(&e.to_entity_id),
                    })
                })
                .collect()
        };
        let routine_json: Vec<Value> = routines
            .iter()
            .map(|r| {
                let (status, reason) = stale.shown_routine(r);
                let mut v = json!({
                    "entity_id": r.entity_id,
                    "name": r.name,
                    "address": fmt_addr(r.address),
                    "role": r.role,
                    "status": status,
                    "llm_purpose": r.llm_purpose,
                    "reached": r.reached,
                    "states": routine_state_stats(s, r),
                    "reads": variables(r, "reads"),
                    "writes": variables(r, "writes"),
                });
                if let Some(reason) = reason {
                    v["stale"] = json!(reason);
                }
                v
            })
            .collect();
        let ids: BTreeSet<&str> = routines.iter().map(|r| r.entity_id.as_str()).collect();
        let claims: Vec<Value> = report::contradicted_first(
            s.claims
                .iter()
                .filter(|c| c.anchors.iter().any(|a| ids.contains(a.as_str()))),
        )
        .into_iter()
        .map(|c| claim_brief(&stale, c))
        .collect();
        Some(json!({
            "build": s.build_id(),
            "routines": routine_json,
            "claims": claims,
            "not_captured": NOT_CAPTURED,
        }))
    }

    /// Statuses of facts from the latest build, by id (none without a
    /// build). A status the facts or run folders have moved past is `stale`.
    pub(crate) fn fact_statuses(&self, corpus_id: &str) -> Option<BTreeMap<String, FactStanding>> {
        let loaded = self.kb_latest(corpus_id).ok().flatten()?;
        let stale =
            crate::kb::fresh::staleness(self.backend().as_ref(), corpus_id, &loaded.snapshot)
                .ok()?;
        Some(
            loaded
                .snapshot
                .claims
                .iter()
                .map(|c| {
                    let (status, reason) = stale.shown(c);
                    (
                        c.id.clone(),
                        FactStanding {
                            status,
                            stale: reason.map(str::to_string),
                            observations: c.evidence.clone(),
                        },
                    )
                })
                .collect(),
        )
    }

    /// `fact`: one fact or claim with its status and evidence. With
    /// `require_status` and a different status: `{"refused": {...}}`.
    pub fn fact(&self, input: FactQueryInput) -> ToolResult<Value> {
        let required = match input.require_status.as_deref() {
            None => None,
            Some(r) => match Status::parse(r) {
                Some(s) => Some(s),
                None => {
                    return ToolResult::invalid_input(format!(
                        "require_status: unknown status `{r}` (expected verified, inferred, contradicted or open)"
                    ));
                }
            },
        };
        let loaded = match self.kb_latest(&input.corpus_id) {
            Ok(Some(l)) => l,
            Ok(None) => return ToolResult::error("no_build", no_build(&input.corpus_id), false),
            Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
        };
        let Some(c) = report::find_claim(&loaded.snapshot, &input.fact) else {
            return ToolResult::not_found(None);
        };
        let stale = match crate::kb::fresh::staleness(
            self.backend().as_ref(),
            &input.corpus_id,
            &loaded.snapshot,
        ) {
            Ok(s) => s,
            Err(e) => return ToolResult::error("internal_error", e.to_string(), false),
        };
        let (shown, reason) = stale.shown(c);
        match required {
            Some(r) if ShownStatus::from(r) != shown => {
                let mut refused = json!({"fact": c.id, "status": shown});
                if let Some(reason) = reason {
                    refused["reason"] = json!(crate::kb::fresh::stale_line(&c.id, reason));
                }
                ToolResult::ok(json!({"refused": refused}))
            }
            _ => ToolResult::ok(report::claim_json_shown(c, &loaded.snapshot, shown, reason)),
        }
    }
}
