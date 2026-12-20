//! The coverage join: static code map x facts x evidence runs -> snapshot,
//! and the report built from it. Hand-built inputs, fictional platform
//! `toy16`, fictional addresses.

#[path = "common/kb_runs.rs"]
mod kb_runs;

use callimachus_core::corrections::FactRecord;
use callimachus_core::kb::build;
use callimachus_core::kb::config::KbConfig;
use callimachus_core::kb::coverage::{FactInput, JoinInput, RunInput, StaticEdge, join};
use callimachus_core::kb::evidence::load_run;
use callimachus_core::kb::report::{self, ExpandOptions};
use callimachus_core::kb::{CodeBlock, CodeFunction, CodeMap, CodeTable, FillRun, Snapshot};
use kb_runs::RunSpec;
use serde_json::{Value, json};

const CART: &str = "aa11bb22cc33";
const CORP: &str = "toy";

// ── Builders ─────────────────────────────────────────────────────────────────

fn func(address: u64, name: &str, ranges: &[(u64, u64)], has_c: bool) -> CodeFunction {
    CodeFunction {
        entity_key: format!("0x{address:x}"),
        name: name.into(),
        address,
        ranges: ranges.to_vec(),
        has_c,
        vector: false,
    }
}

fn blk(function: u64, start: u64, end: u64) -> CodeBlock {
    CodeBlock {
        function,
        start,
        last: end.saturating_sub(1).max(start),
        end,
        instructions: 2,
        succ: vec![],
        indirect: false,
    }
}

/// alpha 0x1000 (three blocks), beta 0x2000 (two blocks, no C), gamma 0x3000
/// (one block; its range is larger than its blocks).
fn base_map() -> CodeMap {
    CodeMap {
        functions: vec![
            func(0x1000, "alpha", &[(0x1000, 0x101f)], true),
            func(0x2000, "beta", &[(0x2000, 0x203f)], false),
            func(0x3000, "gamma", &[(0x3000, 0x30ff)], true),
        ],
        blocks: Some(vec![
            blk(0x1000, 0x1000, 0x1009),
            blk(0x1000, 0x100a, 0x1013),
            blk(0x1000, 0x1014, 0x101f),
            blk(0x2000, 0x2000, 0x201f),
            blk(0x2000, 0x2020, 0x203f),
            blk(0x3000, 0x3000, 0x300f),
        ]),
        tables: vec![],
        fill: vec![],
        program_size: None,
        source_digest: "src".into(),
    }
}

fn fact(id: &str, kind: &str, topic: Option<&str>, data: Value, anchors: &[&str]) -> FactInput {
    FactInput {
        fact: FactRecord {
            id: id.into(),
            kind: kind.into(),
            topic: topic.map(str::to_string),
            summary: "s".into(),
            data,
            confidence: "confirmed".into(),
            evidence: vec!["test".into()],
            notes: None,
        },
        anchors: anchors.iter().map(|a| a.to_string()).collect(),
    }
}

fn edge(from: &str, kind: &str, to: &str) -> StaticEdge {
    StaticEdge {
        from: from.into(),
        kind: kind.into(),
        to: to.into(),
    }
}

fn config(v: Value) -> KbConfig {
    KbConfig::parse(v.to_string().as_bytes(), "kb.json", &|id| {
        id.starts_with("var.")
    })
    .unwrap_or_else(|e| panic!("{e}"))
}

fn no_config() -> KbConfig {
    config(json!({"format": 1}))
}

fn resolved(spec: &RunSpec, dir: &std::path::Path) -> RunInput {
    let path = spec.write(dir);
    RunInput::Resolved(Box::new(
        load_run(&path, Some(CART)).unwrap_or_else(|e| panic!("{}: {e}", spec.id)),
    ))
}

struct World {
    code: CodeMap,
    facts: Vec<FactInput>,
    edges: Vec<StaticEdge>,
    config: KbConfig,
    mask: Option<u64>,
}

impl World {
    fn new() -> Self {
        World {
            code: base_map(),
            facts: vec![],
            edges: vec![],
            config: no_config(),
            mask: None,
        }
    }

    fn join(&self, runs: &[RunInput]) -> Snapshot {
        join(&JoinInput {
            corpus_id: CORP,
            code: &self.code,
            facts: &self.facts,
            edges: &self.edges,
            config: &self.config,
            runs,
            address_mask: self.mask,
            input_digest: "digest0123456789abcdef".into(),
        })
    }

    /// Join over runs written into a fresh temp dir.
    fn join_specs(&self, specs: &[RunSpec]) -> Snapshot {
        let d = tempfile::tempdir().unwrap();
        let runs: Vec<RunInput> = specs.iter().map(|s| resolved(s, d.path())).collect();
        self.join(&runs)
    }
}

fn run(id: &str) -> RunSpec {
    RunSpec::new(id, CART)
}

fn block_at(s: &Snapshot, start: u64) -> &callimachus_core::kb::snapshot::Block {
    s.blocks
        .iter()
        .find(|b| b.start == start)
        .unwrap_or_else(|| panic!("no block at {start:#x}"))
}

fn routine(s: &Snapshot, address: u64) -> &callimachus_core::kb::snapshot::Routine {
    s.routine_at(address)
        .unwrap_or_else(|| panic!("no routine at {address:#x}"))
}

fn expand(s: &Snapshot, key: &str, opts: &ExpandOptions) -> Value {
    report::expand(s, key, opts).unwrap_or_else(|e| panic!("{key}: {e}"))
}

fn plain() -> ExpandOptions {
    ExpandOptions::default()
}

// ── Blocks and routines ──────────────────────────────────────────────────────

#[test]
fn a_block_is_reached_only_when_its_start_executed() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000, 0x100a, 0x2000], 10)]);

    assert!(block_at(&s, 0x1000).reached);
    assert!(block_at(&s, 0x100a).reached);
    assert!(!block_at(&s, 0x1014).reached, "never executed");
    assert!(block_at(&s, 0x2000).reached);
    assert!(!block_at(&s, 0x2020).reached);

    assert!(routine(&s, 0x1000).reached);
    assert!(routine(&s, 0x2000).reached);
    assert!(!routine(&s, 0x3000).reached);
}

#[test]
fn without_any_run_everything_is_static_only() {
    let s = World::new().join(&[]);
    assert!(s.routines.iter().all(|r| !r.reached));
    assert!(s.blocks.iter().all(|b| !b.reached));
    assert_eq!(expand(&s, "routines.reached", &plain())["total"], 0);
    assert_eq!(expand(&s, "routines.static-only", &plain())["total"], 3);
    assert_eq!(expand(&s, "blocks.static-only", &plain())["total"], 6);
}

#[test]
fn a_routine_is_reached_when_any_of_its_blocks_is() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1014], 10)]);
    assert!(routine(&s, 0x1000).reached);
    assert!(!block_at(&s, 0x1000).reached);
}

#[test]
fn a_block_seen_in_two_runs_counts_both_and_keeps_the_earliest_sighting() {
    let s = World::new().join_specs(&[
        run("r1").executes(&[0x1000], 50),
        run("r2").executes(&[0x1000], 20),
    ]);
    let stat = &block_at(&s, 0x1000).stats["any"];
    assert_eq!(stat.runs, 2);
    assert_eq!(stat.first.run, "r2");
    assert_eq!(stat.first.frame, 20);
    assert_eq!(routine(&s, 0x1000).runs, 2);
}

#[test]
fn without_a_block_list_each_routine_is_one_block_and_the_report_says_so() {
    let mut w = World::new();
    w.code.blocks = None;
    w.code.program_size = Some(0x4000);
    let s = w.join_specs(&[run("r1").executes(&[0x1000], 10)]);

    assert!(!s.blocks_in_bundle);
    assert_eq!(s.blocks.len(), 3, "one pseudo-block per routine");
    assert!(routine(&s, 0x1000).reached);
    assert!(!routine(&s, 0x2000).reached);
    assert!(report::report_text(&s, None, None).contains("blocks: not in bundle"));
    assert_eq!(
        report::report_json(&s, None, None)["blocks"]["in_bundle"],
        false
    );
}

