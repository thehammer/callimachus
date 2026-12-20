//! Statuses: every claim gets exactly one of verified, inferred,
//! contradicted or open, with the observations behind it. Also the routine
//! statuses and the reasons for unreached code.
//!
//! Rules (K4.1): a counted contradicting observation → contradicted; else a
//! counted supporting one → verified; else the base status. An observation
//! from a run whose pokes touch a variable the claim depends on is
//! perturbed: shown, never counted. An LLM never verifies anything.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::corrections::address::{apply_mask, parse_address};

use super::checks::{Check, EvalContext, TableRef};
use super::claims::{ClaimSet, FileClaim, ParsedCheck, Reason};
use super::condition::INPUT_VAR;
use super::config::KbConfig;
use super::coverage::{FactInput, RunInput};
use super::evidence::EvidenceRun;
use super::snapshot::*;

/// The LLM artifacts of the corpus: never claims, always inferred.
#[derive(Debug, Clone, Default)]
pub struct LlmArtifacts {
    /// Summaries, purposes and contracts in the corpus.
    pub count: u64,
    /// Entity ids with an LLM purpose.
    pub purposes: BTreeSet<String>,
}

/// Inputs of the claims step, run after the coverage join.
pub struct ClaimsInput<'a> {
    pub facts: &'a [FactInput],
    pub claims: &'a ClaimSet,
    pub reasons: &'a [Reason],
    pub config: &'a KbConfig,
    pub runs: &'a [RunInput],
    /// An `about` entry → entity ids (empty when it does not resolve).
    pub resolve_about: &'a dyn Fn(&str) -> Vec<String>,
    pub llm: &'a LlmArtifacts,
}

/// Base status of a fact (no observation): `unknown` → open, otherwise
/// inferred (a `confirmed` fact is verified only through an observation).
pub fn fact_base(confidence: &str) -> Status {
    match confidence {
        "unknown" => Status::Open,
        _ => Status::Inferred,
    }
}

/// Base status of a claims-file claim: `external` without a check is open;
/// everything else is inferred.
pub fn claim_base(origin: &str, has_check: bool) -> Status {
    if origin == "external" && !has_check {
        Status::Open
    } else {
        Status::Inferred
    }
}

/// True when a record can back a `verified` status: it names the artifact by
/// hash and has frames (counted from 1, `first <= last`).
fn can_verify(e: &EvidenceRecord) -> bool {
    !e.sha256.is_empty() && e.first >= 1 && e.last >= e.first
}

/// The final status from the base and the counted (unperturbed) records.
/// Invariant: a verified status rests on a record with a non-empty artifact
/// hash and frames; a supporting record without them verifies nothing.
pub fn final_status(base: Status, evidence: &[EvidenceRecord]) -> Status {
    let counted = || evidence.iter().filter(|e| !e.perturbed);
    if counted().any(|e| e.effect == Effect::Contradicts) {
        Status::Contradicted
    } else if counted().any(|e| e.effect == Effect::Supports && can_verify(e)) {
        Status::Verified
    } else {
        base
    }
}

/// True for a `table` fact with a `count` and a `code` object: it gets an
/// automatic `table_count` check.
fn auto_table_count(f: &FactInput) -> Option<ParsedCheck> {
    let fact = &f.fact;
    if fact.kind != "table" || !fact.data.get("code").is_some_and(|c| c.is_object()) {
        return None;
    }
    let count = match fact.data.get("count")? {
        serde_json::Value::String(s) => parse_address(s).or_else(|| s.parse().ok())?,
        v => v.as_u64()?,
    };
    (count > 0).then(|| ParsedCheck {
        check: Check::TableCount {
            table: TableRef::Fact(fact.id.clone()),
            count,
        },
        source: json!({"table_count": {"table": fact.id, "count": count}}),
    })
}

