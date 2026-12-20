//! The coverage report (text and JSON), expansions, the build diff line and
//! the code-seeds file. Pure functions of snapshots.

use std::collections::{BTreeMap, BTreeSet};

use crate::corrections::address::parse_address;

use serde_json::{Value, json};

use super::config::ANY_STATE;
use super::fresh::ShownStatus;
use super::snapshot::*;
use super::status::reason_enough;

/// Evidence budget per program image, in bytes (5 GB).
pub const EVIDENCE_BUDGET: u64 = 5_000_000_000;
/// Runs larger than this are named in the report (100 MB).
pub const LARGE_RUN: u64 = 100_000_000;
/// Lines shown per list section in the text report.
const SECTION_LINES: usize = 20;

/// Every expansion key `kb show` and the `coverage` tool accept.
pub const EXPANSION_KEYS: [&str; 29] = [
    "routines.reached",
    "routines.static-only",
    "routines.unreached",
    "routines.without-c",
    "blocks.static-only",
    "blocks.needs-reason",
    "claims",
    "claims.verified",
    "claims.inferred",
    "claims.contradicted",
    "claims.open",
    "claims.changed",
    "claims.external",
    "claims.perturbed",
    "review",
    "hidden",
    "outside-image",
    "mid-block",
    "overlaps",
    "executed-in-data",
    "bytes.code",
    "bytes.data-table",
    "bytes.asset",
    "bytes.fill",
    "bytes.unreached",
    "bytes.unclassified",
    "runs",
    "runs.unresolved",
    "runs.poked",
];

/// `n / d` as a percentage with one decimal, rounded half up, using
/// integer arithmetic only.
pub fn percent(n: u64, d: u64) -> String {
    if d == 0 {
        return "0.0".into();
    }
    let tenths = (n as u128 * 2000 + d as u128) / (2 * d as u128);
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn tenths(n: u64, d: u64) -> i128 {
    if d == 0 {
        return 0;
    }
    ((n as u128 * 2000 + d as u128) / (2 * d as u128)) as i128
}

/// `524288` → `524,288`.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Decimal size with one decimal: `1.2 GB`, `340.0 MB`, `12 B`.
pub fn human_bytes(n: u64) -> String {
    let units = [(1_000_000_000u64, "GB"), (1_000_000, "MB"), (1_000, "KB")];
    for (unit, name) in units {
        if n >= unit {
            let t = (n as u128 * 20 + unit as u128) / (2 * unit as u128);
            return format!("{}.{} {name}", t / 10, t % 10);
        }
    }
    format!("{n} B")
}

fn signed(n: i128) -> String {
    if n < 0 {
        n.to_string()
    } else {
        format!("+{n}")
    }
}

fn signed_tenths(t: i128) -> String {
    let sign = if t < 0 { "-" } else { "+" };
    let a = t.unsigned_abs();
    format!("{sign}{}.{}", a / 10, a % 10)
}

/// Options for expansions.
#[derive(Debug, Clone, Default)]
pub struct ExpandOptions {
    pub topic: Option<String>,
    pub player_facing: bool,
    /// `blocks.needs-reason` only: keep routines with one of these basis
    /// kinds (`write`, `table`, `read`, `callee`, `fact`); empty keeps all.
    pub basis: Vec<String>,
    pub limit: Option<usize>,
}

/// Headline numbers for a snapshot, optionally restricted to one topic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub routines: u64,
    pub reached: u64,
    pub static_only: u64,
    pub unreached: u64,
    pub without_c: u64,
    pub blocks: u64,
    pub blocks_reached: u64,
    pub blocks_static_only: u64,
    pub hidden: u64,
    pub runs: u64,
    pub resolved: u64,
    pub unresolved: u64,
    pub truncated: u64,
    pub poked: u64,
    pub review_in_data: u64,
    pub review_overlaps: u64,
    pub review_mid_block: u64,
    /// Hidden regions inside an existing routine's range.
    pub review_hidden_inside: u64,
    pub claims: u64,
    pub verified: u64,
    pub inferred: u64,
    pub contradicted: u64,
    pub open: u64,
    /// Claim and reason review items.
    pub review_claims: u64,
}

impl Counts {
    /// Items needing review: executed-in-data, overlaps and mid-block entries.
    pub fn review_total(&self) -> u64 {
        self.review_in_data
            + self.review_overlaps
            + self.review_mid_block
            + self.review_hidden_inside
    }

    /// Claims with `status`.
    pub fn with_status(&self, status: Status) -> u64 {
        match status {
            Status::Verified => self.verified,
            Status::Inferred => self.inferred,
            Status::Contradicted => self.contradicted,
            Status::Open => self.open,
        }
    }
}

/// True when the claim is in `topic`: its own topic, or anchored to a
/// routine of that topic.
pub fn claim_in_topic(s: &Snapshot, c: &ClaimEntry, topic: Option<&str>) -> bool {
    let Some(t) = topic else {
        return true;
    };
    c.topic.as_deref() == Some(t)
        || c.anchors
            .iter()
            .any(|a| s.routine_by_entity(a).is_some_and(|r| r.has_topic(t)))
}

/// Claims in `topic` (all without one), in id order.
pub fn claims_in<'a>(
    s: &'a Snapshot,
    topic: Option<&'a str>,
) -> impl Iterator<Item = &'a ClaimEntry> {
    s.claims.iter().filter(move |c| claim_in_topic(s, c, topic))
}

/// Claims ordered contradicted first, then by id.
pub fn contradicted_first<'a>(claims: impl Iterator<Item = &'a ClaimEntry>) -> Vec<&'a ClaimEntry> {
    let mut v: Vec<&ClaimEntry> = claims.collect();
    v.sort_by(|a, b| {
        (a.status != Status::Contradicted, &a.id).cmp(&(b.status != Status::Contradicted, &b.id))
    });
    v
}

/// Review items about claims in `topic` (all reason items without a topic).
fn review_in<'a>(s: &'a Snapshot, topic: Option<&'a str>) -> Vec<&'a ReviewItem> {
    s.review
        .iter()
        .filter(|r| match (topic, s.claim(&r.subject)) {
            (None, _) => true,
            (Some(_), Some(c)) => claim_in_topic(s, c, topic),
            (Some(t), None) => {
                // A reason item: its target lies in a routine of the topic.
                crate::corrections::address::parse_address(&r.subject).is_some_and(|a| {
                    s.routines.iter().any(|x| {
                        x.has_topic(t) && x.ranges.iter().any(|&(lo, hi)| lo <= a && a <= hi)
                    })
                })
            }
        })
        .collect()
}

fn routines_in<'a>(s: &'a Snapshot, topic: Option<&'a str>) -> impl Iterator<Item = &'a Routine> {
    s.routines
        .iter()
        .filter(move |r| topic.is_none_or(|t| r.has_topic(t)))
}

/// Counts for the headline.
pub fn counts(s: &Snapshot, topic: Option<&str>) -> Counts {
    let mut c = Counts::default();
    for r in routines_in(s, topic) {
        c.routines += 1;
        if r.reached {
            c.reached += 1;
        } else if r.unreached {
            c.unreached += 1;
        } else {
            c.static_only += 1;
        }
        if !r.has_c {
            c.without_c += 1;
        }
    }
    let blocks: Vec<&Block> = match topic {
        None => s.blocks.iter().collect(),
        Some(t) => routines_in(s, Some(t))
            .flat_map(|r| r.blocks.iter().map(|&b| &s.blocks[b]))
            .collect(),
    };
    c.blocks = blocks.len() as u64;
    c.blocks_reached = blocks.iter().filter(|b| b.reached).count() as u64;
    c.blocks_static_only = c.blocks - c.blocks_reached;
    c.review_hidden_inside = s.hidden.iter().filter(|h| h.inside.is_some()).count() as u64;
    c.hidden = s.hidden.len() as u64 - c.review_hidden_inside;
    c.runs = s.runs.len() as u64;
    c.resolved = s.runs.iter().filter(|r| r.resolved()).count() as u64;
    c.unresolved = c.runs - c.resolved;
    c.truncated = s.runs.iter().filter(|r| r.truncated.is_some()).count() as u64;
    c.poked = s.runs.iter().filter(|r| r.poked && r.resolved()).count() as u64;
    c.review_in_data = s.executed_in_data.len() as u64;
    c.review_overlaps = s.bytes.overlaps.len() as u64;
    c.review_mid_block = s.mid_block.len() as u64;
    for cl in claims_in(s, topic) {
        c.claims += 1;
        match cl.status {
            Status::Verified => c.verified += 1,
            Status::Inferred => c.inferred += 1,
            Status::Contradicted => c.contradicted += 1,
            Status::Open => c.open += 1,
        }
    }
    c.review_claims = review_in(s, topic).len() as u64;
    c
}

