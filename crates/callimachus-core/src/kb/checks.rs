//! Checks: how one run's observations bear on a claim.
//!
//! A check is one JSON object with a single key naming its kind. Each kind
//! names the variables it reads ([`Check::variables`]) and evaluates one
//! resolved run at a time ([`Check::evaluate`]): the run cannot evaluate it
//! (`Err(reason)`), or it yields observations that support or contradict
//! the claim. Absence of an observation is never a contradiction.
//!
//! To add a kind: a variant, its `parse` arm, its `variables` and an
//! `evaluate` arm returning [`Outcome`].

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::corrections::address::{apply_mask, parse_address};

use super::condition::{Condition, INPUT_VAR};
use super::config::KbConfig;
use super::coverage::{resolve_var, watched_id};
use super::evidence::EvidenceRun;
use super::snapshot::{DispatchObservation, Effect, fmt_addr};

/// Check kinds, as written.
pub const CHECK_KINDS: [&str; 6] = [
    "executes",
    "executes_only_when",
    "value_unchanged_across",
    "value_after",
    "values_within",
    "table_count",
];

/// A segment boundary where `var` goes from `from` to `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub var: String,
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Supported by any `at` pc executed in a state where `when` holds (or
    /// any state). Never contradicts.
    Executes {
        at: Vec<u64>,
        when: Option<Condition>,
    },
    /// Contradicted by an `at` pc executed in a state where `when` is false;
    /// supported when every such execution was in a state where it holds.
    ExecutesOnlyWhen { at: Vec<u64>, when: Condition },
    /// `var` is equal before and at every observed transition.
    ValueUnchangedAcross { var: String, transition: Transition },
    /// `var` equals `equals` in the segment at every observed transition.
    ValueAfter {
        var: String,
        transition: Transition,
        equals: i64,
    },
    /// Every observed value of `var` is inside the bounds.
    ValuesWithin {
        var: String,
        within: Option<Vec<i64>>,
        min: Option<i64>,
        max: Option<i64>,
    },
    /// A code table has `count` entries; uses the observed dispatch indices.
    TableCount { table: TableRef, count: u64 },
}

/// A table named by a check: a `table` fact id or an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableRef {
    Fact(String),
    Address(u64),
}

/// What the parser needs to know about facts and named states.
pub struct CheckContext<'a> {
    pub config: &'a KbConfig,
    /// True when the id names a current `variable` fact.
    pub is_variable: &'a dyn Fn(&str) -> bool,
    /// True when the id names a current `table` fact.
    pub is_table: &'a dyn Fn(&str) -> bool,
}

/// A parse error: JSON path and reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckError {
    pub path: String,
    pub reason: String,
}

fn err(path: &str, reason: impl Into<String>) -> CheckError {
    CheckError {
        path: path.to_string(),
        reason: reason.into(),
    }
}

/// An integer: a JSON integer or a `0x` hex string.
fn integer(v: Option<&Value>, path: &str) -> Result<i64, CheckError> {
    let v = v.ok_or_else(|| err(path, "missing"))?;
    if let Some(i) = v.as_i64() {
        return Ok(i);
    }
    if let Some(s) = v.as_str()
        && let Some(a) = parse_address(s)
        && let Ok(i) = i64::try_from(a)
    {
        return Ok(i);
    }
    Err(err(path, "expected an integer"))
}

fn object<'v>(v: &'v Value, path: &str) -> Result<&'v serde_json::Map<String, Value>, CheckError> {
    v.as_object().ok_or_else(|| err(path, "expected an object"))
}

fn only_keys(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    allowed: &[&str],
) -> Result<(), CheckError> {
    match obj.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(err(
            &format!("{path}.{k}"),
            format!("unknown key (expected {})", allowed.join(", ")),
        )),
        None => Ok(()),
    }
}