#[test]
fn a_pseudo_block_spans_all_of_a_routines_ranges() {
    let mut w = World::new();
    w.code.blocks = None;
    w.code.functions = vec![func(
        0x1000,
        "alpha",
        &[(0x1000, 0x100f), (0x1800, 0x180f)],
        true,
    )];
    w.code.program_size = Some(0x2000);
    let s = w.join_specs(&[run("r1").executes(&[0x1800], 10)]);

    // 0x1800 lies inside the routine but is not its entry; the routine is
    // not reached, and the pc is not hidden code either.
    assert!(!routine(&s, 0x1000).reached);
    assert!(s.hidden.is_empty(), "{:?}", s.hidden);
    // Code bytes come from the routine's ranges when there are no blocks.
    assert_eq!(s.bytes.counts["code"], 0x10 + 0x10);
}

#[test]
fn a_pc_inside_a_block_whose_start_never_ran_is_entered_mid_block() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1004], 33)]);

    assert!(!block_at(&s, 0x1000).reached);
    assert_eq!(s.mid_block.len(), 1);
    let m = &s.mid_block[0];
    assert_eq!(
        (m.function, m.block_start, m.block_end),
        (0x1000, 0x1000, 0x1009)
    );
    assert_eq!(m.pc, 0x1004);
    assert_eq!((m.run.as_str(), m.frame), ("r1", 33));
    assert!(s.hidden.is_empty(), "inside a block is not hidden code");
    assert_eq!(expand(&s, "mid-block", &plain())["total"], 1);
}

#[test]
fn a_pc_inside_a_block_that_also_ran_from_its_start_is_not_a_review_item() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000, 0x1004], 33)]);
    assert!(block_at(&s, 0x1000).reached);
    assert!(s.mid_block.is_empty());
}

// ── Hidden code ──────────────────────────────────────────────────────────────

#[test]
fn hidden_pcs_group_into_regions_split_by_gaps_above_0x20() {
    // 0x5000 and 0x5020 are exactly 0x20 apart (same region); 0x5041 is 0x21
    // after 0x5020 (a new region).
    let s = World::new().join_specs(&[run("r1").executes(&[0x5000, 0x5020, 0x5041], 10)]);

    assert_eq!(s.hidden.len(), 2, "{:?}", s.hidden);
    let (a, b) = (&s.hidden[0], &s.hidden[1]);
    assert_eq!((a.lowest, a.pcs), (0x5000, 2));
    assert_eq!((b.lowest, b.pcs), (0x5041, 1));
    assert_eq!(expand(&s, "hidden", &plain())["total"], 2);
}

#[test]
fn a_hidden_region_records_runs_and_the_earliest_sighting() {
    let s = World::new().join_specs(&[
        run("r1").executes(&[0x5000], 50),
        run("r2").executes(&[0x5004], 20),
    ]);
    assert_eq!(s.hidden.len(), 1);
    let h = &s.hidden[0];
    assert_eq!(h.runs, vec!["r1", "r2"]);
    assert_eq!((h.first.run.as_str(), h.first.frame), ("r2", 20));
    assert_eq!(h.pcs, 2);
}

#[test]
fn hidden_code_inside_a_routines_range_names_that_routine() {
    // gamma's range runs to 0x30ff but its only block ends at 0x300f.
    let s = World::new().join_specs(&[run("r1").executes(&[0x3080], 10)]);
    assert_eq!(s.hidden.len(), 1);
    let inside = s.hidden[0].inside.as_ref().expect("inside a routine");
    assert_eq!((inside.address, inside.name.as_str()), (0x3000, "gamma"));
    // A region inside a routine is a review item: `show hidden` still lists
    // it, saying where it is.
    let text = report::expand_text(&s, "hidden", &plain()).unwrap();
    assert!(
        text.contains("inside routine 0x003000 gamma's range, not in its blocks"),
        "{text}"
    );
}

#[test]
fn hidden_code_in_no_routine_range_is_outside_every_routine() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x6000], 10)]);
    assert_eq!(s.hidden.len(), 1);
    assert!(s.hidden[0].inside.is_none());
    assert!(report::report_text(&s, None, None).contains("outside every routine"));
}

#[test]
fn a_region_records_edges_that_enter_it_from_outside_only() {
    let s = World::new().join_specs(&[run("r1")
        .executes(&[0x5000, 0x5004], 10)
        .edge(0x1004, 0x5000, 12)
        .edge(0x5000, 0x5004, 13)]); // inside the region: not an entry
    let h = &s.hidden[0];
    assert_eq!(h.entered_from.len(), 1, "{:?}", h.entered_from);
    assert_eq!(
        (h.entered_from[0].from, h.entered_from[0].to),
        (0x1004, 0x5000)
    );
    assert_eq!(h.entered_from[0].run, "r1");
    assert_eq!(h.entered_from[0].frame, 12);
}

#[test]
fn a_region_keeps_at_most_eight_entering_edges_earliest_first() {
    let mut spec = run("r1").executes(&[0x5000], 10);
    // Ten distinct callers, discovered in descending address order.
    for i in 0..10u64 {
        spec = spec.edge(0x7000 + (9 - i) * 2, 0x5000, 100 + i);
    }
    let s = World::new().join_specs(&[spec]);
    let from = &s.hidden[0].entered_from;
    assert_eq!(from.len(), 8);
    assert_eq!(from[0].frame, 100);
    assert_eq!(from[0].from, 0x7000 + 9 * 2);
    assert!(from.windows(2).all(|w| w[0].frame <= w[1].frame));
}

#[test]
fn pcs_outside_the_runs_code_range_are_outside_the_image_not_hidden() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x40_0010], 10)]);
    assert!(s.hidden.is_empty(), "{:?}", s.hidden);
    assert_eq!(s.outside_image.len(), 1);
    assert_eq!(s.outside_image[0].pc, 0x40_0010);
    assert_eq!(s.outside_image[0].runs, vec!["r1"]);
    assert_eq!(expand(&s, "outside-image", &plain())["total"], 1);
}

#[test]
fn seeds_point_at_the_earliest_entering_edges_target_else_the_lowest_pc() {
    let s = World::new().join_specs(&[run("r1")
        .executes(&[0x5000, 0x5004, 0x6000], 10)
        .edge(0x2004, 0x5000, 20)
        .edge(0x1004, 0x5004, 10)]);
    // Region 0x5000-0x5004: earliest entering edge (frame 10) targets 0x5004.
    // Region 0x6000: nothing entered it, so its lowest pc.
    let seeds = report::seeds(&s).expect("hidden code yields seeds");
    assert_eq!(seeds["format"], 1);
    assert_eq!(seeds["kind"], "code-seeds");
    let list = seeds["seeds"].as_array().unwrap();
    let addrs: Vec<&str> = list
        .iter()
        .map(|x| x["address"].as_str().unwrap())
        .collect();
    assert_eq!(addrs, vec!["0x005004", "0x006000"]);
    assert!(list.iter().all(|x| x["reason"].is_string()));
}

#[test]
fn no_hidden_code_means_no_seeds() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000], 10)]);
    assert!(report::seeds(&s).is_none());
}

// ── Dispatch ─────────────────────────────────────────────────────────────────

fn dispatch_world() -> World {
    let mut w = World::new();
    w.code.tables = vec![CodeTable {
        entity_key: "tbl_9000".into(),
        name: "TBL_9000".into(),
        address: 0x9000,
        kind: Some("code-pointers".into()),
        code: true,
        width: Some(4),
        count: Some(4),
        targets: Some(vec![Some(0x1000), Some(0x2000), None, Some(0x3000)]),
        readers: vec![0x2000], // beta reads the table
    }];
    w
}

#[test]
fn dispatch_indexes_are_observed_through_edges_from_the_tables_readers() {
    let s = dispatch_world().join_specs(&[run("r1")
        .executes(&[0x2004], 10)
        .edge(0x2004, 0x1000, 11) // beta -> index 0
        .edge(0x2006, 0x3000, 12)]); // beta -> index 3
    assert_eq!(s.dispatch.len(), 1);
    let d = &s.dispatch[0];
    assert_eq!(d.address, 0x9000);
    assert_eq!(d.count, 4);
    assert_eq!(d.observed, vec![0, 3]);
    assert_eq!(d.highest, Some(3));
}

#[test]
fn an_edge_from_a_routine_that_does_not_read_the_table_is_ignored() {
    let s = dispatch_world().join_specs(&[run("r1")
        .edge(0x1004, 0x2000, 11) // alpha is not a reader: index 1 not observed
        .edge(0x2004, 0x1000, 12)]);
    let d = &s.dispatch[0];
    assert_eq!(d.observed, vec![0]);
    assert_eq!(d.highest, Some(0));
}