fn topic_tags(r: &Routine) -> String {
    r.topics
        .iter()
        .map(|t| format!("{} by {}", t.topic, t.basis))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Merge the ranges of adjacent blocks: `[(start, end)]`.
fn merged_ranges(blocks: &[&Block]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for b in blocks {
        match out.last_mut() {
            Some(last) if b.start <= last.1 + 1 => last.1 = last.1.max(b.end),
            _ => out.push((b.start, b.end)),
        }
    }
    out
}

fn range_text(r: (u64, u64)) -> String {
    format!("{}-{}", fmt_addr(r.0), fmt_addr(r.1))
}

/// Player-facing routines (in `topic`, if given) with static-only blocks,
/// with those blocks.
fn player_facing_static<'a>(
    s: &'a Snapshot,
    topic: Option<&'a str>,
) -> Vec<(&'a Routine, Vec<&'a Block>)> {
    routines_in(s, topic)
        .filter(|r| r.player_facing)
        .filter_map(|r| {
            let bs: Vec<&Block> = r
                .blocks
                .iter()
                .map(|&b| &s.blocks[b])
                .filter(|b| !b.reached)
                .collect();
            (!bs.is_empty()).then_some((r, bs))
        })
        .collect()
}

/// A player-facing routine's static-only blocks, split by whether they have
/// a reason that is enough (`shown` or `waiver`).
struct PfRoutine<'a> {
    routine: &'a Routine,
    needs: Vec<&'a Block>,
    given: Vec<&'a Block>,
}

fn player_facing_split<'a>(s: &'a Snapshot, topic: Option<&'a str>) -> Vec<PfRoutine<'a>> {
    player_facing_static(s, topic)
        .into_iter()
        .map(|(r, bs)| {
            let (given, needs) = bs.into_iter().partition(|b| reason_enough(b, true));
            PfRoutine {
                routine: r,
                needs,
                given,
            }
        })
        .collect()
}

/// The basis of a routine's player-facing status, for a line of text.
fn basis_text(r: &Routine) -> String {
    r.player_facing_basis
        .iter()
        .map(|b| b.text())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Truncated runs that could have reached any of the blocks.
fn truncated_of(blocks: &[&Block]) -> Vec<String> {
    let set: BTreeSet<&str> = blocks
        .iter()
        .flat_map(|b| b.truncated_runs.iter().map(String::as_str))
        .collect();
    set.into_iter().map(str::to_string).collect()
}

fn truncated_text(runs: &[String]) -> String {
    if runs.is_empty() {
        String::new()
    } else {
        format!(" (a run was truncated: {})", runs.join(", "))
    }
}

fn ranges_text(blocks: &[&Block]) -> String {
    merged_ranges(blocks)
        .into_iter()
        .map(range_text)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `(waiver: owner accepts: debug path)`
fn reason_text(r: &GivenReason) -> String {
    format!("({}: {})", r.basis, r.reason)
}

/// Given-reason blocks grouped by reason, each with its ranges.
fn given_groups<'a>(blocks: &[&'a Block]) -> Vec<(&'a GivenReason, Vec<&'a Block>)> {
    let mut out: Vec<(&GivenReason, Vec<&Block>)> = Vec::new();
    for b in blocks {
        let Some(r) = &b.reason else { continue };
        match out.iter_mut().find(|(x, _)| *x == r) {
            Some((_, v)) => v.push(b),
            None => out.push((r, vec![b])),
        }
    }
    out
}

/// " (static-only may be a cut-short run: r1, r2)" or nothing.
fn truncated_note(runs: &Value) -> String {
    let ids: Vec<&str> = runs
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        String::new()
    } else {
        format!(" (a run was truncated: {})", ids.join(", "))
    }
}

fn where_text(h: &HiddenRegion) -> String {
    match &h.inside {
        Some(r) => format!(
            "inside routine {} {}'s range, not in its blocks: needs review",
            fmt_addr(r.address),
            r.name
        ),
        None => "outside every routine".into(),
    }
}