/// The masked byte range `[start, end)` a variable fact occupies.
fn variable_ranges(facts: &[FactInput], mask: Option<u64>) -> BTreeMap<String, (u64, u64)> {
    facts
        .iter()
        .filter(|f| f.fact.kind == "variable")
        .filter_map(|f| {
            let a = apply_mask(parse_address(f.fact.address()?)?, mask);
            let size = match f.fact.data.get("size") {
                Some(serde_json::Value::String(s)) => parse_address(s).or_else(|| s.parse().ok()),
                Some(v) => v.as_u64(),
                None => None,
            }
            .unwrap_or(1)
            .max(1);
            Some((f.fact.id.clone(), (a, a.saturating_add(size))))
        })
        .collect()
}

/// True when the run's pokes touch any of `vars` (by name or by address).
fn perturbs(
    run: &EvidenceRun,
    vars: &BTreeSet<String>,
    ranges: &BTreeMap<String, (u64, u64)>,
    mask: Option<u64>,
) -> bool {
    run.pokes.iter().any(|p| {
        if p.variables.iter().any(|v| vars.contains(v)) {
            return true;
        }
        let start = apply_mask(p.address, mask);
        let end = start.saturating_add(u64::from(p.size.max(1)));
        vars.iter()
            .filter(|v| v.as_str() != INPUT_VAR)
            .filter_map(|v| ranges.get(v))
            .any(|&(a, b)| a < end && start < b)
    })
}

/// A claim before evaluation.
struct Pending {
    entry: ClaimEntry,
    check: Option<(Check, Vec<String>)>,
}

/// The pending entry of a fact: its own check, else the automatic table count.
fn fact_pending(f: &FactInput, input: &ClaimsInput, mask: Option<u64>) -> Pending {
    let fact = &f.fact;
    let (check, depends_on, file, auto) = match input.claims.checks.get(&fact.id) {
        Some(c) => (
            Some(c.check.clone()),
            c.depends_on.clone(),
            Some(c.file.clone()),
            false,
        ),
        None => (auto_table_count(f), vec![], None, true),
    };
    Pending {
        entry: ClaimEntry {
            id: fact.id.clone(),
            origin: "fact".into(),
            kind: Some(fact.kind.clone()),
            source: None,
            file,
            topic: fact.topic.clone(),
            text: fact.summary.clone(),
            fact_hash: Some(super::fresh::fact_hash(fact, &f.anchors)),
            confidence: Some(fact.confidence.clone()),
            anchors: f.anchors.clone(),
            addresses: fact
                .address()
                .and_then(parse_address)
                .map(|a| vec![apply_mask(a, mask)])
                .unwrap_or_default(),
            unresolved_about: vec![],
            check: check.as_ref().map(|c| c.source.clone()),
            check_auto: auto && check.is_some(),
            variables: vec![],
            base: fact_base(&fact.confidence),
            status: Status::Open,
            evidence: vec![],
            supporting_runs: 0,
            supporting_states: vec![],
            perturbed_runs: vec![],
            not_evaluable: vec![],
        },
        check: check.map(|c| (c.check, depends_on)),
    }
}

/// The pending entry of a claims-file claim; an `about` that resolves to
/// nothing is listed on the entry and warned about.
fn claim_pending(
    c: &FileClaim,
    input: &ClaimsInput,
    mask: Option<u64>,
    warnings: &mut Vec<String>,
) -> Pending {
    let mut anchors = BTreeSet::new();
    let mut unresolved = Vec::new();
    for a in &c.about {
        let ids = (input.resolve_about)(a);
        if ids.is_empty() {
            unresolved.push(a.clone());
            warnings.push(format!("claim {}: about {a:?} resolves to nothing", c.id));
        }
        anchors.extend(ids);
    }
    Pending {
        entry: ClaimEntry {
            id: c.id.clone(),
            origin: c.origin.clone(),
            kind: None,
            source: c.source.clone(),
            file: Some(c.file.clone()),
            topic: c.topic.clone(),
            text: c.text.clone(),
            fact_hash: None,
            confidence: None,
            anchors: anchors.into_iter().collect(),
            addresses: c
                .about
                .iter()
                .filter(|a| a.starts_with("0x") || a.starts_with("0X"))
                .filter_map(|a| parse_address(a))
                .map(|a| apply_mask(a, mask))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            unresolved_about: unresolved,
            check: c.check.as_ref().map(|k| k.source.clone()),
            check_auto: false,
            variables: vec![],
            base: claim_base(&c.origin, c.check.is_some()),
            status: Status::Open,
            evidence: vec![],
            supporting_runs: 0,
            supporting_states: vec![],
            perturbed_runs: vec![],
            not_evaluable: vec![],
        },
        check: c.check.clone().map(|k| (k.check, c.depends_on.clone())),
    }
}