impl Check {
    /// Parse `{"<kind>": {...}}`. Error paths start at `path`.
    pub fn parse(v: &Value, path: &str, ctx: &CheckContext) -> Result<Check, CheckError> {
        let obj = object(v, path)?;
        let (kind, body) = match (obj.len(), obj.iter().next()) {
            (1, Some((k, b))) => (k.as_str(), b),
            _ => {
                return Err(err(
                    path,
                    format!("a check has exactly one key: {}", CHECK_KINDS.join(", ")),
                ));
            }
        };
        let at = format!("{path}.{kind}");
        let body_obj = object(body, &at)?;
        let var = |key: &str| -> Result<String, CheckError> {
            let p = format!("{at}.{key}");
            let id = body_obj
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| err(&p, "expected a variable id"))?;
            if id != INPUT_VAR && !(ctx.is_variable)(id) {
                return Err(err(&p, format!("`{id}` is not a variable fact")));
            }
            Ok(id.to_string())
        };
        let condition = |key: &str| -> Result<Condition, CheckError> {
            let p = format!("{at}.{key}");
            let src = body_obj.get(key).ok_or_else(|| err(&p, "missing"))?;
            let c = Condition::parse_at(src, &p).map_err(|e| err(&e.path, e.reason))?;
            for (v, vp) in c.variable_paths() {
                if v != INPUT_VAR && !(ctx.is_variable)(&v) {
                    return Err(err(
                        &format!("{p}{}", &vp[1..]),
                        format!("`{v}` is not a variable fact"),
                    ));
                }
            }
            for name in c.state_names() {
                if ctx.config.state(&name).is_none() {
                    return Err(err(&p, format!("unknown named state `{name}`")));
                }
            }
            Ok(c)
        };
        let addresses = || -> Result<Vec<u64>, CheckError> {
            let p = format!("{at}.at");
            let items = body_obj
                .get("at")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .ok_or_else(|| err(&p, "expected a non-empty list of addresses"))?;
            items
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    a.as_str()
                        .and_then(parse_address)
                        .ok_or_else(|| err(&format!("{p}[{i}]"), "expected a `0x` address"))
                })
                .collect()
        };
        let transition = || -> Result<Transition, CheckError> {
            let p = format!("{at}.transition");
            let t = object(
                body_obj
                    .get("transition")
                    .ok_or_else(|| err(&p, "missing"))?,
                &p,
            )?;
            only_keys(t, &p, &["var", "from", "to"])?;
            let id = t
                .get("var")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| err(&format!("{p}.var"), "expected a variable id"))?;
            if id != INPUT_VAR && !(ctx.is_variable)(id) {
                return Err(err(
                    &format!("{p}.var"),
                    format!("`{id}` is not a variable fact"),
                ));
            }
            Ok(Transition {
                var: id.to_string(),
                from: integer(t.get("from"), &format!("{p}.from"))?,
                to: integer(t.get("to"), &format!("{p}.to"))?,
            })
        };
        Ok(match kind {
            "executes" => {
                only_keys(body_obj, &at, &["at", "when"])?;
                Check::Executes {
                    at: addresses()?,
                    when: match body_obj.get("when") {
                        None => None,
                        Some(_) => Some(condition("when")?),
                    },
                }
            }
            "executes_only_when" => {
                only_keys(body_obj, &at, &["at", "when"])?;
                Check::ExecutesOnlyWhen {
                    at: addresses()?,
                    when: condition("when")?,
                }
            }
            "value_unchanged_across" => {
                only_keys(body_obj, &at, &["var", "transition"])?;
                Check::ValueUnchangedAcross {
                    var: var("var")?,
                    transition: transition()?,
                }
            }
            "value_after" => {
                only_keys(body_obj, &at, &["var", "transition", "equals"])?;
                Check::ValueAfter {
                    var: var("var")?,
                    transition: transition()?,
                    equals: integer(body_obj.get("equals"), &format!("{at}.equals"))?,
                }
            }
            "values_within" => {
                only_keys(body_obj, &at, &["var", "in", "min", "max"])?;
                let within = match body_obj.get("in") {
                    None => None,
                    Some(v) => {
                        let p = format!("{at}.in");
                        let items = v
                            .as_array()
                            .filter(|a| !a.is_empty())
                            .ok_or_else(|| err(&p, "expected a non-empty list of integers"))?;
                        Some(
                            items
                                .iter()
                                .enumerate()
                                .map(|(i, x)| integer(Some(x), &format!("{p}[{i}]")))
                                .collect::<Result<Vec<_>, _>>()?,
                        )
                    }
                };
                let bound = |key: &str| -> Result<Option<i64>, CheckError> {
                    match body_obj.get(key) {
                        None => Ok(None),
                        Some(v) => integer(Some(v), &format!("{at}.{key}")).map(Some),
                    }
                };
                let (min, max) = (bound("min")?, bound("max")?);
                if within.is_none() && min.is_none() && max.is_none() {
                    return Err(err(&at, "needs `in`, `min` or `max`"));
                }
                Check::ValuesWithin {
                    var: var("var")?,
                    within,
                    min,
                    max,
                }
            }
            "table_count" => {
                only_keys(body_obj, &at, &["table", "count"])?;
                let p = format!("{at}.table");
                let name = body_obj
                    .get("table")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| err(&p, "expected a table fact id or an address"))?;
                let table = match parse_address(name) {
                    Some(a) if name.starts_with("0x") || name.starts_with("0X") => {
                        TableRef::Address(a)
                    }
                    _ if (ctx.is_table)(name) => TableRef::Fact(name.to_string()),
                    _ => {
                        return Err(err(&p, format!("`{name}` is not a table fact or address")));
                    }
                };
                let count = integer(body_obj.get("count"), &format!("{at}.count"))?;
                if count <= 0 {
                    return Err(err(&format!("{at}.count"), "expected a positive count"));
                }
                Check::TableCount {
                    table,
                    count: count as u64,
                }
            }
            other => {
                return Err(err(
                    &format!("{path}.{other}"),
                    format!(
                        "unknown check kind (expected one of {})",
                        CHECK_KINDS.join(", ")
                    ),
                ));
            }
        })
    }

    /// `table_count` only: the number of entries the check claims.
    pub fn claimed_count(&self) -> Option<u64> {
        match self {
            Check::TableCount { count, .. } => Some(*count),
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Check::Executes { .. } => "executes",
            Check::ExecutesOnlyWhen { .. } => "executes_only_when",
            Check::ValueUnchangedAcross { .. } => "value_unchanged_across",
            Check::ValueAfter { .. } => "value_after",
            Check::ValuesWithin { .. } => "values_within",
            Check::TableCount { .. } => "table_count",
        }
    }

    /// The variables the check reads (named states' variables included).
    pub fn variables(&self, config: &KbConfig) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut cond_vars = |c: &Condition| {
            out.extend(c.variables());
            for name in c.state_names() {
                if let Some(s) = config.state(&name) {
                    out.extend(s.when.variables());
                }
            }
        };
        match self {
            Check::Executes { when, .. } => {
                if let Some(c) = when {
                    cond_vars(c);
                }
            }
            Check::ExecutesOnlyWhen { when, .. } => cond_vars(when),
            Check::ValueUnchangedAcross { var, transition }
            | Check::ValueAfter {
                var, transition, ..
            } => {
                out.insert(var.clone());
                out.insert(transition.var.clone());
            }
            Check::ValuesWithin { var, .. } => {
                out.insert(var.clone());
            }
            Check::TableCount { .. } => {}
        }
        out
    }
}

