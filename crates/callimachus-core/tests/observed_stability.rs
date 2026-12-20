//! Stability of observed grounding: the grounding hash (which decides whether a
//! pass re-derives an entity) moves only when the *qualitative* picture of a
//! routine moves. Adding a run that shows nothing new leaves every hash alone,
//! so `find_stale` lists nothing and an index run makes no LLM call; a run that
//! reaches a new block of one routine re-derives that routine only.
//!
//! Also here: a no-op rebuild stays linear in the number of entities.
//!
//! The snapshot is built the real way: a synthetic code map, evidence runs
//! written to disk and `kb::build::build`. Fictional platform `toy16`; the
//! functions are the four of the fact-propagation world.

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/hooked_backend.rs"]
mod hooked;
#[path = "common/kb_runs.rs"]
mod kb_runs;
#[path = "common/observed_snapshot.rs"]
mod snap;
#[path = "common/propagation_adapter.rs"]
mod toy;
#[path = "common/propagation_world.rs"]
mod world;

use std::collections::BTreeMap;
use std::sync::Arc;

use callimachus_core::adapter::SourceAdapter;
use callimachus_core::indexing::entity_filter::EntityFilter;
use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline, IndexResult};
use callimachus_core::indexing::staleness::{StalePass, find_stale};
use callimachus_core::kb::build::{self, BuildOutcome};
use callimachus_core::kb::{CodeBlock, CodeFunction, CodeMap, CodeTable};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::Pass;
use callimachus_llm::{DryRunProvider, EstimatingProvider, LlmProvider};
use fixture::*;
use hooked::HookedBackend;
use kb_runs::RunSpec;
use serde_json::json;
use world::*;

const CART: &str = "aa11bb22cc33";
const FLOW: u64 = 0xff0030;

// ── the synthetic program ────────────────────────────────────────────────────

fn func(address: u64, ranges: (u64, u64)) -> CodeFunction {
    CodeFunction {
        entity_key: format!("fun_{address:08x}"),
        name: format!("FUN_{address:08x}"),
        address,
        ranges: vec![ranges],
        has_c: true,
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

/// F1 (three blocks), F2 (two), F3 (one), F4 (two).
fn code_map() -> CodeMap {
    CodeMap {
        functions: vec![
            func(0x1000, (0x1000, 0x101f)),
            func(0x2000, (0x2000, 0x203f)),
            func(0x3000, (0x3000, 0x300f)),
            func(0x4000, (0x4000, 0x401f)),
        ],
        blocks: Some(vec![
            blk(0x1000, 0x1000, 0x1009),
            blk(0x1000, 0x100a, 0x1013),
            blk(0x1000, 0x1014, 0x101f),
            blk(0x2000, 0x2000, 0x201f),
            blk(0x2000, 0x2020, 0x203f),
            blk(0x3000, 0x3000, 0x300f),
            blk(0x4000, 0x4000, 0x400f),
            blk(0x4000, 0x4010, 0x401f),
        ]),
        tables: vec![],
        fill: vec![],
        program_size: None,
        source_digest: "src".into(),
    }
}

const KB_CONFIG: &str = r#"{"format":1,"states":[
  {"name":"play","when":{"var":"var.flow","eq":4}},
  {"name":"boss","when":{"var":"var.flow","eq":7}}
]}"#;