/// What every check is evaluated against: the snapshot so far and the runs.
struct Evaluator<'a> {
    s: &'a Snapshot,
    input: &'a ClaimsInput<'a>,
    /// The resolved runs, by id.
    runs: Vec<&'a EvidenceRun>,
    ranges: BTreeMap<String, (u64, u64)>,
    table_address: &'a dyn Fn(&str) -> Option<u64>,
}

impl Evaluator<'_> {
    /// Evaluate a claim's check in every run: its evidence, status and the
    /// review items its observations raise.
    fn evaluate(
        &self,
        e: &mut ClaimEntry,
        check: &Check,
        depends_on: &[String],
        review: &mut Vec<ReviewItem>,
    ) {
        let mut vars = check.variables(self.input.config);
        vars.extend(depends_on.iter().cloned());
        e.variables = vars.iter().cloned().collect();
        let (bounds, evaluable) = self.observe(e, check, &vars);
        e.evidence.sort();
        e.status = final_status(e.base, &e.evidence);
        self.summarize(e);
        review_check(e, check, bounds, evaluable, !self.runs.is_empty(), review);
    }

    /// Run the check over every run, appending evidence and not-evaluable
    /// runs to `e`. Returns the highest unperturbed `below`, `above` and
    /// last-index dispatch and the number of runs that could evaluate the check.
    fn observe(
        &self,
        e: &mut ClaimEntry,
        check: &Check,
        vars: &BTreeSet<String>,
    ) -> (TableBounds, usize) {
        let mask = self.s.address_mask;
        let empty = BTreeMap::new();
        let mut below: Option<u32> = None;
        let mut above: Option<u32> = None;
        let mut last: Option<u32> = None;
        let mut evaluable = 0;
        for run in &self.runs {
            let named = self
                .s
                .runs
                .iter()
                .find(|r| r.id == run.id)
                .map_or(&empty, |r| &r.named);
            let ctx = EvalContext {
                config: self.input.config,
                variables: &self.s.variables,
                mask,
                named,
                dispatch: &self.s.dispatch,
                table_address: self.table_address,
            };
            let outcome = match check.evaluate(run, &ctx) {
                Ok(o) => o,
                Err(reason) => {
                    e.not_evaluable.push(NotEvaluable {
                        run: run.id.clone(),
                        reason,
                    });
                    continue;
                }
            };
            evaluable += 1;
            let perturbed = perturbs(run, vars, &self.ranges, mask);
            if !perturbed && let Some(h) = outcome.below {
                below = Some(below.map_or(h, |b| b.max(h)));
            }
            if !perturbed && let Some(h) = outcome.above {
                above = Some(above.map_or(h, |b| b.max(h)));
            }
            if !perturbed && let Some(h) = outcome.last {
                last = Some(last.map_or(h, |b| b.max(h)));
            }
            for o in outcome.observations {
                e.evidence.push(EvidenceRecord {
                    effect: o.effect,
                    perturbed,
                    run: run.id.clone(),
                    first: o.first,
                    last: o.last,
                    file: o.file.to_string(),
                    sha256: run
                        .files
                        .get(o.file)
                        .map(|f| f.sha256.clone())
                        .unwrap_or_default(),
                    states: o.states,
                    detail: o.detail,
                });
            }
        }
        (TableBounds { below, above, last }, evaluable)
    }

    /// Supporting runs and states and perturbed runs, from the evidence.
    fn summarize(&self, e: &mut ClaimEntry) {
        let supporting: Vec<&EvidenceRecord> = e
            .evidence
            .iter()
            .filter(|r| !r.perturbed && r.effect == Effect::Supports)
            .collect();
        let runs = supporting
            .iter()
            .map(|r| r.run.as_str())
            .collect::<BTreeSet<_>>()
            .len() as u32;
        let states: BTreeSet<&str> = supporting
            .iter()
            .flat_map(|r| r.states.iter().map(String::as_str))
            .collect();
        let supporting_states = self
            .s
            .states
            .iter()
            .filter(|n| states.contains(n.as_str()))
            .cloned()
            .collect();
        let perturbed_runs = e
            .evidence
            .iter()
            .filter(|r| r.perturbed)
            .map(|r| r.run.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        e.supporting_runs = runs;
        e.supporting_states = supporting_states;
        e.perturbed_runs = perturbed_runs;
    }
}