// ── Evaluation ──────────────────────────────────────────────────────────────

/// What a check needs besides the run.
pub struct EvalContext<'a> {
    pub config: &'a KbConfig,
    /// Masked addresses of the variable facts, by id.
    pub variables: &'a BTreeMap<String, u64>,
    pub mask: Option<u64>,
    /// The run's state id → named states its values satisfy.
    pub named: &'a BTreeMap<u32, Vec<String>>,
    pub dispatch: &'a [DispatchObservation],
    /// A table fact id → its masked address.
    pub table_address: &'a dyn Fn(&str) -> Option<u64>,
}

/// One run's observation bearing on a claim (one per run and effect).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub effect: Effect,
    pub first: u64,
    pub last: u64,
    /// The run file it comes from (`coverage.jsonl`, `timeline.jsonl`, `edges.jsonl`).
    pub file: &'static str,
    pub states: Vec<String>,
    pub detail: String,
}

/// What one run says about a check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub observations: Vec<Observation>,
    /// `table_count` only: the run's highest index, below `count - 1`
    /// (a review item, not a contradiction).
    pub below: Option<u32>,
    /// `table_count` only: the run's highest index, at or beyond `count`
    /// (a review item: dispatch evidence from reader edges is never a
    /// contradiction).
    pub above: Option<u32>,
}