fn hidden_line(h: &HiddenRegion) -> String {
    let mut line = format!(
        "{} ({} instructions) {}; first run {} frame {}",
        fmt_addr(h.lowest),
        h.pcs,
        where_text(h),
        h.first.run,
        h.first.frame
    );
    if !h.entered_from.is_empty() {
        line.push_str("; entered from ");
        line.push_str(
            &h.entered_from
                .iter()
                .map(|e| fmt_addr(e.from))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    line
}

/// Topics present on routines, sorted; only `topic` when one is given.
fn shown_topics(s: &Snapshot, topic: Option<&str>) -> Vec<String> {
    let set: BTreeSet<&str> = s
        .routines
        .iter()
        .flat_map(|r| {
            r.topics
                .iter()
                .map(|t| t.topic.as_str())
                .chain(r.player_facing_basis.iter().map(|b| b.topic.as_str()))
        })
        .filter(|t| topic.is_none_or(|x| x == *t))
        .collect();
    set.into_iter().map(str::to_string).collect()
}

fn class_label(class: &str) -> &str {
    match class {
        "data-table" => "data tables",
        "asset" => "assets",
        other => other,
    }
}

/// The byte line(s) of the headline.
fn bytes_line(b: &Bytes) -> String {
    let order = [
        "code",
        "data-table",
        "asset",
        "fill",
        "unreached",
        "unclassified",
    ];
    let count = |c: &str| b.counts.get(c).copied().unwrap_or(0);
    match b.size {
        Some(size) => format!(
            "ROM {} bytes: {}",
            thousands(size),
            order
                .iter()
                .map(|c| format!("{} {}%", class_label(c), percent(count(c), size)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!(
            "ROM size unknown: {}",
            order[..5]
                .iter()
                .map(|c| format!("{} {} bytes", class_label(c), thousands(count(c))))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Line diff against the previous snapshot: items whose status changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Changed {
    pub routines: u64,
    pub blocks: u64,
    pub hidden: u64,
    pub claims: u64,
}

/// Claims whose status differs from the previous snapshot, or that appeared
/// or disappeared, by id.
pub fn changed_claims(s: &Snapshot, prev: &Snapshot) -> Vec<String> {
    let a: BTreeSet<(&str, Status)> = s.claims.iter().map(|c| (c.id.as_str(), c.status)).collect();
    let b: BTreeSet<(&str, Status)> = prev
        .claims
        .iter()
        .map(|c| (c.id.as_str(), c.status))
        .collect();
    let ids: BTreeSet<&str> = a.symmetric_difference(&b).map(|(id, _)| *id).collect();
    ids.into_iter().map(str::to_string).collect()
}

pub fn changed(s: &Snapshot, prev: &Snapshot) -> Changed {
    let routine_set = |x: &Snapshot| -> BTreeSet<(u64, bool)> {
        x.routines.iter().map(|r| (r.address, r.reached)).collect()
    };
    let block_set = |x: &Snapshot| -> BTreeSet<(u64, u64, bool)> {
        x.blocks
            .iter()
            .map(|b| (b.function, b.start, b.reached))
            .collect()
    };
    // Counted as in the headline: regions inside a routine are review items.
    let hidden_set = |x: &Snapshot| -> BTreeSet<(u64, u64, u32)> {
        x.hidden
            .iter()
            .filter(|h| h.inside.is_none())
            .map(|h| (h.lowest, h.highest, h.pcs))
            .collect()
    };
    // Each item whose status changed appears once in each side's difference.
    let count_keyed = |a: BTreeSet<(u64, u64, bool)>, b: BTreeSet<(u64, u64, bool)>| {
        let keys: BTreeSet<(u64, u64)> = a
            .symmetric_difference(&b)
            .map(|(x, y, _)| (*x, *y))
            .collect();
        keys.len() as u64
    };
    let (ra, rb) = (routine_set(s), routine_set(prev));
    let routines: BTreeSet<u64> = ra.symmetric_difference(&rb).map(|(a, _)| *a).collect();
    let (ha, hb) = (hidden_set(s), hidden_set(prev));
    Changed {
        routines: routines.len() as u64,
        blocks: count_keyed(block_set(s), block_set(prev)),
        hidden: ha.symmetric_difference(&hb).count() as u64,
        claims: changed_claims(s, prev).len() as u64,
    }
}

/// `changed: routines N, blocks N, hidden N` (or the first-build note).
pub fn diff_line(s: &Snapshot, prev: Option<&Snapshot>) -> String {
    match prev {
        None => "changed: first build".into(),
        Some(p) => {
            let c = changed(s, p);
            format!(
                "changed: routines {}, blocks {}, hidden {}, claims {}",
                c.routines, c.blocks, c.hidden, c.claims
            )
        }
    }
}

fn change_since(s: &Snapshot, prev: Option<&Snapshot>) -> Option<Value> {
    let p = prev?;
    let (a, b) = (counts(s, None), counts(p, None));
    let unclassified = |x: &Snapshot| x.bytes.counts.get("unclassified").copied().unwrap_or(0);
    let mut v = json!({
        "routines_reached": a.reached as i128 - b.reached as i128,
        "blocks_reached": a.blocks_reached as i128 - b.blocks_reached as i128,
        "hidden": a.hidden as i128 - b.hidden as i128,
    });
    match (s.bytes.size, p.bytes.size) {
        (Some(sa), Some(sb)) => {
            v["unclassified_percent"] = json!(signed_tenths(
                tenths(unclassified(s), sa) - tenths(unclassified(p), sb)
            ));
        }
        _ => {
            v["unclassified_bytes"] = json!(unclassified(s) as i128 - unclassified(p) as i128);
        }
    }
    Some(v)
}

fn change_text(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return "change since last build: none (first build)".into();
    };
    let n = |k: &str| v[k].as_i64().unwrap_or(0) as i128;
    let unclassified = match v.get("unclassified_percent") {
        Some(p) => format!("{}%", p.as_str().unwrap_or("+0.0")),
        None => format!("{} bytes", signed(n("unclassified_bytes"))),
    };
    format!(
        "change since last build: routines reached {}, blocks reached {}, hidden {}, unclassified {unclassified}",
        signed(n("routines_reached")),
        signed(n("blocks_reached")),
        signed(n("hidden")),
    )
}

fn evidence_totals(s: &Snapshot) -> (u64, Vec<String>) {
    let total = s
        .runs
        .iter()
        .filter(|r| r.resolved())
        .map(|r| r.bytes)
        .sum();
    let large = s
        .runs
        .iter()
        .filter(|r| r.resolved() && r.bytes > LARGE_RUN)
        .map(|r| r.id.clone())
        .collect();
    (total, large)
}

/// `claims N: verified a, inferred b, contradicted c, open d`
fn claims_text(c: &Counts) -> String {
    format!(
        "claims {}: verified {}, inferred {}, contradicted {}, open {}",
        c.claims, c.verified, c.inferred, c.contradicted, c.open
    )
}

/// One evidence record: `contradicted by run r1, frames 1200-1300
/// (coverage.jsonl 3f2a9c41d0e7): detail`.
pub fn evidence_line(e: &EvidenceRecord) -> String {
    let verb = match (e.effect, e.perturbed) {
        (Effect::Contradicts, false) => "contradicted by",
        (Effect::Supports, false) => "supported by",
        (Effect::Contradicts, true) => "perturbed, would contradict:",
        (Effect::Supports, true) => "perturbed, would support:",
    };
    format!(
        "{verb} run {}, frames {}-{} ({} {}): {}",
        e.run,
        e.first,
        e.last,
        e.file,
        &e.sha256[..e.sha256.len().min(12)],
        e.detail
    )
}

/// The status marker in text: verified is unmarked; others `(status)`, plus
/// `(perturbed: N runs)` when perturbed observations were set aside.
pub fn status_marker(status: impl Into<ShownStatus>, perturbed_runs: usize) -> String {
    let mut m = match status.into() {
        ShownStatus::Verified => String::new(),
        other => format!(" ({other})"),
    };
    if perturbed_runs > 0 {
        m.push_str(&format!(
            " (perturbed: {perturbed_runs} run{})",
            if perturbed_runs == 1 { "" } else { "s" }
        ));
    }
    m
}

/// `survey.x [weapons] (contradicted)  text`
fn claim_line(c: &ClaimEntry) -> String {
    let topic = c
        .topic
        .as_deref()
        .map(|t| format!(" [{t}]"))
        .unwrap_or_default();
    let mut line = format!(
        "{}{topic}{}  {}",
        c.id,
        status_marker(c.status, c.perturbed_runs.len()),
        c.text
    );
    if let Some(src) = &c.source {
        line.push_str(&format!(" (source: {src})"));
    }
    if c.status == Status::Verified {
        line.push_str(&format!(
            "; {} supporting run{}{}",
            c.supporting_runs,
            if c.supporting_runs == 1 { "" } else { "s" },
            if c.supporting_states.is_empty() {
                String::new()
            } else {
                format!(", states {}", c.supporting_states.join(", "))
            }
        ));
    }
    line
}

/// External claims, open first, then by id.
fn external_claims<'a>(s: &'a Snapshot, topic: Option<&'a str>) -> Vec<&'a ClaimEntry> {
    let mut v: Vec<&ClaimEntry> = claims_in(s, topic)
        .filter(|c| c.origin == "external")
        .collect();
    v.sort_by(|a, b| (a.status != Status::Open, &a.id).cmp(&(b.status != Status::Open, &b.id)));
    v
}

/// Review kinds in report order, with their labels.
const REVIEW_KINDS: [(&str, &str); 11] = [
    (
        "confirmed-no-observation",
        "confirmed without a resolving observation",
    ),
    ("table-count-below", "table counts below the claim"),
    (
        "table-count-last-index",
        "table counts reached only at the last index",
    ),
    (
        "table-count-above",
        "table counts above the claim (reader edges only)",
    ),
    ("ambiguous-index", "ambiguous table indices"),
    ("not-evaluable", "checks not evaluable in any run"),
    ("no-observation", "checks with no observation"),
    ("perturbed-only", "perturbed-only claims"),
    ("unanchored", "unanchored claims"),
    ("reason-for-running-code", "reasons for running code"),
    ("reason-target-unknown", "reasons for unknown code"),
];

/// The text report.
pub fn report_text(s: &Snapshot, prev: Option<&Snapshot>, topic: Option<&str>) -> String {
    let c = counts(s, topic);
    let mut out = String::new();
    let topic_note = topic.map(|t| format!(" (topic {t})")).unwrap_or_default();
    out.push_str(&format!(
        "{} knowledge base, build {}{topic_note}\n",
        s.corpus_id,
        s.build_id()
    ));
    let blocks = if s.blocks_in_bundle {
        format!(
            "blocks {} ({} reached, {} static-only)",
            c.blocks, c.blocks_reached, c.blocks_static_only
        )
    } else {
        format!(
            "blocks: not in bundle ({} routine-sized blocks: {} reached, {} static-only)",
            c.blocks, c.blocks_reached, c.blocks_static_only
        )
    };
    out.push_str(&format!(
        "routines {} known ({} reached, {} static-only, {} unreached; {} without C); {blocks}; hidden {}; {}\n",
        c.routines,
        c.reached,
        c.static_only,
        c.unreached,
        c.without_c,
        c.hidden,
        claims_text(&c)
    ));
    out.push_str(&bytes_line(&s.bytes));
    out.push('\n');
    out.push_str(&format!(
        "runs {} ({} resolved, {} unresolved, {} truncated, {} poked)\n",
        c.runs, c.resolved, c.unresolved, c.truncated, c.poked
    ));
    out.push_str(&format!(
        "LLM artifacts {} (all inferred)\n\n",
        s.llm_artifacts
    ));

    // Topic table.
    let shown = shown_topics(s, topic);
    if shown.is_empty() {
        out.push_str("topics: none\n\n");
    } else {
        out.push_str(&format!(
            "{:<14}{:>9}{:>9}{:>13}{:>8}{:>9}{:>13}{:>10}{:>10}{:>14}{:>6}  player-facing\n",
            "topic",
            "routines",
            "reached",
            "static-only",
            "blocks",
            "reached",
            "static-only",
            "verified",
            "inferred",
            "contradicted",
            "open"
        ));
        for t in &shown {
            let tc = counts(s, Some(t));
            let pf = if s.player_facing_topics.contains(t) {
                "yes"
            } else {
                "no"
            };
            out.push_str(&format!(
                "{:<14}{:>9}{:>9}{:>13}{:>8}{:>9}{:>13}{:>10}{:>10}{:>14}{:>6}  {pf}\n",
                t,
                tc.routines,
                tc.reached,
                tc.static_only,
                tc.blocks,
                tc.blocks_reached,
                tc.blocks_static_only,
                tc.verified,
                tc.inferred,
                tc.contradicted,
                tc.open
            ));
        }
        out.push('\n');
    }
    if !s.player_facing_exempt.is_empty() {
        out.push_str(&format!(
            "exempted from player-facing: {}\n\n",
            s.player_facing_exempt.join(", ")
        ));
    }

    // 1. Contradicted claims, each with its contradicting observations.
    let contradicted: Vec<&ClaimEntry> = claims_in(s, topic)
        .filter(|x| x.status == Status::Contradicted)
        .collect();
    out.push_str(&format!("contradicted claims: {}\n", contradicted.len()));
    for cl in contradicted.iter().take(SECTION_LINES) {
        out.push_str(&format!("  {}\n", claim_line(cl)));
        for e in cl
            .evidence
            .iter()
            .filter(|e| !e.perturbed && e.effect == Effect::Contradicts)
        {
            out.push_str(&format!("    {}\n", evidence_line(e)));
        }
    }
    if contradicted.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show claims.contradicted)\n",
            contradicted.len() - SECTION_LINES
        ));
    }
    out.push('\n');

    // 2. External mechanics, open first.
    let external = external_claims(s, topic);
    let open = external.iter().filter(|x| x.status == Status::Open).count();
    out.push_str(&format!(
        "external mechanics: {} ({open} open)\n",
        external.len()
    ));
    for cl in external.iter().take(SECTION_LINES) {
        out.push_str(&format!("  {}\n", claim_line(cl)));
    }
    if external.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show claims.external)\n",
            external.len() - SECTION_LINES
        ));
    }
    out.push('\n');

    // 3. Player-facing static-only blocks: needs a reason / reason given.
    let pf = player_facing_split(s, topic);
    let needs: Vec<&PfRoutine> = pf.iter().filter(|p| !p.needs.is_empty()).collect();
    let given: Vec<&PfRoutine> = pf.iter().filter(|p| !p.given.is_empty()).collect();
    let n_needs: usize = needs.iter().map(|p| p.needs.len()).sum();
    let n_given: usize = given.iter().map(|p| p.given.len()).sum();
    out.push_str(&format!(
        "player-facing static-only blocks: {} in {} routines (needs a reason {n_needs}, reason given {n_given})\n",
        n_needs + n_given,
        pf.len()
    ));
    out.push_str(&format!(
        "needs a reason: {n_needs} blocks in {} routines\n",
        needs.len()
    ));
    for p in needs.iter().take(SECTION_LINES) {
        out.push_str(&format!(
            "  {} {} [{}] (player-facing by {}): {}{}\n",
            fmt_addr(p.routine.address),
            p.routine.name,
            topic_tags(p.routine),
            basis_text(p.routine),
            ranges_text(&p.needs),
            truncated_text(&truncated_of(&p.needs))
        ));
    }
    if needs.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show blocks.needs-reason)\n",
            needs.len() - SECTION_LINES
        ));
    }
    out.push_str(&format!(
        "reason given: {n_given} blocks in {} routines\n",
        given.len()
    ));
    for p in given.iter().take(SECTION_LINES) {
        let groups: Vec<String> = given_groups(&p.given)
            .into_iter()
            .map(|(r, bs)| format!("{} {}", ranges_text(&bs), reason_text(r)))
            .collect();
        out.push_str(&format!(
            "  {} {} [{}] (player-facing by {}): {}\n",
            fmt_addr(p.routine.address),
            p.routine.name,
            topic_tags(p.routine),
            basis_text(p.routine),
            groups.join(", ")
        ));
    }
    if given.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show blocks.static-only --player-facing)\n",
            given.len() - SECTION_LINES
        ));
    }
    out.push('\n');

    // 4. Review items: claims and reasons, then job 1's items.
    let review = review_in(s, topic);
    let by_kind = |k: &str| review.iter().filter(|r| r.kind == k).count();
    let kinds: Vec<String> = REVIEW_KINDS
        .iter()
        .map(|(k, label)| format!("{label} {}", by_kind(k)))
        .collect();
    out.push_str(&format!(
        "review items: {} ({}; executed inside data {}, overlaps {}, entered mid-block {}, hidden inside routines {})\n",
        review.len() as u64 + c.review_total(),
        kinds.join(", "),
        c.review_in_data,
        c.review_overlaps,
        c.review_mid_block,
        c.review_hidden_inside
    ));
    for r in review.iter().take(SECTION_LINES) {
        out.push_str(&format!("  {} {}: {}\n", r.kind, r.subject, r.detail));
    }
    if review.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show review)\n",
            review.len() - SECTION_LINES
        ));
    }
    out.push('\n');

    // 5. Job 1's hidden code and other items.
    let outside_routines: Vec<&HiddenRegion> =
        s.hidden.iter().filter(|h| h.inside.is_none()).collect();
    out.push_str(&format!(
        "hidden code: {} regions\n",
        outside_routines.len()
    ));
    for h in outside_routines.iter().take(SECTION_LINES) {
        out.push_str(&format!("  {}\n", hidden_line(h)));
    }
    if outside_routines.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show hidden)\n",
            outside_routines.len() - SECTION_LINES
        ));
    }
    if !s.outside_image.is_empty() {
        out.push_str(&format!(
            "executed outside the program image: {} pcs (kb show outside-image)\n",
            s.outside_image.len()
        ));
    }
    out.push_str(&format!(
        "conflicts and review items: {}  (executed inside data {}, overlaps {}, entered mid-block {}, hidden inside routines {})\n",
        c.review_total(),
        c.review_in_data,
        c.review_overlaps,
        c.review_mid_block,
        c.review_hidden_inside
    ));
    let unresolved: Vec<&RunSummary> = s.runs.iter().filter(|r| !r.resolved()).collect();
    if unresolved.is_empty() {
        out.push_str("unresolved runs: none\n");
    } else {
        for r in unresolved {
            out.push_str(&format!(
                "unresolved runs: {}: {}\n",
                r.id,
                r.unresolved.as_deref().unwrap_or("")
            ));
        }
    }
    for w in s.warnings.iter().take(SECTION_LINES) {
        out.push_str(&format!("warning: {w}\n"));
    }
    out.push_str(&change_text(change_since(s, prev).as_ref()));
    out.push('\n');
    let (total, large) = evidence_totals(s);
    out.push_str(&format!(
        "evidence {} of 5 GB per cartridge; runs over 100 MB: {}\n",
        human_bytes(total),
        if large.is_empty() {
            "none".to_string()
        } else {
            large.join(", ")
        }
    ));
    out
}