/// What the runs' dispatch edges say about a table count, besides evidence.
#[derive(Debug, Clone, Copy, Default)]
struct TableBounds {
    /// Highest index below the last one.
    below: Option<u32>,
    /// Highest index at or beyond the count.
    above: Option<u32>,
    /// The last index (`count - 1`) was reached.
    last: Option<u32>,
}

/// The review items an evaluated check raises.
fn review_check(
    e: &ClaimEntry,
    check: &Check,
    TableBounds { below, above, last }: TableBounds,
    evaluable: usize,
    any_run: bool,
    review: &mut Vec<ReviewItem>,
) {
    let counted = e.evidence.iter().any(|r| !r.perturbed);
    if let Some(h) = above {
        let count = check.claimed_count().unwrap_or(0);
        review.push(ReviewItem {
            kind: "table-count-above".into(),
            subject: e.id.clone(),
            detail: format!(
                "an edge from a reader reaches index {h}, at or beyond the claimed count {count}; reader edges can be direct calls rather than dispatches, so this is not a contradiction"
            ),
        });
    }
    if let Some(h) = last {
        let count = check.claimed_count().unwrap_or(0);
        review.push(ReviewItem {
            kind: "table-count-last-index".into(),
            subject: e.id.clone(),
            detail: format!(
                "an edge from a reader reaches the last index {h} of the claimed count {count}; a reader edge can be a direct call rather than a dispatch, so it does not verify the count"
            ),
        });
    }
    if let (Some(h), false) = (below, counted) {
        let count = check.claimed_count().unwrap_or(0);
        review.push(ReviewItem {
            kind: "table-count-below".into(),
            subject: e.id.clone(),
            detail: format!(
                "highest observed index {h} of claimed count {count}; not a contradiction"
            ),
        });
    }
    if any_run && evaluable == 0 {
        review.push(ReviewItem {
            kind: "not-evaluable".into(),
            subject: e.id.clone(),
            detail: format!(
                "not evaluable in any run: {}",
                e.not_evaluable
                    .iter()
                    .map(|n| format!("{}: {}", n.run, n.reason))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        });
    } else if evaluable > 0
        && e.evidence.is_empty()
        && below.is_none()
        && above.is_none()
        && last.is_none()
    {
        review.push(ReviewItem {
            kind: "no-observation".into(),
            subject: e.id.clone(),
            detail: format!("{} check: no run observed it", check.kind()),
        });
    }
    if !e.perturbed_runs.is_empty() && !counted {
        review.push(ReviewItem {
            kind: "perturbed-only".into(),
            subject: e.id.clone(),
            detail: format!(
                "observed only in runs poked on a variable it depends on: {}",
                e.perturbed_runs.join(", ")
            ),
        });
    }
}

/// The review items about a claim that hold whether or not it has a check.
fn review_claim(e: &ClaimEntry, review: &mut Vec<ReviewItem>) {
    if e.confidence.as_deref() == Some("confirmed")
        && !matches!(e.status, Status::Verified | Status::Contradicted)
    {
        review.push(ReviewItem {
            kind: "confirmed-no-observation".into(),
            subject: e.id.clone(),
            detail: "confirmed in the facts, no resolving observation".into(),
        });
    }
    if !e.unresolved_about.is_empty() {
        review.push(ReviewItem {
            kind: "unanchored".into(),
            subject: e.id.clone(),
            detail: format!("about does not resolve: {}", e.unresolved_about.join(", ")),
        });
    }
}

/// Evaluate every claim against the runs and fill in the claims, routine
/// statuses, reasons and review items of `s` (after the coverage join).
pub fn apply(s: &mut Snapshot, input: &ClaimsInput) {
    let mask = s.address_mask;
    s.state_sources = input
        .config
        .states
        .iter()
        .map(|st| (st.name.clone(), st.source.clone()))
        .collect();
    let mut warnings: Vec<String> = Vec::new();
    let pending: Vec<Pending> = input
        .facts
        .iter()
        .map(|f| fact_pending(f, input, mask))
        .chain(
            input
                .claims
                .claims
                .values()
                .map(|c| claim_pending(c, input, mask, &mut warnings)),
        )
        .collect();

    let table_address = |id: &str| -> Option<u64> {
        input
            .facts
            .iter()
            .find(|f| f.fact.id == id)
            .and_then(|f| f.fact.address())
            .and_then(parse_address)
            .map(|a| apply_mask(a, mask))
    };
    let mut runs: Vec<&EvidenceRun> = input
        .runs
        .iter()
        .filter_map(|r| match r {
            RunInput::Resolved(r) => Some(r.as_ref()),
            RunInput::Unresolved { .. } => None,
        })
        .collect();
    runs.sort_by(|a, b| a.id.cmp(&b.id));
    let mut review: Vec<ReviewItem> = Vec::new();

    let evaluator = Evaluator {
        s,
        input,
        runs,
        ranges: variable_ranges(input.facts, mask),
        table_address: &table_address,
    };
    let mut claims: Vec<ClaimEntry> = Vec::new();
    for p in pending {
        let mut e = p.entry;
        match &p.check {
            Some((check, depends_on)) => evaluator.evaluate(&mut e, check, depends_on, &mut review),
            None => e.status = e.base,
        }
        review_claim(&e, &mut review);
        claims.push(e);
    }
    claims.sort_by(|a, b| a.id.cmp(&b.id));

    for d in s.dispatch.iter().filter(|d| !d.ambiguous.is_empty()) {
        review.push(ReviewItem {
            kind: "ambiguous-index".into(),
            subject: d.name.clone(),
            detail: format!(
                "ambiguous index {} of {}: its target repeats in the table or is also entered directly; not counted as observed",
                d.ambiguous
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                d.name
            ),
        });
    }
    routine_statuses(s, &claims, input.llm);
    apply_reasons(s, input.reasons, &mut review);

    review.sort();
    review.dedup();
    warnings.sort();
    warnings.dedup();
    s.claims = claims;
    s.review = review;
    s.warnings = warnings;
    s.llm_artifacts = input.llm.count;
}

/// Each routine's role claim and status: an anchored `routine` fact, else a
/// claims-file claim about it, else `inferred` with an LLM purpose, else `open`.
/// A claim whose addresses all lie inside the routine, none at its entry, is
/// anchored to the routine and its block but is not the routine's role.
fn routine_statuses(s: &mut Snapshot, claims: &[ClaimEntry], llm: &LlmArtifacts) {
    for r in &mut s.routines {
        let sets_role = |c: &&ClaimEntry| {
            c.is_about(&r.entity_id)
                && (c.addresses.is_empty()
                    || c.addresses.contains(&r.address)
                    || !c
                        .addresses
                        .iter()
                        .any(|a| r.ranges.iter().any(|&(lo, hi)| lo <= *a && *a <= hi)))
        };
        let role = claims
            .iter()
            .filter(sets_role)
            .find(|c| c.kind.as_deref() == Some("routine"))
            .or_else(|| claims.iter().filter(sets_role).find(|c| c.origin != "fact"));
        r.llm_purpose = llm.purposes.contains(&r.entity_id);
        match role {
            Some(c) => {
                r.role = Some(c.id.clone());
                r.status = c.status;
            }
            None => {
                r.role = None;
                r.status = if r.llm_purpose {
                    Status::Inferred
                } else {
                    Status::Open
                };
            }
        }
    }
}

fn given(r: &Reason) -> GivenReason {
    GivenReason {
        target: r.target,
        kind: r.kind.clone(),
        basis: r.basis.clone(),
        reason: r.reason.clone(),
        by: r.by.clone(),
        evidence: r.evidence.clone(),
    }
}

/// Attach reasons to blocks and routines. A block takes its own reason, else
/// its routine's. A reason for code that runs is a review item.
fn apply_reasons(s: &mut Snapshot, reasons: &[Reason], review: &mut Vec<ReviewItem>) {
    for r in &mut s.routines {
        r.reasons.clear();
        r.unreached = false;
    }
    for b in &mut s.blocks {
        b.reason = None;
    }
    for reason in reasons {
        let g = given(reason);
        let target = fmt_addr(reason.target);
        match reason.kind.as_str() {
            "routine" => {
                let Ok(i) = s
                    .routines
                    .binary_search_by_key(&reason.target, |r| r.address)
                else {
                    review.push(ReviewItem {
                        kind: "reason-target-unknown".into(),
                        subject: target,
                        detail: "reason for a routine that is not in the code map".into(),
                    });
                    continue;
                };
                let routine = &mut s.routines[i];
                if routine.reached {
                    review.push(ReviewItem {
                        kind: "reason-for-running-code".into(),
                        subject: target.clone(),
                        detail: format!(
                            "reason given for code that runs: routine {}",
                            routine.name
                        ),
                    });
                }
                routine.reasons.push(g.clone());
                for &b in &routine.blocks {
                    if s.blocks[b]
                        .reason
                        .as_ref()
                        .is_none_or(|x| x.kind == "routine")
                    {
                        s.blocks[b].reason = Some(g.clone());
                    }
                }
            }
            _ => {
                let Some(bi) = s.blocks.iter().position(|b| b.start == reason.target) else {
                    review.push(ReviewItem {
                        kind: "reason-target-unknown".into(),
                        subject: target,
                        detail: "reason for a block that is not in the code map".into(),
                    });
                    continue;
                };
                if s.blocks[bi].reached {
                    review.push(ReviewItem {
                        kind: "reason-for-running-code".into(),
                        subject: target.clone(),
                        detail: "reason given for code that runs: block".into(),
                    });
                }
                s.blocks[bi].reason = Some(g.clone());
                let f = s.blocks[bi].function;
                if let Ok(i) = s.routines.binary_search_by_key(&f, |r| r.address) {
                    s.routines[i].reasons.push(g);
                }
            }
        }
    }
    // The same "enough reason" rule as for blocks: a player-facing routine
    // needs a `shown` or `waiver` reason; an inferred one alone leaves it
    // static-only, needing a reason. A routine is unreached only with a
    // routine-level reason that is enough, or when every one of its blocks
    // has a reason that is enough: a reason for one block does not move the
    // whole routine.
    for r in &mut s.routines {
        let routine_level = r
            .reasons
            .iter()
            .any(|g| g.kind == "routine" && basis_enough(&g.basis, r.player_facing));
        let every_block = !r.blocks.is_empty()
            && r.blocks
                .iter()
                .all(|&b| reason_enough(&s.blocks[b], r.player_facing));
        r.unreached = !r.reached && (routine_level || every_block);
    }
}

/// True when a reason of this basis is enough: `shown` or `waiver` in a
/// player-facing routine, any basis elsewhere.
fn basis_enough(basis: &str, player_facing: bool) -> bool {
    !player_facing || basis == "shown" || basis == "waiver"
}

/// True when a static-only block has a reason that is enough: `shown` or
/// `waiver` in a player-facing routine, any basis elsewhere.
pub fn reason_enough(block: &Block, player_facing: bool) -> bool {
    match &block.reason {
        None => false,
        Some(r) => basis_enough(&r.basis, player_facing),
    }
}