/// Observations of one effect in one run, merged into one record.
struct Acc {
    first: u64,
    last: u64,
    states: BTreeSet<String>,
    /// `(first frame, detail)` of the earliest instance.
    earliest: (u64, String),
    instances: u32,
}

impl Acc {
    fn add(slot: &mut Option<Acc>, first: u64, last: u64, states: &[String], detail: String) {
        match slot {
            None => {
                *slot = Some(Acc {
                    first,
                    last,
                    states: states.iter().cloned().collect(),
                    earliest: (first, detail),
                    instances: 1,
                })
            }
            Some(a) => {
                a.first = a.first.min(first);
                a.last = a.last.max(last);
                a.states.extend(states.iter().cloned());
                if (first, &detail) < (a.earliest.0, &a.earliest.1) {
                    a.earliest = (first, detail);
                }
                a.instances += 1;
            }
        }
    }

    /// The observations of one run: a contradiction wins over support.
    fn verdict(
        against: Option<Acc>,
        support: Option<Acc>,
        file: &'static str,
        unit: &str,
    ) -> Vec<Observation> {
        Acc::finish(against, Effect::Contradicts, file, unit)
            .or_else(|| Acc::finish(support, Effect::Supports, file, unit))
            .into_iter()
            .collect()
    }

    fn finish(
        slot: Option<Acc>,
        effect: Effect,
        file: &'static str,
        unit: &str,
    ) -> Option<Observation> {
        let a = slot?;
        let mut detail = a.earliest.1;
        if a.instances > 1 {
            detail.push_str(&format!(" (and {} more {unit})", a.instances - 1));
        }
        Some(Observation {
            effect,
            first: a.first,
            last: a.last,
            file,
            states: a.states.into_iter().collect(),
            detail,
        })
    }
}