#[test]
fn a_dispatch_table_nobody_jumped_through_has_nothing_observed() {
    let s = dispatch_world().join_specs(&[run("r1").executes(&[0x1000], 10)]);
    assert!(s.dispatch[0].observed.is_empty());
    assert_eq!(s.dispatch[0].highest, None);
}

#[test]
fn a_target_the_reader_enters_from_two_different_instructions_is_ambiguous() {
    let s = dispatch_world().join_specs(&[run("r1")
        .edge(0x2004, 0x1000, 11)
        .edge(0x2010, 0x1000, 12) // a second instruction of beta into alpha
        .edge(0x2006, 0x3000, 13)]); // index 3: one instruction only
    let d = &s.dispatch[0];
    assert_eq!(d.observed, vec![3]);
    assert_eq!(d.ambiguous, vec![0]);
    assert_eq!(d.highest, Some(3));
}

#[test]
fn a_target_entered_from_instructions_of_two_readers_is_ambiguous() {
    let mut w = dispatch_world();
    w.code.tables[0].readers = vec![0x2000, 0x3000];
    let s = w.join_specs(&[run("r1")
        .edge(0x2004, 0x1000, 11) // beta
        .edge(0x3004, 0x1000, 12)]); // gamma
    let d = &s.dispatch[0];
    assert!(d.observed.is_empty());
    assert_eq!(d.ambiguous, vec![0]);
}

#[test]
fn a_target_the_reader_enters_from_one_instruction_is_observed_not_ambiguous() {
    let s = dispatch_world().join_specs(&[run("r1").edge(0x2004, 0x1000, 11)]);
    let d = &s.dispatch[0];
    assert_eq!(d.observed, vec![0]);
    assert!(d.ambiguous.is_empty());
}

// ── Topics and player-facing ─────────────────────────────────────────────────

fn topic_world() -> World {
    let mut w = World::new();
    w.facts = vec![
        fact(
            "routine.alpha",
            "routine",
            Some("weapons"),
            json!({"space": "rom", "address": "0x1000", "role": "fires"}),
            &["toy:0x1000"],
        ),
        fact(
            "var.ammo",
            "variable",
            Some("weapons"),
            json!({"space": "wram", "address": "0xff0020"}),
            &["toy:ram_ff0020"],
        ),
        fact(
            "table.song",
            "table",
            Some("audio"),
            json!({"space": "rom", "address": "0x8000"}),
            &["toy:tbl_8000"],
        ),
    ];
    w.edges = vec![
        edge("toy:0x2000", "writes", "toy:ram_ff0020"), // beta: weapons by edge
        edge("toy:0x3000", "uses_table", "toy:tbl_8000"), // gamma: audio by edge
        edge("toy:0x3000", "reads", "toy:ram_ff0020"),  // reads confer nothing
    ];
    w.config = config(json!({"format": 1, "player_facing_topics": ["weapons"]}));
    w
}

fn tags(r: &callimachus_core::kb::snapshot::Routine) -> Vec<(String, String)> {
    r.topics
        .iter()
        .map(|t| (t.topic.clone(), t.basis.clone()))
        .collect()
}

#[test]
fn a_routine_has_a_topic_by_fact_or_by_what_it_writes_or_the_tables_it_uses() {
    let s = topic_world().join(&[]);
    assert_eq!(
        tags(routine(&s, 0x1000)),
        vec![("weapons".into(), "fact".into())]
    );
    assert_eq!(
        tags(routine(&s, 0x2000)),
        vec![("weapons".into(), "edge".into())]
    );
    assert_eq!(
        tags(routine(&s, 0x3000)),
        vec![("audio".into(), "edge".into())],
        "a read of a weapons variable gives no topic"
    );
}

#[test]
fn a_topic_by_fact_is_reported_as_by_fact_even_when_an_edge_agrees() {
    let mut w = topic_world();
    w.edges.push(edge("toy:0x1000", "writes", "toy:ram_ff0020"));
    let s = w.join(&[]);
    assert_eq!(
        tags(routine(&s, 0x1000)),
        vec![("weapons".into(), "fact".into())]
    );
}

#[test]
fn player_facing_follows_the_configured_topics() {
    let s = topic_world().join(&[]);
    assert!(routine(&s, 0x1000).player_facing);
    assert!(routine(&s, 0x2000).player_facing);
    // gamma only reads a weapons variable: player-facing by read (K18.4),
    // although a read confers no topic.
    assert!(routine(&s, 0x3000).player_facing);
}