fn expandable(count: u64, key: &str) -> Value {
    json!({"count": count, "expand": key})
}

fn first_json(f: &FirstSeen) -> Value {
    json!({"run": f.run, "frame": f.frame})
}

/// The JSON report: the same content as the text, with expansion keys.
pub fn report_json(s: &Snapshot, prev: Option<&Snapshot>, topic: Option<&str>) -> Value {
    let c = counts(s, topic);
    let mut classes = serde_json::Map::new();
    for class in BYTE_CLASSES {
        let n = s.bytes.counts.get(class).copied();
        if class == "unclassified" && s.bytes.size.is_none() {
            classes.insert(
                class.into(),
                json!({"bytes": null, "percent": null, "expand": "bytes.unclassified"}),
            );
            continue;
        }
        let n = n.unwrap_or(0);
        let status = match class {
            "code" => "reached or static-only",
            "unreached" | "unclassified" => "",
            _ => "inferred",
        };
        classes.insert(
            class.into(),
            json!({
                "bytes": n,
                "percent": s.bytes.size.map(|size| percent(n, size)),
                "status": status,
                "expand": format!("bytes.{class}"),
            }),
        );
    }
    let topic_rows: Vec<Value> = shown_topics(s, topic)
        .iter()
        .map(|t| {
            let tc = counts(s, Some(t));
            json!({
                "topic": t,
                "routines": tc.routines,
                "reached": tc.reached,
                "static_only": tc.static_only,
                "unreached": tc.unreached,
                "blocks": tc.blocks,
                "blocks_reached": tc.blocks_reached,
                "blocks_static_only": tc.blocks_static_only,
                "verified": tc.verified,
                "inferred": tc.inferred,
                "contradicted": tc.contradicted,
                "open": tc.open,
                "player_facing": s.player_facing_topics.contains(t),
            })
        })
        .collect();
    let pf = player_facing_static(s, topic);
    let ranges_json = |bs: &[&Block]| -> Vec<Value> {
        merged_ranges(bs)
            .into_iter()
            .map(|(a, b)| json!([fmt_addr(a), fmt_addr(b)]))
            .collect()
    };
    let pf_items: Vec<Value> = pf
        .iter()
        .map(|(r, bs)| {
            json!({
                "address": fmt_addr(r.address),
                "name": r.name,
                "entity_id": r.entity_id,
                "topics": r.topics,
                "ranges": ranges_json(bs),
                "truncated_runs": truncated_of(bs),
            })
        })
        .collect();
    let split = player_facing_split(s, topic);
    let needs_items: Vec<Value> = split
        .iter()
        .filter(|p| !p.needs.is_empty())
        .map(|p| {
            json!({
                "address": fmt_addr(p.routine.address),
                "name": p.routine.name,
                "entity_id": p.routine.entity_id,
                "topics": p.routine.topics,
                "ranges": ranges_json(&p.needs),
                "truncated_runs": truncated_of(&p.needs),
            })
        })
        .collect();
    let given_items: Vec<Value> = split
        .iter()
        .flat_map(|p| {
            given_groups(&p.given).into_iter().map(move |(r, bs)| {
                json!({
                    "address": fmt_addr(p.routine.address),
                    "name": p.routine.name,
                    "entity_id": p.routine.entity_id,
                    "ranges": ranges_json(&bs),
                    "basis": r.basis,
                    "reason": r,
                })
            })
        })
        .collect();
    let n_needs: usize = split.iter().map(|p| p.needs.len()).sum();
    let n_given: usize = split.iter().map(|p| p.given.len()).sum();
    let contradicted: Vec<Value> = claims_in(s, topic)
        .filter(|x| x.status == Status::Contradicted)
        .map(claim_json)
        .collect();
    let external: Vec<Value> = external_claims(s, topic)
        .into_iter()
        .map(claim_json)
        .collect();
    let review = review_in(s, topic);
    let mut review_kinds = serde_json::Map::new();
    for (k, _) in REVIEW_KINDS {
        review_kinds.insert(
            k.into(),
            json!(review.iter().filter(|r| r.kind == k).count()),
        );
    }
    let (total, large) = evidence_totals(s);
    json!({
        "corpus_id": s.corpus_id,
        "build": s.build_id(),
        "input_digest": s.input_digest,
        "topic": topic,
        "routines": {
            "known": c.routines,
            "reached": expandable(c.reached, "routines.reached"),
            "static_only": expandable(c.static_only, "routines.static-only"),
            "unreached": expandable(c.unreached, "routines.unreached"),
            "without_c": expandable(c.without_c, "routines.without-c"),
        },
        "claims": {
            "total": expandable(c.claims, "claims"),
            "verified": expandable(c.verified, "claims.verified"),
            "inferred": expandable(c.inferred, "claims.inferred"),
            "contradicted": expandable(c.contradicted, "claims.contradicted"),
            "open": expandable(c.open, "claims.open"),
            "external": expandable(external.len() as u64, "claims.external"),
            "perturbed": expandable(claims_in(s, topic).filter(|x| !x.perturbed_runs.is_empty()).count() as u64, "claims.perturbed"),
            "changed": prev.map(|p| expandable(changed_claims(s, p).len() as u64, "claims.changed")),
        },
        "llm_artifacts": {"count": s.llm_artifacts, "status": "inferred"},
        "blocks": {
            "in_bundle": s.blocks_in_bundle,
            "total": c.blocks,
            "reached": c.blocks_reached,
            "static_only": expandable(c.blocks_static_only, "blocks.static-only"),
        },
        "hidden": expandable(c.hidden, "hidden"),
        "outside_image": expandable(s.outside_image.len() as u64, "outside-image"),
        "bytes": {"size": s.bytes.size, "classes": classes},
        "runs": {
            "total": expandable(c.runs, "runs"),
            "resolved": c.resolved,
            "unresolved": expandable(c.unresolved, "runs.unresolved"),
            "truncated": c.truncated,
            "poked": expandable(c.poked, "runs.poked"),
        },
        "topics": topic_rows,
        "player_facing_exempt": s.player_facing_exempt,
        "contradicted_claims": contradicted,
        "external_mechanics": external,
        "player_facing_static_only": {
            "blocks": pf.iter().map(|(_, b)| b.len()).sum::<usize>(),
            "routines": pf.len(),
            "expand": "blocks.static-only",
            "player_facing": true,
            "items": pf_items,
            "needs_reason": {
                "blocks": n_needs,
                "routines": needs_items.len(),
                "expand": "blocks.needs-reason",
                "items": needs_items,
            },
            "reason_given": {
                "blocks": n_given,
                "items": given_items,
            },
        },
        "review_items": {
            "total": expandable(review.len() as u64, "review"),
            "kinds": review_kinds,
            "items": review.iter().take(SECTION_LINES).collect::<Vec<_>>(),
        },
        "hidden_regions": s.hidden.iter().filter(|h| h.inside.is_none()).map(hidden_json).collect::<Vec<_>>(),
        "review": {
            "total": c.review_total(),
            "executed_in_data": expandable(c.review_in_data, "executed-in-data"),
            "overlaps": expandable(c.review_overlaps, "overlaps"),
            "mid_block": expandable(c.review_mid_block, "mid-block"),
            "hidden_inside_routines": expandable(c.review_hidden_inside, "hidden"),
        },
        "unresolved_runs": s.runs.iter().filter(|r| !r.resolved()).map(|r| json!({"id": r.id, "reason": r.unresolved})).collect::<Vec<_>>(),
        "warnings": s.warnings,
        "change": change_since(s, prev),
        "evidence": {"bytes": total, "budget_bytes": EVIDENCE_BUDGET, "runs_over_100mb": large},
    })
}

