//! The coverage report (text and JSON), expansions, the build diff line and
//! the code-seeds file. Pure functions of snapshots.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::config::ANY_STATE;
use super::snapshot::*;

/// Evidence budget per program image, in bytes (5 GB).
pub const EVIDENCE_BUDGET: u64 = 5_000_000_000;
/// Runs larger than this are named in the report (100 MB).
pub const LARGE_RUN: u64 = 100_000_000;
/// Lines shown per list section in the text report.
const SECTION_LINES: usize = 20;

/// Every expansion key `kb show` and the `coverage` tool accept.
pub const EXPANSION_KEYS: [&str; 18] = [
    "routines.reached",
    "routines.static-only",
    "routines.without-c",
    "blocks.static-only",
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
}

impl Counts {
    /// Items needing review: executed-in-data, overlaps and mid-block entries.
    pub fn review_total(&self) -> u64 {
        self.review_in_data
            + self.review_overlaps
            + self.review_mid_block
            + self.review_hidden_inside
    }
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
        .flat_map(|r| r.topics.iter().map(|t| t.topic.as_str()))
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
    let hidden_set = |x: &Snapshot| -> BTreeSet<(u64, u64, u32)> {
        x.hidden
            .iter()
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
    }
}

/// `changed: routines N, blocks N, hidden N` (or the first-build note).
pub fn diff_line(s: &Snapshot, prev: Option<&Snapshot>) -> String {
    match prev {
        None => "changed: first build".into(),
        Some(p) => {
            let c = changed(s, p);
            format!(
                "changed: routines {}, blocks {}, hidden {}",
                c.routines, c.blocks, c.hidden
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
        "routines {} known ({} reached, {} static-only, {} unreached; {} without C); {blocks}; hidden {}\n",
        c.routines, c.reached, c.static_only, c.unreached, c.without_c, c.hidden
    ));
    out.push_str(&bytes_line(&s.bytes));
    out.push('\n');
    out.push_str(&format!(
        "runs {} ({} resolved, {} unresolved, {} truncated, {} poked)\n\n",
        c.runs, c.resolved, c.unresolved, c.truncated, c.poked
    ));

    // Topic table.
    let shown = shown_topics(s, topic);
    if shown.is_empty() {
        out.push_str("topics: none\n\n");
    } else {
        out.push_str(&format!(
            "{:<14}{:>9}{:>9}{:>13}{:>8}{:>9}{:>13}  player-facing\n",
            "topic", "routines", "reached", "static-only", "blocks", "reached", "static-only"
        ));
        for t in &shown {
            let tc = counts(s, Some(t));
            let pf = if s.player_facing_topics.contains(t) {
                "yes"
            } else {
                "no"
            };
            out.push_str(&format!(
                "{:<14}{:>9}{:>9}{:>13}{:>8}{:>9}{:>13}  {pf}\n",
                t,
                tc.routines,
                tc.reached,
                tc.static_only,
                tc.blocks,
                tc.blocks_reached,
                tc.blocks_static_only
            ));
        }
        out.push('\n');
    }

    // Player-facing static-only blocks.
    let pf = player_facing_static(s, topic);
    let pf_blocks: usize = pf.iter().map(|(_, b)| b.len()).sum();
    out.push_str(&format!(
        "player-facing static-only blocks: {pf_blocks} in {} routines\n",
        pf.len()
    ));
    for (r, bs) in pf.iter().take(SECTION_LINES) {
        out.push_str(&format!(
            "  {} {} [{}]: {}\n",
            fmt_addr(r.address),
            r.name,
            topic_tags(r),
            merged_ranges(bs)
                .into_iter()
                .map(range_text)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if pf.len() > SECTION_LINES {
        out.push_str(&format!(
            "  … {} more (kb show blocks.static-only --player-facing)\n",
            pf.len() - SECTION_LINES
        ));
    }
    out.push('\n');

    // Hidden code.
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
                "blocks": tc.blocks,
                "blocks_reached": tc.blocks_reached,
                "blocks_static_only": tc.blocks_static_only,
                "player_facing": s.player_facing_topics.contains(t),
            })
        })
        .collect();
    let pf = player_facing_static(s, topic);
    let pf_items: Vec<Value> = pf
        .iter()
        .map(|(r, bs)| {
            json!({
                "address": fmt_addr(r.address),
                "name": r.name,
                "entity_id": r.entity_id,
                "topics": r.topics,
                "ranges": merged_ranges(bs).into_iter().map(|(a, b)| json!([fmt_addr(a), fmt_addr(b)])).collect::<Vec<_>>(),
            })
        })
        .collect();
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
            "unreached": c.unreached,
            "without_c": expandable(c.without_c, "routines.without-c"),
        },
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
        "player_facing_static_only": {
            "blocks": pf.iter().map(|(_, b)| b.len()).sum::<usize>(),
            "routines": pf.len(),
            "expand": "blocks.static-only",
            "player_facing": true,
            "items": pf_items,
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
        "change": change_since(s, prev),
        "evidence": {"bytes": total, "budget_bytes": EVIDENCE_BUDGET, "runs_over_100mb": large},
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
        "blocks": r.blocks.len(),
        "blocks_reached": reached,
        "first": r.first.as_ref().map(first_json),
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
    let topic = opts.topic.as_deref();
    let in_scope = |r: &Routine| {
        topic.is_none_or(|t| r.has_topic(t)) && (!opts.player_facing || r.player_facing)
    };
    let items: Vec<Value> = match key {
        "routines.reached" | "routines.static-only" | "routines.without-c" => s
            .routines
            .iter()
            .filter(|r| in_scope(r))
            .filter(|r| match key {
                "routines.reached" => r.reached,
                "routines.static-only" => !r.reached,
                _ => !r.has_c,
            })
            .map(|r| routine_json(s, r))
            .collect(),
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
                                "truncated_runs": b.truncated_runs,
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
    Ok(json!({
        "key": key,
        "topic": topic,
        "player_facing": opts.player_facing,
        "total": total,
        "shown": items.len(),
        "items": items,
    }))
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
    let v = expand(snap, key, opts)?;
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
            k if k.starts_with("routines.") => format!(
                "{} {}{} blocks {}/{} reached{}; first {}",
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
                first_text(&it["first"])
            ),
            "blocks.static-only" => {
                format!(
                    "{}-{} in {} {}{}",
                    s(it, "start"),
                    s(it, "end"),
                    s(it, "function"),
                    s(it, "name"),
                    tags(&it["topics"])
                ) + &truncated_note(&it["truncated_runs"])
            }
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
        "topics": r.topics,
        "player_facing": r.player_facing,
        "runs": r.runs,
        "poked_runs": r.poked_runs,
        "build": snap.build_id(),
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