#[test]
fn player_facing_static_only_blocks_are_listed_in_the_report_and_the_expansion() {
    let mut w = topic_world();
    // delta touches no state, so it is not player-facing.
    w.code
        .functions
        .push(func(0x4000, "delta", &[(0x4000, 0x400f)], true));
    w.code
        .blocks
        .as_mut()
        .unwrap()
        .push(blk(0x4000, 0x4000, 0x400f));
    let s = w.join_specs(&[run("r1").executes(&[0x1000, 0x100a], 10)]);
    let text = report::report_text(&s, None, None);
    assert!(text.contains("player-facing static-only blocks"), "{text}");
    assert!(
        text.contains("0x001014-0x00101f"),
        "alpha's last block: {text}"
    );

    let all = expand(&s, "blocks.static-only", &plain());
    let pf = expand(
        &s,
        "blocks.static-only",
        &ExpandOptions {
            player_facing: true,
            ..Default::default()
        },
    );
    // alpha's last block, both of beta, and gamma's block (it reads a weapons
    // variable, which makes it player-facing by read).
    assert_eq!(pf["total"], 4);
    assert!(all["total"].as_u64().unwrap() > pf["total"].as_u64().unwrap());
    let starts: Vec<&str> = pf["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["start"].as_str().unwrap())
        .collect();
    assert!(starts.contains(&"0x001014"), "{starts:?}");
}

#[test]
fn a_topic_filter_restricts_expansions_to_that_topic() {
    let s = topic_world().join(&[]);
    let audio = expand(
        &s,
        "routines.static-only",
        &ExpandOptions {
            topic: Some("audio".into()),
            ..Default::default()
        },
    );
    assert_eq!(audio["total"], 1);
    assert_eq!(audio["items"][0]["name"], "gamma");
}

// ── Named states ─────────────────────────────────────────────────────────────

fn state_world() -> World {
    let mut w = World::new();
    w.facts = vec![fact(
        "var.flow",
        "variable",
        Some("flow"),
        json!({"space": "wram", "address": "0xff0010"}),
        &["toy:ram_ff0010"],
    )];
    w.config = config(json!({"format": 1, "states": [
        {"name": "play", "when": {"var": "var.flow", "eq": 4}}
    ]}));
    w
}

fn watching_flow(id: &str) -> RunSpec {
    run(id)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
}

#[test]
fn blocks_are_attributed_to_the_named_state_the_run_was_in() {
    let s = state_world().join_specs(&[watching_flow("r1")
        .executes_in(0, &[0x1000], 5)
        .executes_in(1, &[0x2000], 40)]);

    assert!(block_at(&s, 0x1000).stats.contains_key("any"));
    assert!(
        !block_at(&s, 0x1000).stats.contains_key("play"),
        "ran in flow 2"
    );
    assert!(block_at(&s, 0x2000).stats.contains_key("any"));
    assert!(block_at(&s, 0x2000).stats.contains_key("play"));
    assert_eq!(routine(&s, 0x2000).states, vec!["play"]);
    assert!(routine(&s, 0x1000).states.is_empty());
    assert!(s.runs[0].unevaluable.is_empty());
}

#[test]
fn a_run_that_does_not_watch_the_variable_cannot_evaluate_the_state() {
    let s = state_world().join_specs(&[
        watching_flow("r1").executes_in(1, &[0x2000], 40),
        run("r2").executes(&[0x3000], 7), // watches nothing
    ]);
    let r1 = s.runs.iter().find(|r| r.id == "r1").unwrap();
    let r2 = s.runs.iter().find(|r| r.id == "r2").unwrap();
    assert!(r1.unevaluable.is_empty());
    let reason = r2.unevaluable.get("play").expect("r2 cannot evaluate play");
    assert!(!reason.is_empty());

    // r2 still counts as evidence of reaching code, but contributes nothing
    // to the named state.
    assert!(routine(&s, 0x3000).reached);
    assert!(!block_at(&s, 0x3000).stats.contains_key("play"));
    assert!(block_at(&s, 0x2000).stats.contains_key("play"));
}

#[test]
fn watching_the_variable_without_it_being_part_of_the_state_is_not_enough() {
    let spec = run("r1")
        .watching("flow", Some(0xff_0010), false)
        .state(0, json!({}))
        .executes(&[0x1000], 5);
    let s = state_world().join_specs(&[spec]);
    assert!(s.runs[0].unevaluable.contains_key("play"));
    assert!(!block_at(&s, 0x1000).stats.contains_key("play"));
}

#[test]
fn variable_addresses_are_compared_after_the_corpus_address_mask() {
    let mut w = state_world();
    // The fact says the high mirror; the run watches the canonical address.
    w.facts[0].fact.data = json!({"space": "wram", "address": "0xffff0010"});
    w.mask = Some(0xff_ffff);
    let s = w.join_specs(&[watching_flow("r1").executes_in(1, &[0x2000], 40)]);
    assert!(
        s.runs[0].unevaluable.is_empty(),
        "{:?}",
        s.runs[0].unevaluable
    );
    assert!(block_at(&s, 0x2000).stats.contains_key("play"));
}

#[test]
fn a_state_over_held_buttons_reads_the_input_watch() {
    let mut w = World::new();
    w.config = config(json!({"format": 1, "states": [
        {"name": "holding-b", "when": {"var": "input", "held": "b"}}
    ]}));
    let spec = run("r1")
        .watching("input", None, true)
        .state(0, json!({"input": 0}))
        .state(1, json!({"input": 0b10_0000}))
        .executes_in(0, &[0x1000], 5)
        .executes_in(1, &[0x2000], 9);
    let s = w.join_specs(&[spec]);
    assert!(!block_at(&s, 0x1000).stats.contains_key("holding-b"));
    assert!(block_at(&s, 0x2000).stats.contains_key("holding-b"));
}

// ── Bytes ────────────────────────────────────────────────────────────────────

/// A 256-byte image with every byte class represented.
fn bytes_world() -> World {
    let mut w = World::new();
    w.code = CodeMap {
        functions: vec![func(0x00, "alpha", &[(0x00, 0x0f)], true)],
        blocks: Some(vec![blk(0x00, 0x00, 0x0f)]),
        tables: vec![CodeTable {
            entity_key: "tbl_20".into(),
            name: "TBL_20".into(),
            address: 0x20,
            kind: Some("code-pointers".into()),
            code: true,
            width: Some(4),
            count: Some(4),
            targets: None,
            readers: vec![],
        }],
        fill: vec![FillRun {
            start: 0x60,
            end: 0x6f,
            byte: 0xff,
        }],
        program_size: Some(256),
        source_digest: "src".into(),
    };
    w.facts = vec![
        // 8 bytes: 4 entries of 2.
        fact(
            "table.dossier",
            "table",
            None,
            json!({"space": "rom", "address": "0x40", "count": 4, "stride": 2}),
            &[],
        ),
        // 20 bytes, the last 4 of the fill below also claim 0x60-0x63.
        fact(
            "asset.art",
            "asset",
            None,
            json!({"space": "rom", "start": "0x50", "end": "0x63"}),
            &[],
        ),
        // Overlaps the routine's block at 0x0c-0x0f.
        fact(
            "table.clash",
            "table",
            None,
            json!({"space": "rom", "address": "0x0c", "count": 2, "stride": 2}),
            &[],
        ),
        // Not in the program image: claims nothing.
        fact(
            "table.ram",
            "table",
            None,
            json!({"space": "wram", "address": "0x70", "count": 8, "stride": 2}),
            &[],
        ),
    ];
    w
}

#[test]
fn every_byte_gets_one_class_by_precedence() {
    let s = bytes_world().join(&[]);
    let c = &s.bytes.counts;
    assert_eq!(s.bytes.size, Some(256));
    assert_eq!(c["code"], 16);
    // bundle table 16 + dossier table 8; the clashing one is all inside code.
    assert_eq!(c["data-table"], 24);
    // asset 0x50-0x63 is 20 bytes and wins the 4 bytes it shares with fill.
    assert_eq!(c["asset"], 20);
    assert_eq!(c["fill"], 12);
    assert_eq!(c["unreached"], 0);
    assert_eq!(c["unclassified"], 256 - 16 - 24 - 20 - 12);
    let total: u64 = c.values().sum();
    assert_eq!(total, 256, "each byte counted once");
}

#[test]
fn bytes_claimed_by_two_classes_are_overlap_items() {
    let s = bytes_world().join(&[]);
    // code/table at 0x0c-0x0f and asset/fill at 0x60-0x63.
    assert_eq!(s.bytes.overlaps.len(), 2, "{:?}", s.bytes.overlaps);
    let spans: Vec<(u64, u64)> = s.bytes.overlaps.iter().map(|o| (o.start, o.end)).collect();
    assert!(spans.contains(&(0x0c, 0x0f)), "{spans:?}");
    assert!(spans.contains(&(0x60, 0x63)), "{spans:?}");
    assert_eq!(expand(&s, "overlaps", &plain())["total"], 2);
}

#[test]
fn percentages_are_one_decimal_rounded_half_up_in_integers() {
    assert_eq!(report::percent(1, 3), "33.3");
    assert_eq!(report::percent(2, 3), "66.7");
    assert_eq!(report::percent(1, 8), "12.5");
    assert_eq!(report::percent(16, 256), "6.3", "6.25 rounds up");
    assert_eq!(report::percent(24, 256), "9.4", "9.375 rounds up");
    assert_eq!(report::percent(1, 2000), "0.1", "0.05 rounds up");
    assert_eq!(report::percent(1, 3000), "0.0");
    assert_eq!(report::percent(1, 1), "100.0");
    assert_eq!(report::percent(0, 7), "0.0");
}

#[test]
fn the_report_gives_class_percentages_of_the_image() {
    let s = bytes_world().join(&[]);
    let text = report::report_text(&s, None, None);
    assert!(text.contains("256"), "{text}");
    assert!(text.contains("code 6.3%"), "{text}");
    assert!(text.contains("unclassified 71.9%"), "{text}");
    assert!(!text.contains("ROM size unknown"), "{text}");
}

#[test]
fn an_unknown_image_size_is_reported_with_byte_counts_not_percentages() {
    let mut w = bytes_world();
    w.code.program_size = None;
    let s = w.join(&[]);
    assert_eq!(s.bytes.size, None);
    let text = report::report_text(&s, None, None);
    assert!(text.contains("ROM size unknown"), "{text}");
    assert!(
        !s.bytes.counts.contains_key("unclassified"),
        "{:?}",
        s.bytes.counts
    );
}

#[test]
fn executing_inside_table_asset_or_fill_bytes_is_flagged() {
    let s = bytes_world().join_specs(&[run("r1").executes(&[0x20, 0x52, 0x66], 17)]);
    let by_pc = |pc: u64| s.executed_in_data.iter().find(|e| e.pc == pc);
    assert_eq!(by_pc(0x20).map(|e| e.class.as_str()), Some("data-table"));
    assert_eq!(by_pc(0x52).map(|e| e.class.as_str()), Some("asset"));
    assert_eq!(by_pc(0x66).map(|e| e.class.as_str()), Some("fill"));
    assert_eq!(by_pc(0x20).unwrap().run, "r1");
    assert_eq!(expand(&s, "executed-in-data", &plain())["total"], 3);
}

#[test]
fn executing_in_code_bytes_is_not_flagged() {
    let s = bytes_world().join_specs(&[run("r1").executes(&[0x00], 17)]);
    assert!(s.executed_in_data.is_empty());
}

#[test]
fn byte_class_expansions_list_ranges() {
    let s = bytes_world().join(&[]);
    let fill = expand(&s, "bytes.fill", &plain());
    assert_eq!(fill["total"], 1);
    assert_eq!(fill["items"][0]["start"], "0x000064");
    assert_eq!(fill["items"][0]["end"], "0x00006f");
}

// ── Runs ─────────────────────────────────────────────────────────────────────

#[test]
fn an_unresolved_run_counts_for_nothing_and_is_listed_with_its_reason() {
    let d = tempfile::tempdir().unwrap();
    let runs = vec![
        resolved(&run("r1").executes(&[0x1000], 10), d.path()),
        RunInput::Unresolved {
            id: "r9".into(),
            path: "/somewhere/r9".into(),
            reason: "hash mismatch: coverage.jsonl".into(),
        },
    ];
    let s = World::new().join(&runs);

    assert_eq!(s.runs.len(), 2);
    assert_eq!(block_at(&s, 0x1000).stats["any"].runs, 1);
    assert_eq!(routine(&s, 0x1000).runs, 1);

    let text = report::report_text(&s, None, None);
    assert!(
        text.contains("unresolved runs: r9: hash mismatch: coverage.jsonl"),
        "{text}"
    );
    let j = report::report_json(&s, None, None);
    assert_eq!(j["runs"]["unresolved"]["count"], 1);
    assert_eq!(j["runs"]["unresolved"]["expand"], "runs.unresolved");
    let un = expand(&s, "runs.unresolved", &plain());
    assert_eq!(un["total"], 1);
    assert_eq!(un["items"][0]["id"], "r9");
}

#[test]
fn an_unresolved_run_executing_nothing_cannot_make_code_reached() {
    let runs = vec![RunInput::Unresolved {
        id: "r9".into(),
        path: "/somewhere/r9".into(),
        reason: "cartridge differs".into(),
    }];
    let s = World::new().join(&runs);
    assert!(s.routines.iter().all(|r| !r.reached));
    assert!(s.hidden.is_empty());
}

#[test]
fn truncated_and_poked_runs_are_counted_and_listed() {
    let s = World::new().join_specs(&[
        run("r1").executes(&[0x1000], 10).truncated_at(300),
        run("r2").executes(&[0x2000], 10).poked(),
        run("r3").executes(&[0x3000], 10),
    ]);
    let j = report::report_json(&s, None, None);
    assert_eq!(j["runs"]["truncated"], 1);
    assert_eq!(j["runs"]["poked"]["count"], 1);
    assert_eq!(j["runs"]["poked"]["expand"], "runs.poked");
    let poked = expand(&s, "runs.poked", &plain());
    assert_eq!(poked["total"], 1);
    assert_eq!(poked["items"][0]["id"], "r2");
    assert_eq!(expand(&s, "runs", &plain())["total"], 3);
    assert_eq!(routine(&s, 0x2000).poked_runs, 1);
    assert_eq!(routine(&s, 0x1000).poked_runs, 0);
}

// ── Report surface ───────────────────────────────────────────────────────────

#[test]
fn the_json_report_gives_every_count_an_expansion_key() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000], 10)]);
    let j = report::report_json(&s, None, None);
    assert_eq!(j["routines"]["reached"]["expand"], "routines.reached");
    assert_eq!(j["routines"]["reached"]["count"], 1);
    assert_eq!(
        j["routines"]["static_only"]["expand"],
        "routines.static-only"
    );
    assert_eq!(j["routines"]["without_c"]["expand"], "routines.without-c");
    assert_eq!(j["routines"]["without_c"]["count"], 1, "beta has no C");
    assert_eq!(j["blocks"]["static_only"]["expand"], "blocks.static-only");
    assert_eq!(j["hidden"]["expand"], "hidden");
    assert_eq!(j["input_digest"], "digest0123456789abcdef");
}