/// A claim by id, or by address: a fact whose `data.address`, or a claim
/// whose anchors or `about`, name the address (lowest id first).
pub fn find_claim<'a>(s: &'a Snapshot, id_or_address: &str) -> Option<&'a ClaimEntry> {
    if let Some(c) = s.claim(id_or_address) {
        return Some(c);
    }
    let a = crate::corrections::address::parse_address(id_or_address)
        .filter(|_| id_or_address.starts_with("0x") || id_or_address.starts_with("0X"))?;
    let a = crate::corrections::address::apply_mask(a, s.address_mask);
    s.claims
        .iter()
        .find(|c| c.origin == "fact" && c.addresses.contains(&a))
        .or_else(|| s.claims.iter().find(|c| c.addresses.contains(&a)))
}

/// A claim as JSON, with its status and evidence.
pub fn claim_json(c: &ClaimEntry) -> Value {
    serde_json::to_value(c).unwrap_or(Value::Null)
}

/// A claim as JSON as served to a caller: when its status is stale, `status`
/// says so, `build_status` keeps the recorded one and `stale` says why.
pub fn claim_json_shown(
    c: &ClaimEntry,
    s: &Snapshot,
    shown: super::fresh::ShownStatus,
    stale: Option<&str>,
) -> Value {
    let mut v = claim_json(c);
    v["build"] = json!(s.build_id());
    if let Some(reason) = stale {
        v["build_status"] = json!(c.status);
        v["status"] = json!(shown);
        v["stale"] = json!(super::fresh::stale_line(&c.id, reason));
    }
    v
}