/// A run that watches the flow variable: state 0 is flow 2 (no named state),
/// state 1 is `play`, state 2 is `boss`.
fn spec(id: &str) -> RunSpec {
    RunSpec::new(id, CART)
        .watching("flow", Some(FLOW), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
        .state(2, json!({"flow": 7}))
}

/// What the first recording showed: F1 (two of three blocks, in `play`, called
/// from F4), F2 and F4 (their first blocks, in `play`); F3 never ran.
fn base_run() -> RunSpec {
    spec("r1")
        .executes_in(1, &[0x1000, 0x100a, 0x2000, 0x4000], 10)
        .executes_in(0, &[0x1000], 3)
        .edge(0x4004, 0x1000, 12)
}

/// Execute `pcs` in `state` with a large frame count and an early first frame.
fn heavy(mut spec: RunSpec, state: u32, pcs: &[u64]) -> RunSpec {
    for &pc in pcs {
        spec.coverage.push((pc, state, 90_000, 1, 80_000));
    }
    spec
}

// ── the lab ──────────────────────────────────────────────────────────────────

struct Lab {
    db: Arc<SqliteBackend>,
    toy: Arc<toy::Toy>,
    llm: Arc<DryRunProvider>,
    runs: tempfile::TempDir,
    /// The program's code map; tests may add tables before recording a run.
    code: CodeMap,
}

struct Outcome {
    calls: u64,
    derived: Vec<String>,
}

impl Lab {
    /// The propagation world plus the flow variable, with `base_run` recorded
    /// and its snapshot built.
    fn new() -> Self {
        let db = propagation_world();
        import_facts(
            &db,
            GAME,
            vec![var_fact(
                "var.flow",
                "Game flow",
                "confirmed",
                "0xff0030",
                "wram",
            )],
        );
        // Evidence runs are checked against the corpus's program hash.
        let mut config = game_corpus(&db).config;
        config["cartridge_sha256"] = json!(CART);
        db.corpus_set_config(GAME, &config).unwrap();
        let lab = Lab {
            db,
            toy: toy::Toy::new(),
            llm: Arc::new(DryRunProvider::new()),
            runs: tempfile::tempdir().unwrap(),
            code: code_map(),
        };
        let out = lab.record(base_run());
        assert!(out.stored);
        assert!(
            out.snapshot.runs.iter().all(|r| r.resolved()),
            "{:?}",
            out.snapshot
                .runs
                .iter()
                .map(|r| &r.unresolved)
                .collect::<Vec<_>>()
        );
        lab
    }

    /// Register a run folder and rebuild the snapshot.
    fn record(&self, spec: RunSpec) -> BuildOutcome {
        let dir = spec.write(self.runs.path());
        self.db
            .kb_run_add(GAME, &spec.id, dir.to_str().unwrap())
            .unwrap();
        build::build(
            self.db.as_ref(),
            GAME,
            &self.code,
            KB_CONFIG.as_bytes(),
            "kb.json",
        )
        .unwrap_or_else(|e| panic!("kb build: {e}"))
    }

    fn adapter(&self) -> Arc<dyn SourceAdapter> {
        self.toy.clone()
    }

    fn dyn_db(&self) -> Arc<dyn StorageBackend> {
        self.db.clone()
    }

    fn pipeline(&self, llm: Arc<dyn LlmProvider>) -> IndexPipeline {
        IndexPipeline {
            db: self.db.clone(),
            adapter: self.adapter(),
            llm,
            embedder: None,
        }
    }

    /// A purpose-pass run: the LLM calls it made and the entities derived.
    async fn derive(&self) -> Outcome {
        self.toy.clear();
        let before = self.llm.call_count();
        self.pipeline(self.llm.clone())
            .run(
                &game_corpus(&self.db),
                IndexOptions {
                    passes: vec![Pass::Purpose],
                    concurrency: Some(4),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut derived = self.toy.take("purpose");
        derived.retain(|d| d != toy::CORPUS);
        Outcome {
            calls: self.llm.call_count() - before,
            derived,
        }
    }

    /// The calls an `--estimate` of the purpose pass would make.
    async fn estimated_calls(&self) -> u64 {
        let llm: Arc<dyn LlmProvider> = Arc::new(EstimatingProvider::new(self.llm.clone(), 0));
        let result: IndexResult = self
            .pipeline(llm)
            .run(
                &game_corpus(&self.db),
                IndexOptions {
                    passes: vec![Pass::Purpose],
                    concurrency: Some(4),
                    estimate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        result
            .estimates
            .iter()
            .find(|e| e.pass == "purpose")
            .expect("a purpose estimate")
            .calls
    }

    fn stale(&self) -> Vec<String> {
        let mut names: Vec<String> = find_stale(
            &self.dyn_db(),
            &game_corpus(&self.db),
            self.adapter(),
            &[StalePass::Purpose],
            &EntityFilter::All,
            None,
        )
        .unwrap()
        .into_iter()
        .map(|e| e.entity_name)
        .collect();
        names.sort();
        names
    }

    /// The grounding the passes would use now, by function, in the corpus's
    /// default mode.
    fn groundings(&self) -> BTreeMap<String, (String, String)> {
        let ctx =
            GroundingContext::load(self.dyn_db(), &game_corpus(&self.db), self.adapter(), None)
                .unwrap();
        assert_eq!(ctx.mode, GroundingMode::Observed);
        ALL_FUNCTIONS
            .iter()
            .map(|name| {
                let e = self
                    .db
                    .entity_get_by_id(&function_id(name))
                    .unwrap()
                    .unwrap();
                let chunk = self
                    .db
                    .chunk_get_by_uri(&e.first_location.clone().unwrap().uri())
                    .unwrap()
                    .unwrap();
                let g = ctx.build_for(&e, &chunk.content).unwrap();
                (name.to_string(), (g.artifact_hash().to_string(), g.block))
            })
            .collect()
    }

    fn hashes(&self) -> BTreeMap<String, String> {
        self.groundings()
            .into_iter()
            .map(|(k, (h, _))| (k, h))
            .collect()
    }

    fn block(&self, function: &str) -> String {
        self.groundings()[function].1.clone()
    }

    /// Functions whose hash differs between two readings.
    fn changed(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
        after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(v))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Lab with purposes derived for all four functions.
    async fn derived() -> Self {
        let lab = Lab::new();
        let out = lab.derive().await;
        assert_eq!(out.calls, 4, "{:?}", out.derived);
        assert!(lab.stale().is_empty());
        lab
    }
}

fn strs(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

// ── the baseline is really observed ──────────────────────────────────────────

#[tokio::test]
async fn the_baseline_is_grounded_in_what_the_recording_showed() {
    let lab = Lab::new();
    let f1 = lab.block(F1);
    assert!(
        f1.contains("Observed in recorded runs (absence is not proof):"),
        "{f1}"
    );
    assert!(f1.contains("- observed running in states: play"), "{f1}");
    assert!(
        f1.contains("- blocks: 2 of 3 reached; never reached: 0x001014-0x00101f"),
        "{f1}"
    );
    assert!(
        f1.contains("- entered from routines: FUN_00004000 (0x004000)"),
        "{f1}"
    );
    assert!(
        lab.block(F3)
            .contains("- never observed running in any recorded run"),
        "{}",
        lab.block(F3)
    );
}

// ── a run that shows nothing new ─────────────────────────────────────────────

#[tokio::test]
async fn a_run_over_ground_already_seen_changes_no_hash_and_costs_no_llm_call() {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    // Same blocks, same named states, same caller: more frames, earlier
    // first sightings, another run id.
    let again = heavy(spec("r2"), 1, &[0x1000, 0x100a, 0x2000, 0x4000]).edge(0x4004, 0x1000, 3);
    let again = heavy(again, 0, &[0x1000]);
    let built = lab.record(again);
    assert!(built.stored, "the snapshot did change (a new run is in it)");

    assert_eq!(Lab::changed(&before, &lab.hashes()), Vec::<String>::new());
    assert_eq!(lab.stale(), Vec::<String>::new());
    assert_eq!(lab.estimated_calls().await, 0);
    let out = lab.derive().await;
    assert_eq!(out.calls, 0, "re-derived {:?}", out.derived);
}

#[tokio::test]
async fn a_run_that_only_adds_frames_leaves_every_hash_alone() {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    // The very same coverage as the first run, many times over.
    let more_frames = heavy(spec("r1-long"), 1, &[0x1000, 0x100a, 0x2000, 0x4000]);
    lab.record(heavy(more_frames, 0, &[0x1000]).edge(0x4004, 0x1000, 99));

    assert_eq!(before, lab.hashes());
    assert_eq!(lab.stale(), Vec::<String>::new());
}

#[tokio::test]
async fn re_recording_the_same_coverage_under_a_different_run_id_leaves_every_hash_alone() {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    // Ids that sort before and after the first run's.
    lab.record(base_run_as("a-first"));
    lab.record(base_run_as("zz-last"));

    assert_eq!(before, lab.hashes());
    assert_eq!(lab.stale(), Vec::<String>::new());
    assert_eq!(lab.derive().await.calls, 0);
}

fn base_run_as(id: &str) -> RunSpec {
    let mut s = base_run();
    s.id = id.into();
    s
}

// ── a run that shows something new ───────────────────────────────────────────

/// Record a run that executes `pcs` in state 0 and check exactly `function`
/// is re-derived: its hash alone changes, `find_stale` lists it alone, the
/// estimate and the real run both make one call, and the run after is quiet.
async fn a_newly_reached_block_re_derives_only_its_routine(function: &str, pcs: &[u64]) {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    lab.record(spec("r2").executes_in(0, pcs, 40));

    assert_eq!(Lab::changed(&before, &lab.hashes()), strs(&[function]));
    assert_eq!(lab.stale(), strs(&[function]));
    assert_eq!(lab.estimated_calls().await, 1);
    let out = lab.derive().await;
    assert_eq!((out.calls, out.derived), (1, strs(&[function])));
    assert_eq!(lab.stale(), Vec::<String>::new());
    assert_eq!(lab.derive().await.calls, 0);
}

#[tokio::test]
async fn reaching_a_new_block_of_one_routine_re_derives_that_routine_only() {
    a_newly_reached_block_re_derives_only_its_routine(F1, &[0x1014]).await;
}

#[tokio::test]
async fn reaching_a_new_block_of_another_routine_re_derives_that_routine_only() {
    a_newly_reached_block_re_derives_only_its_routine(F2, &[0x2020]).await;
    a_newly_reached_block_re_derives_only_its_routine(F4, &[0x4010]).await;
}

#[tokio::test]
async fn reaching_a_routine_for_the_first_time_re_derives_it_only() {
    // F3 went from "never observed" to reached.
    a_newly_reached_block_re_derives_only_its_routine(F3, &[0x3000]).await;
}

#[tokio::test]
async fn the_new_block_shows_up_in_the_blocks_line_and_nowhere_else_in_that_routine() {
    let lab = Lab::derived().await;
    lab.record(spec("r2").executes_in(0, &[0x1014], 40));
    let block = lab.block(F1);
    assert!(block.contains("- blocks: 3 of 3 reached"), "{block}");
    assert!(!block.contains("never reached"), "{block}");
}

#[tokio::test]
async fn a_routine_seen_in_a_new_named_state_is_re_derived_alone() {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    // F2's first block, now also while the flow is 7 (`boss`).
    lab.record(spec("r2").executes_in(2, &[0x2000], 40));

    assert!(
        lab.block(F2)
            .contains("- observed running in states: boss, play")
    );
    assert_eq!(Lab::changed(&before, &lab.hashes()), strs(&[F2]));
    assert_eq!(lab.stale(), strs(&[F2]));
}

#[tokio::test]
async fn a_routine_entered_from_a_new_calling_routine_is_re_derived_alone() {
    let lab = Lab::derived().await;
    let before = lab.hashes();

    // F2 now also calls F1 (an edge from inside F2 to F1's entry).
    lab.record(
        spec("r2")
            .executes_in(1, &[0x1000, 0x2000], 40)
            .edge(0x2004, 0x1000, 41),
    );

    assert!(
        lab.block(F1)
            .contains("- entered from routines: FUN_00002000 (0x002000), FUN_00004000 (0x004000)"),
        "{}",
        lab.block(F1)
    );
    assert_eq!(Lab::changed(&before, &lab.hashes()), strs(&[F1]));
    assert_eq!(lab.stale(), strs(&[F1]));
}

#[tokio::test]
async fn a_routine_dispatched_through_a_table_says_so_and_is_re_derived_alone() {
    let mut lab = Lab::derived().await;
    let before = lab.hashes();

    // A code table whose entries point at F1, F2, nothing, and F3; F2 reads it.
    lab.code.tables = vec![CodeTable {
        entity_key: "tbl_9000".into(),
        name: "TBL_9000".into(),
        address: 0x9000,
        kind: Some("code-pointers".into()),
        code: true,
        width: Some(4),
        count: Some(4),
        targets: Some(vec![Some(0x1000), Some(0x2000), None, Some(0x3000)]),
        readers: vec![0x2000],
    }];
    // F2 jumped through the table to F3 (index 3) only. F3 is entered from
    // nowhere else, so the index is unambiguous; F1 is also entered directly
    // (from 0x4000), so a dispatch to it would only be a review item.
    lab.record(
        spec("r2")
            .executes_in(1, &[0x2004, 0x3000], 40)
            .edge(0x2004, 0x3000, 41),
    );

    assert!(
        lab.block(F3)
            .contains("- dispatched through table 0x009000 (indices observed: 3)"),
        "{}",
        lab.block(F3)
    );
    assert!(!lab.block(F1).contains("dispatched"), "{}", lab.block(F1));
    assert!(!lab.block(F2).contains("dispatched"), "{}", lab.block(F2));
    assert!(Lab::changed(&before, &lab.hashes()).contains(&F3.to_string()));
    assert!(!Lab::changed(&before, &lab.hashes()).contains(&F1.to_string()));
}

// ── a no-op rebuild stays linear ─────────────────────────────────────────────

/// `n` functions that each read their own documented variable, a snapshot
/// reaching all of them, and purposes derived for all.
async fn scaled_lab(n: u64) -> (Arc<SqliteBackend>, Arc<toy::Toy>) {
    let db = bare_game();
    let mut facts = Vec::new();
    for i in 0..n {
        let addr = 0x10_0000 + i * 0x10;
        let name = format!("FUN_{addr:08x}");
        add_function_with_source(
            db.as_ref(),
            &name,
            Some(addr),
            &format!("void {name}(void)\n{{\n  return;\n}}\n"),
        );
        let var = 0xb0_0000 + i;
        add_entity(
            db.as_ref(),
            GAME,
            &format!("DAT_{var:08x}"),
            "variable",
            Some(var),
        );
        add_edge(
            db.as_ref(),
            &format!("r{i}"),
            &format!("game:{}", name.to_lowercase()),
            &format!("game:dat_{var:08x}"),
            "reads",
        );
        facts.push(var_fact(
            &format!("var.v{i}"),
            &format!("variable {i}"),
            "confirmed",
            &format!("0x{var:x}"),
            "wram",
        ));
    }
    import_facts(&db, GAME, facts);
    let mut s = snap::Snap::new(GAME, &["play"]);
    for i in 0..n {
        let addr = 0x10_0000 + i * 0x10;
        s = s.routine(
            snap::R::new(&format!("FUN_{addr:08x}"), addr)
                .blocks(&[(addr, addr + 7, true), (addr + 8, addr + 15, i % 2 == 0)])
                .states(&["play"]),
        );
    }
    s.store(db.as_ref());
    let toy = toy::Toy::new();
    let llm = Arc::new(DryRunProvider::new());
    IndexPipeline {
        db: db.clone(),
        adapter: toy.clone(),
        llm: llm.clone(),
        embedder: None,
    }
    .run(
        &game_corpus(&db),
        IndexOptions {
            passes: vec![Pass::Summarize, Pass::Purpose],
            concurrency: Some(4),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        llm.call_count() >= 2 * n,
        "a summary and a purpose per function"
    );
    (db, toy)
}

/// Backend calls made by a no-op `find_stale` and by a no-op summarize and
/// purpose pass (none may make an LLM call), over `n` functions.
async fn noop_queries(n: u64) -> ([(&'static str, u64); 3], std::time::Duration) {
    let (db, toy) = scaled_lab(n).await;
    let started = std::time::Instant::now();
    let hooked = HookedBackend::new(db.clone());
    let as_db: Arc<dyn StorageBackend> = hooked.clone();

    let stale = find_stale(
        &as_db,
        &game_corpus(&db),
        toy.clone(),
        &[StalePass::Summarize, StalePass::Purpose],
        &EntityFilter::All,
        None,
    )
    .unwrap();
    assert!(
        stale.is_empty(),
        "{:?}",
        stale.iter().map(|e| &e.entity_name).collect::<Vec<_>>()
    );
    let stale_queries = hooked.total();

    let mut counts = [
        ("find_stale", stale_queries),
        ("summarize pass", 0),
        ("purpose pass", 0),
    ];
    for (slot, pass) in [(1, Pass::Summarize), (2, Pass::Purpose)] {
        hooked.reset();
        let llm = Arc::new(DryRunProvider::new());
        IndexPipeline {
            db: as_db.clone(),
            adapter: toy.clone(),
            llm: llm.clone(),
            embedder: None,
        }
        .run(
            &game_corpus(&db),
            IndexOptions {
                passes: vec![pass],
                concurrency: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            llm.call_count(),
            0,
            "nothing changed, nothing is re-derived"
        );
        counts[slot].1 = hooked.total();
    }
    (counts, started.elapsed())
}

#[tokio::test]
async fn a_no_op_rebuild_makes_no_llm_call_and_its_backend_queries_grow_linearly() {
    let (small, _) = noop_queries(20).await;
    let (large, _) = noop_queries(40).await;

    for ((what, n), (_, n2)) in small.iter().zip(large.iter()) {
        eprintln!("backend calls for 20 / 40 functions, {what}: {n} / {n2}");
        // Each function costs at least a query, so the counts are really measured.
        assert!(*n > 20, "{what}: {n}");
        // Doubling the entities may at most double the queries (plus a constant
        // for the per-run setup and a little slack): no quadratic scans.
        assert!(
            *n2 as f64 <= 2.2 * *n as f64 + 50.0,
            "{what}: {n} queries for 20 functions, {n2} for 40"
        );
    }
}

/// The wall-clock twin of the query-count pin above, at sizes where the time
/// is measurable. Slow, so it is skipped by default:
/// `cargo test --release -p callimachus-core --test observed_stability -- --ignored a_no_op_rebuild_takes_time`
#[tokio::test]
#[ignore = "slow: builds 1,000 and 2,000 functions; run with --ignored"]
async fn a_no_op_rebuild_takes_time_that_grows_at_most_linearly() {
    let (small, t1) = noop_queries(1_000).await;
    let (large, t2) = noop_queries(2_000).await;

    for ((what, n), (_, n2)) in small.iter().zip(large.iter()) {
        eprintln!("backend calls for 1000 / 2000 functions, {what}: {n} / {n2}");
        assert!(*n2 as f64 <= 2.2 * *n as f64 + 50.0, "{what}: {n} -> {n2}");
    }
    let ratio = t2.as_secs_f64() / t1.as_secs_f64();
    eprintln!("no-op time for 1000 / 2000 functions: {t1:?} / {t2:?} (x{ratio:.2})");
    // Linear is 2x; a quadratic scan would be 4x. Margin for noise.
    assert!(ratio < 3.0, "{t1:?} for 1000 functions, {t2:?} for 2000");
}

// ── the entered-from line does not depend on frame order ─────────────────────

#[tokio::test]
async fn entering_sites_seen_earlier_by_a_new_run_leave_the_entered_line_and_hash_alone() {
    // F1 is entered from sites in F2, F3 and F4, 12 distinct sites in all (more
    // than the snapshot's entering-edge cap), at late frames.
    let sites: Vec<u64> = vec![
        0x2002, 0x2004, 0x2006, 0x2008, 0x2022, 0x2024, 0x3002, 0x3004, 0x3006, 0x4002, 0x4004,
        0x4012,
    ];
    let mut late = spec("r0").executes_in(1, &[0x1000], 5);
    for (i, &site) in sites.iter().enumerate() {
        late = late.edge(site, 0x1000, 500 + i as u64);
    }
    let lab = Lab::new();
    assert!(lab.record(late).stored);
    let derived = lab.derive().await;
    assert!(derived.calls > 0);
    let (hashes, block) = (lab.hashes(), lab.block(F1));
    assert!(block.contains("- entered from routines:"), "{block}");

    // A new run enters F1 from the same sites, but at earlier frames.
    let mut r2 = spec("r2").executes_in(1, &[0x1000], 5);
    for (i, &site) in sites.iter().enumerate() {
        r2 = r2.edge(site, 0x1000, 1 + i as u64);
    }
    lab.record(r2);

    assert_eq!(lab.block(F1), block);
    assert_eq!(lab.hashes(), hashes);
    assert!(lab.stale().is_empty());
    assert_eq!(lab.derive().await.calls, 0);
}

/// Twelve entering sites of F1: eight in F2 and four in F3. The recorded base run
/// already enters it from F4 at frame 12. A cap of eight sites taken in frame
/// order sees a different set of calling routines when the frame order changes.
const SITES: [u64; 12] = [
    0x2002, 0x2004, 0x2006, 0x2008, 0x200a, 0x200c, 0x200e, 0x2010, 0x3002, 0x3004, 0x3006, 0x3008,
];

#[tokio::test]
async fn entering_the_same_sites_in_reversed_frame_order_leaves_the_entered_line_and_hash_alone() {
    // The first recording meets the sites in order: the first eight by frame
    // are the F4 site and seven of F2's, so F3 is not among them.
    let mut first = spec("r0").executes_in(1, &[0x1000], 5);
    for (i, &site) in SITES.iter().enumerate() {
        first = first.edge(site, 0x1000, 100 + i as u64);
    }
    let lab = Lab::new();
    assert!(lab.record(first).stored);
    assert!(lab.derive().await.calls > 0);
    let (hashes, block) = (lab.hashes(), lab.block(F1));
    assert!(
        block.contains("entered from routines: FUN_00002000 (0x002000), FUN_00003000 (0x003000), FUN_00004000 (0x004000)"),
        "{block}"
    );

    // A new run enters at the same sites in the opposite order: the first
    // eight by frame are now F3's four and four of F2's, so F4 is not among them.
    let mut second = spec("r2").executes_in(1, &[0x1000], 5);
    for (i, &site) in SITES.iter().rev().enumerate() {
        second = second.edge(site, 0x1000, 1 + i as u64);
    }
    lab.record(second);

    assert_eq!(lab.block(F1), block);
    assert_eq!(lab.hashes(), hashes);
    assert!(lab.stale().is_empty());
    assert_eq!(lab.derive().await.calls, 0);
}

// ── interrupts are not calls ─────────────────────────────────────────────────

/// F3 becomes a vector target. Its blocks are one block whose last instruction
/// is 0x300e: an edge from 0x4004 (inside F4's first block) is an interrupt, one
/// from 0x400e (that block's last instruction) is a call.
fn with_vector_f3(lab: &mut Lab) {
    lab.code.functions[2].vector = true;
}

#[tokio::test]
async fn an_interrupt_landing_from_a_new_routine_leaves_the_entered_line_and_hash_alone() {
    let mut lab = Lab::new();
    with_vector_f3(&mut lab);
    // F3 is called from F4 (the last instruction of its first block); the
    // corpus has the static call, so the entering edge counts as one.
    add_edge(
        lab.db.as_ref(),
        "w8",
        &function_id(F4),
        &function_id(F3),
        "calls",
    );
    lab.record(
        spec("r1b")
            .executes_in(1, &[0x3000, 0x4000], 20)
            .edge(0x400e, 0x3000, 21),
    );
    assert!(lab.derive().await.calls > 0);
    let (hashes, block) = (lab.hashes(), lab.block(F3));
    assert!(
        block.contains("- entered from routines: FUN_00004000 (0x004000)"),
        "{block}"
    );

    // A new run interrupts F2 in the middle of a block; the handler is F3.
    lab.record(
        spec("r2")
            .executes_in(1, &[0x3000], 30)
            .edge(0x2004, 0x3000, 31),
    );

    assert_eq!(lab.block(F3), block);
    assert_eq!(lab.hashes(), hashes);
    assert!(lab.stale().is_empty());
    assert_eq!(lab.derive().await.calls, 0);
}

#[tokio::test]
async fn a_routine_entered_only_by_interrupt_says_so_and_a_further_interrupt_changes_nothing() {
    let mut lab = Lab::new();
    with_vector_f3(&mut lab);
    lab.record(
        spec("r1b")
            .executes_in(1, &[0x3000], 20)
            .edge(0x2004, 0x3000, 21),
    );
    assert!(lab.derive().await.calls > 0);
    let (hashes, block) = (lab.hashes(), lab.block(F3));
    assert!(block.contains("- entered by interrupt"), "{block}");
    assert!(!block.contains("entered from routines"), "{block}");

    // Another run interrupts F4 mid-block, landing in the same handler.
    lab.record(
        spec("r2")
            .executes_in(1, &[0x3000], 30)
            .edge(0x4004, 0x3000, 31),
    );

    assert_eq!(lab.block(F3), block);
    assert_eq!(lab.hashes(), hashes);
    assert!(lab.stale().is_empty());
}

#[tokio::test]
async fn an_edge_into_a_routine_that_is_not_a_vector_target_is_a_call_wherever_it_starts() {
    let lab = Lab::new();
    lab.record(
        spec("r1b")
            .executes_in(1, &[0x3000], 20)
            .edge(0x2004, 0x3000, 21),
    );
    let block = lab.block(F3);
    assert!(
        block.contains("- entered from routines: FUN_00002000 (0x002000)"),
        "{block}"
    );
    assert!(!block.contains("entered by interrupt"), "{block}");
}