#[test]
fn every_documented_expansion_key_works_and_unknown_keys_are_refused() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000], 10)]);
    for key in [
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
    ] {
        let v = expand(&s, key, &plain());
        assert_eq!(v["key"], key);
        assert!(v["items"].is_array(), "{key}");
    }
    assert!(report::expand(&s, "routines.sideways", &plain()).is_err());
    assert!(report::expand(&s, "bytes.nothing", &plain()).is_err());
}

#[test]
fn reached_and_static_only_routines_partition_the_known_routines() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000, 0x2000], 10)]);
    let reached = expand(&s, "routines.reached", &plain())["total"]
        .as_u64()
        .unwrap();
    let static_only = expand(&s, "routines.static-only", &plain())["total"]
        .as_u64()
        .unwrap();
    assert_eq!((reached, static_only), (2, 1));
    assert_eq!(expand(&s, "routines.without-c", &plain())["total"], 1);
}

#[test]
fn a_limit_caps_the_items_but_not_the_total() {
    let s = World::new().join(&[]);
    let v = expand(
        &s,
        "routines.static-only",
        &ExpandOptions {
            limit: Some(1),
            ..Default::default()
        },
    );
    assert_eq!(v["total"], 3);
    assert_eq!(v["shown"], 1);
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
}

#[test]
fn the_diff_line_counts_items_whose_status_changed() {
    let w = World::new();
    let first = w.join_specs(&[run("r1").executes(&[0x1000, 0x100a], 10)]);
    assert_eq!(report::diff_line(&first, None), "changed: first build");

    // r2 reaches one more block of an already reached routine.
    let second = w.join_specs(&[
        run("r1").executes(&[0x1000, 0x100a], 10),
        run("r2").executes(&[0x1014], 20),
    ]);
    assert_eq!(
        report::diff_line(&second, Some(&first)),
        "changed: routines 0, blocks 1, hidden 0, claims 0"
    );

    // r3 reaches a whole new routine, and some hidden code appears.
    let third = w.join_specs(&[
        run("r1").executes(&[0x1000, 0x100a], 10),
        run("r2").executes(&[0x1014], 20),
        run("r3").executes(&[0x3000, 0x6000], 30),
    ]);
    assert_eq!(
        report::diff_line(&third, Some(&second)),
        "changed: routines 1, blocks 1, hidden 1, claims 0"
    );
}

#[test]
fn an_identical_rebuild_has_no_changes() {
    let w = World::new();
    let a = w.join_specs(&[run("r1").executes(&[0x1000], 10)]);
    let b = w.join_specs(&[run("r1").executes(&[0x1000], 10)]);
    assert_eq!(
        report::diff_line(&b, Some(&a)),
        "changed: routines 0, blocks 0, hidden 0, claims 0"
    );
}

// ── Determinism ──────────────────────────────────────────────────────────────

#[test]
fn the_order_runs_are_supplied_in_changes_nothing() {
    let w = topic_world();
    let specs = [
        run("r1")
            .executes(&[0x1000, 0x5000], 50)
            .edge(0x1004, 0x5000, 51),
        run("r2")
            .executes(&[0x2000, 0x5004], 20)
            .edge(0x2004, 0x5004, 21),
        run("r3").executes(&[0x3000], 70),
    ];
    let d = tempfile::tempdir().unwrap();
    let runs: Vec<RunInput> = specs.iter().map(|s| resolved(s, d.path())).collect();
    let forward = w.join(&runs);
    let reversed: Vec<RunInput> = runs.iter().rev().cloned().collect();
    let backward = w.join(&reversed);

    assert_eq!(
        serde_json::to_string(&forward).unwrap(),
        serde_json::to_string(&backward).unwrap()
    );
    assert_eq!(
        report::report_text(&forward, None, None),
        report::report_text(&backward, None, None)
    );
    assert_eq!(
        report::report_json(&forward, None, None).to_string(),
        report::report_json(&backward, None, None).to_string()
    );
}

// ── Review-fix pins ──────────────────────────────────────────────────────────

// Program image size.

#[test]
fn a_pc_at_or_past_the_program_size_is_outside_the_image_never_hidden_or_seeded() {
    let mut w = World::new();
    w.code.program_size = Some(0x4000);
    // 0x4000 is the first byte past the image; 0x5000 is further out.
    let s = w.join_specs(&[run("r1").executes(&[0x1000, 0x4000, 0x5000], 10)]);

    let outside: Vec<u64> = s.outside_image.iter().map(|o| o.pc).collect();
    assert_eq!(outside, vec![0x4000, 0x5000]);
    assert!(s.hidden.is_empty(), "{:?}", s.hidden);
    assert!(
        report::seeds(&s).is_none(),
        "outside-image pcs are no seeds"
    );
    assert_eq!(expand(&s, "outside-image", &plain())["total"], 2);
}

#[test]
fn the_last_byte_of_the_image_can_still_be_hidden_code() {
    let mut w = World::new();
    w.code.program_size = Some(0x4000);
    let s = w.join_specs(&[run("r1").executes(&[0x3fff], 10)]);
    assert!(s.outside_image.is_empty(), "{:?}", s.outside_image);
    assert_eq!(s.hidden.len(), 1);
}

// Hidden regions inside a routine's range.