/// A routine's status line as JSON.
fn routine_status_json(r: &Routine) -> Value {
    json!({
        "address": fmt_addr(r.address),
        "name": r.name,
        "entity_id": r.entity_id,
        "status": r.status,
        "role": r.role,
        "llm_purpose": r.llm_purpose,
        "reached": r.reached,
        "unreached": r.unreached,
        "reasons": r.reasons,
        "topics": r.topics,
    })
}

fn hidden_json(h: &HiddenRegion) -> Value {
    json!({
        "lowest": fmt_addr(h.lowest),
        "highest": fmt_addr(h.highest),
        "pcs": h.pcs,
        "runs": h.runs,
        "first": first_json(&h.first),
        "entered_from": h.entered_from.iter().map(|e| json!({"from": fmt_addr(e.from), "to": fmt_addr(e.to), "run": e.run, "frame": e.frame})).collect::<Vec<_>>(),
        "where": where_text(h),
        "inside": h.inside.as_ref().map(|r| json!({"address": fmt_addr(r.address), "name": r.name})),
        "entry": fmt_addr(h.entry),
    })
}

fn routine_json(s: &Snapshot, r: &Routine) -> Value {
    let reached = r.blocks.iter().filter(|&&b| s.blocks[b].reached).count();
    json!({
        "address": fmt_addr(r.address),
        "name": r.name,
        "entity_id": r.entity_id,
        "has_c": r.has_c,
        "reached": r.reached,
        "topics": r.topics,
        "player_facing": r.player_facing,
        "player_facing_basis": r.player_facing_basis,
        "blocks": r.blocks.len(),
        "blocks_reached": reached,
        "first": r.first.as_ref().map(first_json),
        "status": r.status,
        "role": r.role,
        "unreached": r.unreached,
        "reasons": r.reasons,
    })
}

fn run_json(r: &RunSummary) -> Value {
    json!({
        "id": r.id,
        "path": r.path,
        "status": if r.resolved() { "resolved" } else { "unresolved" },
        "reason": r.unresolved,
        "truncated": r.truncated,
        "poked": r.poked,
        "bytes": r.bytes,
        "frames": r.frames,
        "unevaluable": r.unevaluable,
    })
}

/// One expansion as JSON: `{key, total, shown, items}`.
pub fn expand(s: &Snapshot, key: &str, opts: &ExpandOptions) -> Result<Value, String> {
    expand_with(s, None, key, opts)
}

/// [`expand`] with the previous snapshot (`claims.changed` compares with it;
/// without one it lists nothing).
pub fn expand_with(
    s: &Snapshot,
    prev: Option<&Snapshot>,
    key: &str,
    opts: &ExpandOptions,
) -> Result<Value, String> {
    let topic = opts.topic.as_deref();
    let mut extra: Option<(&str, Value)> = None;
    let in_scope = |r: &Routine| {
        topic.is_none_or(|t| r.has_topic(t)) && (!opts.player_facing || r.player_facing)
    };
    let items: Vec<Value> = match key {
        "routines.reached"
        | "routines.static-only"
        | "routines.unreached"
        | "routines.without-c" => s
            .routines
            .iter()
            .filter(|r| in_scope(r))
            .filter(|r| match key {
                "routines.reached" => r.reached,
                "routines.static-only" => !r.reached && !r.unreached,
                "routines.unreached" => r.unreached,
                _ => !r.has_c,
            })
            .map(|r| routine_json(s, r))
            .collect(),
        "blocks.needs-reason" => player_facing_split(s, topic)
            .into_iter()
            .filter(|p| {
                opts.basis.is_empty()
                    || p.routine
                        .player_facing_basis
                        .iter()
                        .any(|b| opts.basis.contains(&b.kind))
            })
            .flat_map(|p| {
                p.needs.into_iter().map(move |b| {
                    json!({
                        "function": fmt_addr(p.routine.address),
                        "name": p.routine.name,
                        "start": fmt_addr(b.start),
                        "end": fmt_addr(b.end),
                        "topics": p.routine.topics,
                        "player_facing": true,
                        "player_facing_basis": p.routine.player_facing_basis,
                        "truncated_runs": b.truncated_runs,
                        "reason": b.reason,
                    })
                })
            })
            .collect(),
        "claims"
        | "claims.verified"
        | "claims.inferred"
        | "claims.contradicted"
        | "claims.open"
        | "claims.external"
        | "claims.perturbed"
        | "claims.changed" => {
            let changed: BTreeSet<String> = match (key, prev) {
                ("claims.changed", Some(p)) => changed_claims(s, p).into_iter().collect(),
                _ => BTreeSet::new(),
            };
            if key == "claims" {
                extra = Some((
                    "routines",
                    json!(
                        s.routines
                            .iter()
                            .filter(|r| in_scope(r))
                            .map(routine_status_json)
                            .collect::<Vec<_>>()
                    ),
                ));
            }
            let status = key.strip_prefix("claims.").and_then(Status::parse);
            let selected = claims_in(s, topic).filter(|c| match key {
                "claims" => true,
                "claims.external" => c.origin == "external",
                "claims.perturbed" => !c.perturbed_runs.is_empty(),
                "claims.changed" => changed.contains(&c.id),
                _ => Some(c.status) == status,
            });
            let mut items: Vec<Value> = contradicted_first(selected)
                .into_iter()
                .map(claim_json)
                .collect();
            if key == "claims.changed"
                && let Some(p) = prev
            {
                // Claims that disappeared since the previous build.
                for id in &changed {
                    if s.claim(id).is_none()
                        && let Some(old) = p.claim(id)
                    {
                        items.push(
                            json!({"id": id, "removed": true, "previous_status": old.status}),
                        );
                    }
                }
            }
            items
        }
        "review" => review_in(s, topic).into_iter().map(|r| json!(r)).collect(),
        "blocks.static-only" => {
            let pf = opts.player_facing;
            s.routines
                .iter()
                .filter(|r| topic.is_none_or(|t| r.has_topic(t)) && (!pf || r.player_facing))
                .flat_map(|r| {
                    r.blocks
                        .iter()
                        .map(|&b| &s.blocks[b])
                        .filter(|b| !b.reached)
                        .map(move |b| {
                            json!({
                                "function": fmt_addr(r.address),
                                "name": r.name,
                                "start": fmt_addr(b.start),
                                "end": fmt_addr(b.end),
                                "topics": r.topics,
                                "player_facing": r.player_facing,
                                "player_facing_basis": r.player_facing_basis,
                                "truncated_runs": b.truncated_runs,
                                "reason": b.reason,
                            })
                        })
                })
                .collect()
        }
        "hidden" => s.hidden.iter().map(hidden_json).collect(),
        "outside-image" => s
            .outside_image
            .iter()
            .map(|o| json!({"pc": fmt_addr(o.pc), "runs": o.runs, "first": first_json(&o.first)}))
            .collect(),
        "mid-block" => s
            .mid_block
            .iter()
            .map(|m| {
                json!({
                    "function": fmt_addr(m.function),
                    "block": range_text((m.block_start, m.block_end)),
                    "pc": fmt_addr(m.pc),
                    "run": m.run,
                    "frame": m.frame,
                })
            })
            .collect(),
        "overlaps" => s
            .bytes
            .overlaps
            .iter()
            .map(|o| {
                json!({
                    "start": fmt_addr(o.start),
                    "end": fmt_addr(o.end),
                    "bytes": o.end - o.start + 1,
                    "first": o.first,
                    "second": o.second,
                })
            })
            .collect(),
        "executed-in-data" => s
            .executed_in_data
            .iter()
            .map(|e| {
                json!({
                    "pc": fmt_addr(e.pc),
                    "class": e.class,
                    "claimant": e.claimant,
                    "run": e.run,
                    "frame": e.frame,
                })
            })
            .collect(),
        "runs" => s.runs.iter().map(run_json).collect(),
        "runs.unresolved" => s
            .runs
            .iter()
            .filter(|r| !r.resolved())
            .map(run_json)
            .collect(),
        "runs.poked" => s
            .runs
            .iter()
            .filter(|r| r.poked && r.resolved())
            .map(run_json)
            .collect(),
        other => {
            let Some(class) = other.strip_prefix("bytes.") else {
                return Err(unknown_key(other));
            };
            if !BYTE_CLASSES.contains(&class) {
                return Err(unknown_key(other));
            }
            let mut ranges: Vec<&ByteRange> = s
                .bytes
                .ranges
                .get(class)
                .map(|v| v.iter().collect())
                .unwrap_or_default();
            ranges.sort_by(|a, b| b.len().cmp(&a.len()).then(a.start.cmp(&b.start)));
            ranges
                .into_iter()
                .map(|r| {
                    json!({
                        "start": fmt_addr(r.start),
                        "end": fmt_addr(r.end),
                        "bytes": r.len(),
                    })
                })
                .collect()
        }
    };
    let total = items.len();
    let items: Vec<Value> = match opts.limit {
        Some(n) => items.into_iter().take(n).collect(),
        None => items,
    };
    let mut out = json!({
        "key": key,
        "topic": topic,
        "player_facing": opts.player_facing,
        "total": total,
        "shown": items.len(),
        "items": items,
    });
    if let Some((k, v)) = extra {
        out[k] = v;
    }
    Ok(out)
}