/// `{var.flow:4, input:0}`: a state's values.
fn state_text(values: Option<&BTreeMap<String, i64>>) -> String {
    let inner = values
        .map(|v| {
            v.iter()
                .map(|(k, x)| format!("{k}:{x}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    format!("{{{inner}}}")
}

impl Check {
    /// Evaluate the check against one resolved run.
    pub fn evaluate(&self, run: &EvidenceRun, ctx: &EvalContext) -> Result<Outcome, String> {
        match self {
            Check::Executes { at, when } => self.eval_executes(run, ctx, at, when.as_ref(), false),
            Check::ExecutesOnlyWhen { at, when } => {
                self.eval_executes(run, ctx, at, Some(when), true)
            }
            Check::ValueUnchangedAcross { var, transition } => {
                eval_transition(run, ctx, var, transition, &|before, after| {
                    (before == after, format!("{before} -> {after}"))
                })
            }
            Check::ValueAfter {
                var,
                transition,
                equals,
            } => eval_transition(run, ctx, var, transition, &|_, after| {
                (after == *equals, format!("{after} (claimed {equals})"))
            }),
            Check::ValuesWithin {
                var,
                within,
                min,
                max,
            } => eval_within(run, ctx, var, within.as_deref(), *min, *max),
            Check::TableCount { table, count } => eval_table(run, ctx, table, *count),
        }
    }

    fn eval_executes(
        &self,
        run: &EvidenceRun,
        ctx: &EvalContext,
        at: &[u64],
        when: Option<&Condition>,
        only: bool,
    ) -> Result<Outcome, String> {
        // Per run state: does `when` hold? (`None` = no value in that state.)
        let holds: Option<BTreeMap<u32, Option<bool>>> = match when {
            None => None,
            Some(c) => {
                let c = c.expand_states(&|n| ctx.config.state(n).map(|s| s.when.clone()))?;
                let mut ids = BTreeMap::new();
                for var in c.variables() {
                    ids.insert(
                        var.clone(),
                        resolve_var(&var, &run.watch, ctx.variables, ctx.mask)?,
                    );
                }
                Some(
                    run.data
                        .states
                        .iter()
                        .map(|(k, values)| {
                            (
                                *k,
                                c.eval(&|v| ids.get(v).and_then(|id| values.get(id)).copied()),
                            )
                        })
                        .collect(),
                )
            }
        };
        let targets: BTreeSet<u64> = at.iter().map(|&a| apply_mask(a, ctx.mask)).collect();
        let (mut support, mut against) = (None, None);
        for row in &run.data.coverage {
            if !targets.contains(&apply_mask(row.pc, ctx.mask)) {
                continue;
            }
            let holds_here = match &holds {
                None => Some(true),
                Some(m) => m.get(&row.state).copied().flatten(),
            };
            let states = ctx.named.get(&row.state).cloned().unwrap_or_default();
            let detail = format!(
                "executed at {} in state {}, frames {}-{}",
                fmt_addr(row.pc),
                state_text(run.data.states.get(&row.state)),
                row.first,
                row.last
            );
            match holds_here {
                Some(true) => Acc::add(&mut support, row.first, row.last, &states, detail),
                Some(false) if only => Acc::add(&mut against, row.first, row.last, &states, detail),
                _ => {}
            }
        }
        // `executes_only_when` is supported only when no execution was
        // outside the condition.
        Ok(Outcome {
            observations: Acc::verdict(against, support, "coverage.jsonl", "rows"),
            ..Outcome::default()
        })
    }
}

/// The watch id of `var` in the run's timeline, or why the run cannot evaluate it.
fn timeline_id(run: &EvidenceRun, ctx: &EvalContext, var: &str) -> Result<String, String> {
    if var != INPUT_VAR && !ctx.variables.contains_key(var) {
        return Err(format!("`{var}` is not a variable fact"));
    }
    watched_id(var, &run.watch, ctx.variables, ctx.mask)
        .ok_or_else(|| format!("does not watch {var}"))
}

/// Walk the timeline's transitions of `t`; `judge(before, after)` says
/// whether `var` before/at the boundary supports the claim, and a detail.
fn eval_transition(
    run: &EvidenceRun,
    ctx: &EvalContext,
    var: &str,
    t: &Transition,
    judge: &dyn Fn(i64, i64) -> (bool, String),
) -> Result<Outcome, String> {
    let vid = timeline_id(run, ctx, var)?;
    let tid = timeline_id(run, ctx, &t.var)?;
    let (mut support, mut against) = (None, None);
    for pair in run.data.timeline.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        if prev.values.get(&tid) != Some(&t.from) || cur.values.get(&tid) != Some(&t.to) {
            continue;
        }
        let (Some(&before), Some(&after)) = (prev.values.get(&vid), cur.values.get(&vid)) else {
            continue;
        };
        let (ok, what) = judge(before, after);
        let mut states: BTreeSet<String> = BTreeSet::new();
        for k in [prev.state, cur.state] {
            states.extend(ctx.named.get(&k).cloned().unwrap_or_default());
        }
        let states: Vec<String> = states.into_iter().collect();
        let detail = format!(
            "{var} {what} at {} {} -> {}, frame {}",
            t.var, t.from, t.to, cur.first
        );
        let slot = if ok { &mut support } else { &mut against };
        Acc::add(slot, prev.first, cur.last, &states, detail);
    }
    let mut observations = Vec::new();
    observations.extend(Acc::finish(
        against,
        Effect::Contradicts,
        "timeline.jsonl",
        "transitions",
    ));
    observations.extend(Acc::finish(
        support,
        Effect::Supports,
        "timeline.jsonl",
        "transitions",
    ));
    Ok(Outcome {
        observations,
        ..Outcome::default()
    })
}

fn eval_within(
    run: &EvidenceRun,
    ctx: &EvalContext,
    var: &str,
    within: Option<&[i64]>,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<Outcome, String> {
    let vid = timeline_id(run, ctx, var)?;
    let inside = |v: i64| {
        within.is_none_or(|w| w.contains(&v))
            && min.is_none_or(|m| v >= m)
            && max.is_none_or(|m| v <= m)
    };
    let bounds = {
        let mut parts = Vec::new();
        if let Some(w) = within {
            parts.push(format!(
                "in [{}]",
                w.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
            ));
        }
        if let Some(m) = min {
            parts.push(format!("min {m}"));
        }
        if let Some(m) = max {
            parts.push(format!("max {m}"));
        }
        parts.join(", ")
    };
    let (mut support, mut against) = (None, None);
    for seg in &run.data.timeline {
        let Some(&v) = seg.values.get(&vid) else {
            continue;
        };
        let states = ctx.named.get(&seg.state).cloned().unwrap_or_default();
        if inside(v) {
            let detail = format!(
                "{var} = {v} within {bounds}, frames {}-{}",
                seg.first, seg.last
            );
            Acc::add(&mut support, seg.first, seg.last, &states, detail);
        } else {
            let detail = format!(
                "{var} = {v} outside {bounds}, frames {}-{}",
                seg.first, seg.last
            );
            Acc::add(&mut against, seg.first, seg.last, &states, detail);
        }
    }
    Ok(Outcome {
        observations: Acc::verdict(against, support, "timeline.jsonl", "segments"),
        ..Outcome::default()
    })
}

fn eval_table(
    run: &EvidenceRun,
    ctx: &EvalContext,
    table: &TableRef,
    count: u64,
) -> Result<Outcome, String> {
    let (address, label) = match table {
        TableRef::Address(a) => (apply_mask(*a, ctx.mask), fmt_addr(*a)),
        TableRef::Fact(id) => (
            (ctx.table_address)(id).ok_or_else(|| format!("table fact {id} has no address"))?,
            id.clone(),
        ),
    };
    let d = ctx
        .dispatch
        .iter()
        .find(|d| apply_mask(d.address, ctx.mask) == address)
        .ok_or_else(|| format!("no decoded code-table targets for {label} in the bundle"))?;
    let Some(dr) = d.per_run.iter().find(|r| r.run == run.id) else {
        return Ok(Outcome::default());
    };
    let h = dr.highest as u64;
    let obs = |effect, detail: String| Observation {
        effect,
        first: dr.frame,
        last: dr.frame,
        file: "edges.jsonl",
        states: vec![],
        detail,
    };
    Ok(if h >= count {
        // An edge from a reader to a table target can be a direct call, not
        // a dispatch, and the edge data cannot tell which: reader edges alone
        // never contradict a count. The index is a review item.
        Outcome {
            observations: vec![],
            above: Some(dr.highest),
            ..Outcome::default()
        }
    } else if h + 1 == count {
        Outcome {
            observations: vec![obs(
                Effect::Supports,
                format!(
                    "dispatch to the last index {h} of {count}, frame {}",
                    dr.frame
                ),
            )],
            ..Outcome::default()
        }
    } else {
        Outcome {
            observations: vec![],
            below: Some(dr.highest),
            ..Outcome::default()
        }
    })
}