#[test]
fn a_hidden_region_inside_a_routine_is_a_review_item_not_hidden_code() {
    // gamma's range runs to 0x30ff; its only block ends at 0x300f.
    let s = World::new().join_specs(&[run("r1").executes(&[0x3080], 10)]);

    assert_eq!(s.hidden.len(), 1);
    assert!(s.hidden[0].inside.is_some());

    let c = report::counts(&s, None);
    assert_eq!(c.hidden, 0, "not counted as hidden code");
    assert_eq!(c.review_hidden_inside, 1);
    assert!(c.review_total() >= 1);

    assert!(
        report::seeds(&s).is_none(),
        "the decompiler does not force it"
    );
    let text = report::report_text(&s, None, None);
    assert!(text.contains("hidden code: 0 regions"), "{text}");
    assert!(text.contains("hidden inside routines 1"), "{text}");
    let listed = report::expand_text(&s, "hidden", &plain()).unwrap();
    assert!(listed.contains("needs review"), "{listed}");
}

#[test]
fn seeds_skip_regions_inside_routines_but_keep_the_others() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x3080, 0x6000], 10)]);
    assert_eq!(s.hidden.len(), 2);
    let c = report::counts(&s, None);
    assert_eq!((c.hidden, c.review_hidden_inside), (1, 1));

    let seeds = report::seeds(&s).expect("one region is outside every routine");
    let addrs: Vec<&str> = seeds["seeds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["address"].as_str().unwrap())
        .collect();
    assert_eq!(addrs, vec!["0x006000"]);
}

// Truncated runs.

#[test]
fn a_truncated_run_marks_the_blocks_it_did_not_reach() {
    let s = World::new().join_specs(&[
        run("r1").executes(&[0x1000], 10).truncated_at(300),
        run("r2").executes(&[0x2000], 10),
    ]);
    assert!(block_at(&s, 0x1000).reached);
    assert!(block_at(&s, 0x1000).truncated_runs.is_empty());
    assert!(block_at(&s, 0x2000).truncated_runs.is_empty());
    assert_eq!(block_at(&s, 0x1014).truncated_runs, vec!["r1"]);

    let text = report::expand_text(&s, "blocks.static-only", &plain()).unwrap();
    assert!(text.contains("truncated"), "{text}");
    assert!(text.contains("r1"), "{text}");
}

#[test]
fn without_a_truncated_run_no_block_mentions_truncation() {
    let s = World::new().join_specs(&[run("r1").executes(&[0x1000], 10)]);
    assert!(s.blocks.iter().all(|b| b.truncated_runs.is_empty()));
    let text = report::expand_text(&s, "blocks.static-only", &plain()).unwrap();
    assert!(!text.contains("truncated"), "{text}");
}

// Entering edges when known code sits inside a region's span.

#[test]
fn an_edge_from_known_code_between_two_hidden_pcs_enters_the_region() {
    let mut w = World::new();
    // delta's only block sits between the hidden pcs 0x5000 and 0x5010,
    // which are close enough to merge into one region.
    w.code
        .functions
        .push(func(0x5004, "delta", &[(0x5004, 0x500b)], true));
    w.code
        .blocks
        .as_mut()
        .unwrap()
        .push(blk(0x5004, 0x5004, 0x500b));
    let s = w.join_specs(&[run("r1")
        .executes(&[0x5000, 0x5010], 10)
        .edge(0x5008, 0x5010, 12) // delta falls into the hidden pc
        .edge(0x5000, 0x5010, 13)]); // inside the region's own pcs

    assert_eq!(s.hidden.len(), 1, "{:?}", s.hidden);
    let from: Vec<u64> = s.hidden[0].entered_from.iter().map(|e| e.from).collect();
    assert_eq!(from, vec![0x5008]);
}

// Validation and overflow.

#[test]
fn validate_refuses_a_block_a_fill_run_and_a_table_that_cannot_be_laid_out() {
    assert!(base_map().validate().is_ok());

    let mut m = base_map();
    m.blocks.as_mut().unwrap().push(CodeBlock {
        function: 0x1000,
        start: 0x1010,
        last: 0x1010,
        end: 0x1008,
        instructions: 1,
        succ: vec![],
        indirect: false,
    });
    assert!(m.validate().is_err(), "block ends before it starts");

    let mut m = base_map();
    m.fill.push(FillRun {
        start: 0x80,
        end: 0x70,
        byte: 0,
    });
    assert!(m.validate().is_err(), "fill run ends before it starts");

    let mut m = base_map();
    m.tables.push(CodeTable {
        entity_key: "tbl_big".into(),
        name: "TBL_BIG".into(),
        address: 0x9000,
        kind: None,
        code: false,
        width: Some(1 << 63),
        count: Some(4),
        targets: None,
        readers: vec![],
    });
    assert!(m.validate().is_err(), "width x count overflows");
}

#[test]
fn table_and_asset_facts_with_overflowing_extents_claim_nothing_and_do_not_panic() {
    let baseline = bytes_world().join(&[]);

    let mut w = bytes_world();
    w.code.tables.push(CodeTable {
        entity_key: "tbl_huge".into(),
        name: "TBL_HUGE".into(),
        address: 0x80,
        kind: None,
        code: false,
        width: Some(u64::MAX),
        count: Some(2),
        targets: None,
        readers: vec![],
    });
    w.facts.extend([
        fact(
            "table.huge",
            "table",
            None,
            json!({"space": "rom", "address": "0x90", "count": 4, "stride": "0x8000000000000000"}),
            &[],
        ),
        fact(
            "table.high",
            "table",
            None,
            json!({"space": "rom", "address": "0xfffffffffffffff0", "count": 4, "stride": 8}),
            &[],
        ),
        fact(
            "asset.high",
            "asset",
            None,
            json!({"space": "rom", "address": "0xfffffffffffffff0", "size": 0x100}),
            &[],
        ),
    ]);
    let s = w.join(&[]);

    assert_eq!(s.bytes.counts, baseline.bytes.counts);
    assert_eq!(s.bytes.overlaps.len(), baseline.bytes.overlaps.len());
}