fn unknown_key(k: &str) -> String {
    format!(
        "unknown expansion key `{k}` (expected one of: {})",
        EXPANSION_KEYS.join(", ")
    )
}

fn s(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(x) => x.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn first_text(v: &Value) -> String {
    if v.is_null() {
        return "never".into();
    }
    format!("run {} frame {}", s(v, "run"), s(v, "frame"))
}

/// One expansion as text, one line per item.
pub fn expand_text(snap: &Snapshot, key: &str, opts: &ExpandOptions) -> Result<String, String> {
    expand_text_with(snap, None, key, opts)
}

/// One claim as text: its line, then its evidence records and the runs that
/// could not evaluate it.
pub fn claim_text(c: &ClaimEntry, indent: &str) -> String {
    let mut out = format!("{indent}{}\n", claim_line(c));
    if let Some(check) = &c.check {
        out.push_str(&format!(
            "{indent}  check{}: {check}\n",
            if c.check_auto { " (automatic)" } else { "" }
        ));
    }
    for e in &c.evidence {
        out.push_str(&format!("{indent}  {}\n", evidence_line(e)));
    }
    if c.check.is_some() && !c.not_evaluable.is_empty() {
        out.push_str(&format!(
            "{indent}  not evaluable: {}\n",
            c.not_evaluable
                .iter()
                .map(|n| format!("{} ({})", n.run, n.reason))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out
}

/// [`expand_text`] with the previous snapshot.
pub fn expand_text_with(
    snap: &Snapshot,
    prev: Option<&Snapshot>,
    key: &str,
    opts: &ExpandOptions,
) -> Result<String, String> {
    let v = expand_with(snap, prev, key, opts)?;
    if key.starts_with("claims") {
        let mut out = format!("{key}: {}", v["total"]);
        if v["shown"] != v["total"] {
            out.push_str(&format!(" (showing {})", v["shown"]));
        }
        out.push('\n');
        for it in v["items"].as_array().into_iter().flatten() {
            match serde_json::from_value::<ClaimEntry>(it.clone()) {
                Ok(c) => out.push_str(&claim_text(&c, "  ")),
                Err(_) => out.push_str(&format!(
                    "  {} removed (was {})\n",
                    s(it, "id"),
                    s(it, "previous_status")
                )),
            }
        }
        if let Some(rs) = v["routines"].as_array().filter(|a| !a.is_empty()) {
            out.push_str(&format!("routines: {}\n", rs.len()));
            for r in rs {
                let status = Status::parse(&s(r, "status")).unwrap_or_default();
                let role = match r["role"].as_str() {
                    Some(role) => format!(" (role {role})"),
                    None if r["llm_purpose"] == json!(true) => " (LLM purpose)".to_string(),
                    None => String::new(),
                };
                out.push_str(&format!(
                    "  {} {}{}{role}; {}\n",
                    s(r, "address"),
                    s(r, "name"),
                    status_marker(status, 0),
                    if r["reached"] == json!(true) {
                        "reached"
                    } else if r["unreached"] == json!(true) {
                        "unreached (with reason)"
                    } else {
                        "static-only"
                    }
                ));
            }
        }
        return Ok(out);
    }
    let items = v["items"].as_array().cloned().unwrap_or_default();
    let mut out = format!("{key}: {}", v["total"]);
    if v["shown"] != v["total"] {
        out.push_str(&format!(" (showing {})", v["shown"]));
    }
    out.push('\n');
    let tags = |t: &Value| -> String {
        t.as_array()
            .map(|a| {
                a.iter()
                    .map(|x| format!("{} by {}", s(x, "topic"), s(x, "basis")))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .map(|v| format!(" [{}]", v.join(", ")))
            .unwrap_or_default()
    };
    for it in &items {
        let line = match key {
            k if k.starts_with("routines.") => {
                let reasons: Vec<String> = it["reasons"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|r| {
                                format!("{} {}: {}", s(r, "kind"), s(r, "basis"), s(r, "reason"))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                format!(
                    "{} {}{} blocks {}/{} reached{}; first {}{}",
                    s(it, "address"),
                    s(it, "name"),
                    tags(&it["topics"]),
                    s(it, "blocks_reached"),
                    s(it, "blocks"),
                    if it["has_c"] == json!(false) {
                        "; without C"
                    } else {
                        ""
                    },
                    first_text(&it["first"]),
                    if reasons.is_empty() {
                        String::new()
                    } else {
                        format!("; reasons: {}", reasons.join("; "))
                    }
                )
            }
            "blocks.static-only" | "blocks.needs-reason" => {
                let reason = if it["reason"].is_null() {
                    String::new()
                } else {
                    format!(
                        " ({}: {})",
                        s(&it["reason"], "basis"),
                        s(&it["reason"], "reason")
                    )
                };
                format!(
                    "{}-{} in {} {}{}",
                    s(it, "start"),
                    s(it, "end"),
                    s(it, "function"),
                    s(it, "name"),
                    tags(&it["topics"])
                ) + &truncated_note(&it["truncated_runs"])
                    + &reason
            }
            "review" => format!(
                "{} {}: {}",
                s(it, "kind"),
                s(it, "subject"),
                s(it, "detail")
            ),
            "hidden" => {
                let from: Vec<String> = it["entered_from"]
                    .as_array()
                    .map(|a| a.iter().map(|e| s(e, "from")).collect())
                    .unwrap_or_default();
                format!(
                    "{}-{} ({} instructions) {}; first {}; entered from {}; seed {}",
                    s(it, "lowest"),
                    s(it, "highest"),
                    s(it, "pcs"),
                    s(it, "where"),
                    first_text(&it["first"]),
                    if from.is_empty() {
                        "nowhere recorded".into()
                    } else {
                        from.join(", ")
                    },
                    s(it, "entry")
                )
            }
            "outside-image" => format!("{} first {}", s(it, "pc"), first_text(&it["first"])),
            "mid-block" => format!(
                "{} entered at {} in {} (run {} frame {})",
                s(it, "block"),
                s(it, "pc"),
                s(it, "function"),
                s(it, "run"),
                s(it, "frame")
            ),
            "overlaps" => format!(
                "{}-{} ({} bytes): {} / {}",
                s(it, "start"),
                s(it, "end"),
                s(it, "bytes"),
                s(it, "first"),
                s(it, "second")
            ),
            "executed-in-data" => format!(
                "{} in {} ({}); run {} frame {}",
                s(it, "pc"),
                s(it, "class"),
                s(it, "claimant"),
                s(it, "run"),
                s(it, "frame")
            ),
            k if k.starts_with("runs") => {
                let mut line = format!("{} {} {}", s(it, "id"), s(it, "status"), s(it, "path"));
                if !it["reason"].is_null() {
                    line.push_str(&format!(": {}", s(it, "reason")));
                }
                if it["poked"] == json!(true) {
                    line.push_str(" (poked)");
                }
                if !it["truncated"].is_null() {
                    line.push_str(" (truncated)");
                }
                line
            }
            _ => format!(
                "{}-{} ({} bytes)",
                s(it, "start"),
                s(it, "end"),
                s(it, "bytes")
            ),
        };
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// The code-seeds file for the hidden regions, or `None` when there are none.
/// Regions inside an existing routine's range are skipped: the decompiler
/// does not force those, so they are review items instead.
pub fn seeds(snap: &Snapshot) -> Option<Value> {
    let seeds: Vec<Value> = snap
        .hidden
        .iter()
        .filter(|h| h.inside.is_none())
        .map(|h| {
            let mut reason = format!("executed in run {} frame {}", h.first.run, h.first.frame);
            if let Some(e) = h.entered_from.first() {
                reason.push_str(&format!(", entered from {}", fmt_addr(e.from)));
            }
            json!({"address": fmt_addr(h.entry), "reason": reason})
        })
        .collect();
    if seeds.is_empty() {
        return None;
    }
    Some(json!({"format": 1, "kind": "code-seeds", "seeds": seeds}))
}

/// The result of merging this build's hidden code into the seeds file of the
/// earlier rounds.
#[derive(Debug, Clone)]
pub struct SeedsMerge {
    /// The file to write: every seed so far plus the new ones, each with the
    /// round it first appeared in, and the failed ones listed apart.
    pub file: Value,
    /// Seeds first proposed by this call.
    pub new: usize,
    /// Seeds to decompile (`seeds` in the file).
    pub active: usize,
    /// Seeds the decompiler could not make a routine (`failed` in the file).
    pub failed: usize,
}

/// Merge the snapshot's hidden regions into the seeds file of the earlier
/// rounds (`prior`, the parsed file), so that decompiling with the result
/// converges: a seed stays in the file after the decompiler has made it a
/// routine and the region is no longer hidden.
///
/// Prior entries marked `"failed": true` (by the decompiler, which could not
/// make a routine there) move to the `failed` list and are never proposed
/// again, including when a region still points at the same address. A seed
/// entry carries `first_round`; the file carries the current `round`. The round
/// advances only when this call adds a seed.
///
/// `newly_failed` holds addresses (as `fmt_addr` keys) the decompiler reported
/// it could not make a routine; any seed there moves to the failed list.
/// When no seed is left active the caller must write nothing (the decompiler
/// refuses an empty seeds file): `SeedsMerge::active` is 0.
///
/// `None` when there is nothing to write: no prior file and no hidden code.
pub fn merge_seeds(
    snap: &Snapshot,
    prior: Option<&Value>,
    newly_failed: &BTreeSet<String>,
) -> Option<SeedsMerge> {
    let entry = |v: &Value| -> Option<(String, Value)> {
        let addr = v.get("address")?.as_str()?;
        let key = fmt_addr(parse_address(addr)?);
        Some((key, v.clone()))
    };
    let list = |key: &str| -> Vec<(String, Value)> {
        prior
            .and_then(|p| p.get(key))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(entry).collect())
            .unwrap_or_default()
    };
    let prior_round = prior
        .and_then(|p| p.get("round"))
        .and_then(Value::as_u64)
        .unwrap_or(if prior.is_some() { 1 } else { 0 });
    let round = prior_round + 1;
    let mut active: BTreeMap<String, Value> = BTreeMap::new();
    let mut failed: BTreeMap<String, Value> = BTreeMap::new();
    let listed = list("seeds")
        .into_iter()
        .map(|e| (false, e))
        .chain(list("failed").into_iter().map(|e| (true, e)));
    for (in_failed, (key, mut v)) in listed {
        if v.get("first_round").is_none() {
            v["first_round"] = json!(prior_round.max(1));
        }
        if in_failed || v.get("failed").and_then(Value::as_bool) == Some(true) {
            failed.insert(key, v);
        } else {
            active.insert(key, v);
        }
    }
    for key in newly_failed {
        if let Some(v) = active.remove(key) {
            failed.insert(key.clone(), v);
        }
    }
    let mut new = 0;
    for h in snap.hidden.iter().filter(|h| h.inside.is_none()) {
        let key = fmt_addr(h.entry);
        if active.contains_key(&key) || failed.contains_key(&key) {
            continue;
        }
        let mut reason = format!("executed in run {} frame {}", h.first.run, h.first.frame);
        if let Some(e) = h.entered_from.first() {
            reason.push_str(&format!(", entered from {}", fmt_addr(e.from)));
        }
        active.insert(
            key.clone(),
            json!({"address": key, "reason": reason, "first_round": round}),
        );
        new += 1;
    }
    if prior.is_none() && active.is_empty() {
        return None;
    }
    let mut file = json!({
        "format": 1,
        "kind": "code-seeds",
        "round": if new > 0 { round } else { prior_round.max(1) },
        "seeds": active.values().collect::<Vec<_>>(),
    });
    if !failed.is_empty() {
        file["failed"] = json!(
            failed
                .values()
                .map(|v| {
                    let mut v = v.clone();
                    v["failed"] = json!(true);
                    v
                })
                .collect::<Vec<_>>()
        );
    }
    Some(SeedsMerge {
        file,
        new,
        active: active.len(),
        failed: failed.len(),
    })
}

/// The coverage section of one routine (for the `entity` tool).
pub fn routine_coverage(snap: &Snapshot, r: &Routine) -> Value {
    json!({
        "status": if r.reached { "reached" } else { "static-only" },
        "has_c": r.has_c,
        "blocks": r.blocks.iter().map(|&b| {
            let b = &snap.blocks[b];
            json!({
                "start": fmt_addr(b.start),
                "end": fmt_addr(b.end),
                "status": if b.reached { "reached" } else { "static-only" },
                "first": b.stats.get(ANY_STATE).map(|s| first_json(&s.first)),
            })
        }).collect::<Vec<_>>(),
        "blocks_in_bundle": snap.blocks_in_bundle,
        "states": r.states,
        "first": r.first.as_ref().map(first_json),
        "entered_from": r.entered_from.iter().map(|e| json!({"from": fmt_addr(e.from), "run": e.run, "frame": e.frame})).collect::<Vec<_>>(),
        "entered_by_interrupt": r.entered_by_interrupt,
        "topics": r.topics,
        "player_facing": r.player_facing,
        "player_facing_basis": r.player_facing_basis,
        "runs": r.runs,
        "poked_runs": r.poked_runs,
        "build": snap.build_id(),
        "role": r.role,
        "role_status": r.status,
        "llm_purpose": r.llm_purpose,
        "unreached": r.unreached,
        "reasons": r.reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_round_half_up() {
        assert_eq!(percent(1, 3), "33.3");
        assert_eq!(percent(2, 3), "66.7");
        assert_eq!(percent(1, 2000), "0.1"); // 0.05 rounds up
        assert_eq!(percent(0, 10), "0.0");
        assert_eq!(percent(10, 10), "100.0");
        assert_eq!(thousands(524288), "524,288");
        assert_eq!(human_bytes(1_250_000_000), "1.3 GB");
        assert_eq!(human_bytes(999), "999 B");
    }
}