#[test]
fn building_with_an_invalid_code_map_is_an_error_not_a_panic() {
    use callimachus_core::storage::{SqliteBackend, StorageBackend};
    use callimachus_core::types::Corpus;

    let db = SqliteBackend::open_in_memory().unwrap();
    db.corpus_insert(&Corpus::new(
        CORP.into(),
        "Toy".into(),
        "binary-export".into(),
        "/nowhere".into(),
    ))
    .unwrap();
    let mut code = base_map();
    code.fill.push(FillRun {
        start: 0x80,
        end: 0x70,
        byte: 0,
    });
    let err = build::compute(&db, CORP, &code, br#"{"format": 1}"#, "kb.json")
        .expect_err("invalid code map");
    assert!(err.to_string().contains("ends before it starts"), "{err}");
    assert!(build::build(&db, CORP, &code, br#"{"format": 1}"#, "kb.json").is_err());
}

// Input digest.

#[test]
fn the_input_digest_changes_with_the_static_edges_and_the_address_mask() {
    let code = base_map();
    let digest = |edges: &[StaticEdge], mask: Option<u64>| {
        build::input_digest(&code, &[], &[], edges, mask, b"{}")
    };
    let base = digest(&[], None);
    assert_eq!(base, digest(&[], None), "stable for equal inputs");

    let one = [edge("a", "calls", "b")];
    assert_ne!(base, digest(&one, None), "only the edges differ");
    assert_ne!(digest(&one, None), digest(&[edge("a", "calls", "c")], None));
    assert_ne!(base, digest(&[], Some(0xff_ffff)), "only the mask differs");
    assert_ne!(digest(&[], Some(0xff_ffff)), digest(&[], Some(0xff_fffe)));
}

// ── Player-facing by reads, writes, tables and callees (K18.4) ───────────────

const NEEDS_REASON: &str = "needs a reason:";

/// beta (0x2000) reads a per-shot target slot with topic "weapons" and never
/// writes it. Its second block (the branch that aims) never runs.
fn reader_world() -> World {
    let mut w = World::new();
    w.facts = vec![fact(
        "var.target",
        "variable",
        Some("weapons"),
        json!({"space": "wram", "address": "0xff0030"}),
        &["toy:ram_ff0030"],
    )];
    w.edges = vec![edge("toy:0x2000", "reads", "toy:ram_ff0030")];
    w.config = config(json!({"format": 1, "player_facing_topics": ["weapons"]}));
    w
}

fn basis_of(r: &callimachus_core::kb::snapshot::Routine) -> Vec<(String, String)> {
    r.player_facing_basis
        .iter()
        .map(|b| (b.kind.clone(), b.via.clone()))
        .collect()
}

#[test]
fn a_routine_that_only_reads_player_facing_state_is_player_facing_by_read() {
    let s = reader_world().join(&[]);
    let beta = routine(&s, 0x2000);
    assert!(beta.player_facing);
    assert_eq!(
        basis_of(beta),
        vec![("read".to_string(), "toy:ram_ff0030".to_string())]
    );
    assert!(beta.topics.is_empty(), "a read still confers no topic");
    assert!(!routine(&s, 0x1000).player_facing);
}

#[test]
fn a_never_run_branch_of_a_routine_that_reads_player_facing_state_needs_a_reason() {
    // beta's first block runs, the aiming branch (0x2020) never does.
    let s = reader_world().join_specs(&[run("r1").executes(&[0x2000], 10)]);

    let text = report::report_text(&s, None, None);
    assert!(
        text.contains("player-facing static-only blocks: 1 in 1 routines"),
        "{text}"
    );
    let needs = text
        .split(NEEDS_REASON)
        .nth(1)
        .unwrap_or_else(|| panic!("no needs-a-reason line: {text}"));
    assert!(needs.contains("0x002000 beta"), "{text}");
    assert!(needs.contains("0x002020-0x00203f"), "{text}");
    assert!(
        needs.contains("player-facing by read toy:ram_ff0030 (weapons)"),
        "the report says why: {text}"
    );

    let v = expand(&s, "blocks.needs-reason", &plain());
    assert_eq!(v["total"], 1);
    assert_eq!(v["items"][0]["name"], "beta");
    assert_eq!(v["items"][0]["start"], "0x002020");
    assert_eq!(v["items"][0]["player_facing_basis"][0]["kind"], "read");
    assert_eq!(
        v["items"][0]["player_facing_basis"][0]["via"],
        "toy:ram_ff0030"
    );
}

#[test]
fn the_basis_is_carried_in_the_routine_and_block_expansions() {
    let s = reader_world().join_specs(&[run("r1").executes(&[0x2000], 10)]);
    let reached = expand(&s, "routines.reached", &plain());
    let item = &reached["items"][0];
    assert_eq!(item["name"], "beta");
    assert_eq!(item["player_facing"], true);
    assert_eq!(item["player_facing_basis"][0]["kind"], "read");
    assert_eq!(item["player_facing_basis"][0]["via"], "toy:ram_ff0030");
    assert_eq!(item["player_facing_basis"][0]["topic"], "weapons");

    let blocks = expand(&s, "blocks.static-only", &plain());
    let b = blocks["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["start"] == "0x002020")
        .expect("beta's branch");
    assert_eq!(b["player_facing_basis"][0]["kind"], "read");
}

#[test]
fn a_write_to_player_facing_state_gives_a_write_basis() {
    let mut w = reader_world();
    w.edges = vec![edge("toy:0x2000", "writes", "toy:ram_ff0030")];
    let s = w.join(&[]);
    let beta = routine(&s, 0x2000);
    assert!(beta.player_facing);
    assert_eq!(
        basis_of(beta),
        vec![("write".to_string(), "toy:ram_ff0030".to_string())]
    );
}

#[test]
fn using_a_player_facing_table_gives_a_table_basis() {
    let mut w = World::new();
    w.facts = vec![fact(
        "table.weapons",
        "table",
        Some("weapons"),
        json!({"space": "rom", "address": "0x8000"}),
        &["toy:tbl_8000"],
    )];
    w.edges = vec![edge("toy:0x3000", "uses_table", "toy:tbl_8000")];
    w.config = config(json!({"format": 1, "player_facing_topics": ["weapons"]}));
    let s = w.join(&[]);
    assert_eq!(
        basis_of(routine(&s, 0x3000)),
        vec![("table".to_string(), "toy:tbl_8000".to_string())]
    );
}

#[test]
fn a_routine_touching_only_non_player_facing_topics_is_not_player_facing() {
    let mut w = World::new();
    w.facts = vec![fact(
        "var.music",
        "variable",
        Some("audio"),
        json!({"space": "wram", "address": "0xff0040"}),
        &["toy:ram_ff0040"],
    )];
    w.edges = vec![
        edge("toy:0x1000", "reads", "toy:ram_ff0040"),
        edge("toy:0x2000", "writes", "toy:ram_ff0040"),
    ];
    w.config = config(json!({"format": 1, "player_facing_topics": ["weapons"]}));
    let s = w.join(&[]);
    for r in &s.routines {
        assert!(!r.player_facing, "{}", r.name);
        assert!(r.player_facing_basis.is_empty(), "{}", r.name);
    }
}

/// Chain: beta (reads the weapons slot) -> alpha -> gamma -> delta, each of
/// which touches a variable whose topic is not player-facing; eps is called
/// by beta but touches nothing; zeta touches the misc variable and nobody
/// calls it.
fn callee_world() -> World {
    let mut w = reader_world();
    w.code.functions.extend([
        func(0x4000, "delta", &[(0x4000, 0x400f)], true),
        func(0x5000, "eps", &[(0x5000, 0x500f)], true),
        func(0x6000, "zeta", &[(0x6000, 0x600f)], true),
    ]);
    w.facts.push(fact(
        "var.misc",
        "variable",
        Some("misc"),
        json!({"space": "wram", "address": "0xff0050"}),
        &["toy:ram_ff0050"],
    ));
    w.edges.extend([
        edge("toy:0x2000", "calls", "toy:0x1000"),
        edge("toy:0x1000", "calls", "toy:0x3000"),
        edge("toy:0x3000", "calls", "toy:0x4000"),
        edge("toy:0x2000", "calls", "toy:0x5000"),
        edge("toy:0x1000", "reads", "toy:ram_ff0050"),
        edge("toy:0x3000", "writes", "toy:ram_ff0050"),
        edge("toy:0x4000", "reads", "toy:ram_ff0050"),
        edge("toy:0x6000", "reads", "toy:ram_ff0050"),
    ]);
    w
}

#[test]
fn a_callee_touching_only_non_player_facing_topics_is_not_player_facing() {
    // alpha (called by beta, which reads the weapons slot) and gamma (called by
    // alpha) touch only `misc` state, and `misc` is not player-facing.
    let s = callee_world().join(&[]);
    assert!(
        routine(&s, 0x2000).player_facing,
        "beta reads weapons state"
    );
    for addr in [0x1000, 0x3000] {
        let r = routine(&s, addr);
        assert!(!r.player_facing, "{}", r.name);
        assert!(r.player_facing_basis.is_empty(), "{}", r.name);
    }
}

#[test]
fn a_callee_of_a_player_facing_routine_that_touches_player_facing_state_is_player_facing() {
    let mut w = callee_world();
    // alpha now also writes the weapons slot.
    w.edges.push(edge("toy:0x1000", "writes", "toy:ram_ff0030"));
    let s = w.join(&[]);
    let alpha = routine(&s, 0x1000);
    assert!(alpha.player_facing);
    assert!(
        alpha
            .player_facing_basis
            .iter()
            .all(|b| b.topic == "weapons"),
        "{:?}",
        alpha.player_facing_basis
    );
    // gamma, two calls from beta, still touches only misc state.
    assert!(!routine(&s, 0x3000).player_facing);
}

#[test]
fn player_facing_does_not_spread_three_calls_away() {
    let s = callee_world().join(&[]);
    assert!(
        !routine(&s, 0x4000).player_facing,
        "delta is three calls from beta"
    );
}

#[test]
fn a_callee_touching_no_topic_state_and_an_uncalled_toucher_are_not_player_facing() {
    let s = callee_world().join(&[]);
    assert!(
        !routine(&s, 0x5000).player_facing,
        "called by a player-facing routine but touches no state"
    );
    assert!(
        !routine(&s, 0x6000).player_facing,
        "touches topic'd state but nobody player-facing calls it"
    );
}

// ── Topic filters find routines that only read player-facing state ───────────

#[test]
fn a_routine_that_only_reads_player_facing_state_has_the_topic_for_filtering() {
    let s = reader_world().join(&[]);
    let beta = routine(&s, 0x2000);
    assert!(beta.topics.is_empty(), "a read still confers no topic tag");
    assert!(beta.has_topic("weapons"));
    assert!(!beta.has_topic("audio"));
    assert!(!routine(&s, 0x1000).has_topic("weapons"));
}

#[test]
fn a_topic_filter_on_the_expansions_includes_routines_that_only_read_the_topics_state() {
    let s = reader_world().join(&[]);
    let weapons = expand(
        &s,
        "routines.static-only",
        &ExpandOptions {
            topic: Some("weapons".into()),
            ..Default::default()
        },
    );
    assert_eq!(weapons["total"], 1, "{weapons}");
    assert_eq!(weapons["items"][0]["name"], "beta");
    let audio = expand(
        &s,
        "routines.static-only",
        &ExpandOptions {
            topic: Some("audio".into()),
            ..Default::default()
        },
    );
    assert_eq!(audio["total"], 0);
}

#[test]
fn the_topic_table_and_topic_report_count_a_routine_that_only_reads_the_topics_state() {
    let s = reader_world().join(&[]);
    let text = report::report_text(&s, None, Some("weapons"));
    assert!(!text.contains("topics: none"), "{text}");
    let row = text
        .lines()
        .find(|l| l.starts_with("weapons"))
        .unwrap_or_else(|| panic!("no weapons row: {text}"));
    let cols: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(cols[1], "1", "one routine under weapons: {row}");
    assert_eq!(*cols.last().unwrap(), "yes", "{row}");

    let v = report::report_json(&s, None, Some("weapons"));
    let rows = v["topics"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(rows[0]["topic"], "weapons");
    assert_eq!(rows[0]["routines"], 1);
    assert_eq!(rows[0]["player_facing"], true);
}

#[test]
fn the_unfiltered_topic_table_lists_a_topic_only_a_reader_touches() {
    let s = reader_world().join(&[]);
    let v = report::report_json(&s, None, None);
    let topics: Vec<&str> = v["topics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["topic"].as_str().unwrap())
        .collect();
    assert_eq!(topics, vec!["weapons"]);
}

// ── player_facing_exempt ─────────────────────────────────────────────────────

/// beta reads and gamma writes the exempt timer; alpha reads a real weapons
/// slot.
fn exempt_world(exempt: &[&str]) -> World {
    let mut w = World::new();
    w.facts = vec![
        fact(
            "var.timer",
            "variable",
            Some("weapons"),
            json!({"space": "wram", "address": "0xff0060"}),
            &["toy:ram_ff0060"],
        ),
        fact(
            "var.slot",
            "variable",
            Some("weapons"),
            json!({"space": "wram", "address": "0xff0070"}),
            &["toy:ram_ff0070"],
        ),
    ];
    w.edges = vec![
        edge("toy:0x1000", "reads", "toy:ram_ff0070"),
        edge("toy:0x2000", "reads", "toy:ram_ff0060"),
        edge("toy:0x3000", "writes", "toy:ram_ff0060"),
    ];
    w.config = config(json!({
        "format": 1,
        "player_facing_topics": ["weapons"],
        "player_facing_exempt": exempt,
    }));
    w
}

#[test]
fn the_config_parses_player_facing_exempt_fact_ids() {
    let c = config(json!({"format": 1, "player_facing_exempt": ["var.timer"]}));
    assert_eq!(c.player_facing_exempt, vec!["var.timer".to_string()]);
    assert!(no_config().player_facing_exempt.is_empty());
}

#[test]
fn without_an_exemption_reading_or_writing_the_variable_is_player_facing() {
    let s = exempt_world(&[]).join(&[]);
    assert!(routine(&s, 0x2000).player_facing);
    assert!(routine(&s, 0x3000).player_facing);
}

#[test]
fn an_exempt_variables_reads_and_writes_do_not_make_a_routine_player_facing() {
    let s = exempt_world(&["var.timer"]).join(&[]);
    for addr in [0x2000, 0x3000] {
        let r = routine(&s, addr);
        assert!(!r.player_facing, "{}", r.name);
        assert!(r.player_facing_basis.is_empty(), "{}", r.name);
    }
    let alpha = routine(&s, 0x1000);
    assert!(alpha.player_facing, "other weapons state still counts");
    assert_eq!(
        basis_of(alpha),
        vec![("read".to_string(), "toy:ram_ff0070".to_string())]
    );
}

#[test]
fn the_report_says_which_variables_were_exempted_from_player_facing() {
    let s = exempt_world(&["var.timer"]).join(&[]);
    let text = report::report_text(&s, None, None);
    assert!(
        text.contains("exempted from player-facing: var.timer"),
        "{text}"
    );
    let plain_text = report::report_text(&exempt_world(&[]).join(&[]), None, None);
    assert!(
        !plain_text.contains("exempted from player-facing"),
        "{plain_text}"
    );
}

// ── --basis on blocks.needs-reason ───────────────────────────────────────────

/// alpha reads the weapons slot, beta writes it; neither runs past its first
/// block, so both have never-run branches.
fn basis_world() -> World {
    let mut w = reader_world();
    w.edges = vec![
        edge("toy:0x1000", "reads", "toy:ram_ff0030"),
        edge("toy:0x2000", "writes", "toy:ram_ff0030"),
    ];
    w
}

fn needs_reason_names(s: &Snapshot, basis: &[&str]) -> Vec<String> {
    let v = expand(
        s,
        "blocks.needs-reason",
        &ExpandOptions {
            basis: basis.iter().map(|b| b.to_string()).collect(),
            ..Default::default()
        },
    );
    let mut names: Vec<String> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    names.dedup();
    names
}

#[test]
fn the_basis_filter_keeps_only_routines_player_facing_by_that_basis() {
    let s = basis_world().join_specs(&[run("r1").executes(&[0x1000, 0x2000], 10)]);
    assert_eq!(needs_reason_names(&s, &[]), vec!["alpha", "beta"]);
    assert_eq!(needs_reason_names(&s, &["read"]), vec!["alpha"]);
    assert_eq!(needs_reason_names(&s, &["write"]), vec!["beta"]);
    assert_eq!(
        needs_reason_names(&s, &["read", "write"]),
        vec!["alpha", "beta"]
    );
    assert!(needs_reason_names(&s, &["table"]).is_empty());
}

// ── Vector targets: interrupt or call (#98 leftovers) ────────────────────────

/// beta (0x2000) is a vector target. alpha's instruction 0x1004 is in the
/// middle of its first block; 0x1008 is that block's last instruction.
fn vector_world(call_edges: &[(&str, &str)]) -> World {
    let mut w = World::new();
    w.code.functions[1].vector = true;
    w.edges = call_edges
        .iter()
        .map(|(a, b)| edge(a, "calls", b))
        .collect();
    w
}

#[test]
fn a_vector_target_entered_from_a_routine_with_a_static_call_to_it_is_called() {
    let w = vector_world(&[("toy:0x1000", "toy:0x2000")]);
    let s = w.join_specs(&[run("r1").executes(&[0x1000], 5).edge(0x1004, 0x2000, 11)]);
    let beta = routine(&s, 0x2000);
    assert_eq!(beta.entered_by, vec![0x1000]);
    assert!(!beta.entered_by_interrupt);
}

#[test]
fn a_vector_target_entered_from_a_routine_with_no_static_call_to_it_is_an_interrupt() {
    // The corpus has calls edges (gamma calls beta), none from alpha.
    let w = vector_world(&[("toy:0x3000", "toy:0x2000")]);
    for from in [0x1004, 0x1008] {
        let s = w.join_specs(&[run("r1").executes(&[0x1000], 5).edge(from, 0x2000, 11)]);
        let beta = routine(&s, 0x2000);
        assert!(beta.entered_by.is_empty(), "from {from:#x}");
        assert!(beta.entered_by_interrupt, "from {from:#x}");
    }
}

#[test]
fn without_any_calls_edge_the_instruction_rule_still_decides() {
    let w = vector_world(&[]);
    let mid = w.join_specs(&[run("r1").executes(&[0x1000], 5).edge(0x1004, 0x2000, 11)]);
    assert!(routine(&mid, 0x2000).entered_by_interrupt);
    assert!(routine(&mid, 0x2000).entered_by.is_empty());

    let last = w.join_specs(&[run("r1").executes(&[0x1000], 5).edge(0x1008, 0x2000, 11)]);
    assert_eq!(routine(&last, 0x2000).entered_by, vec![0x1000]);
    assert!(!routine(&last, 0x2000).entered_by_interrupt);
}
