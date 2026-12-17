//! End-to-end knowledge-base coverage over a synthetic `toy16` bundle: index
//! the bundle, import facts, register evidence runs, build, read the report
//! and query it. Fictional platform, fictional addresses, no LLM involved.

#[path = "../../../callimachus-core/tests/common/kb_runs.rs"]
mod kb_runs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use callimachus_adapter_binexport::{BinExportAdapter, code_map, merge_platform_config};
use callimachus_core::QueryService;
use callimachus_core::corrections::CorrectionsEngine;
use callimachus_core::corrections::fact_import::import;
use callimachus_core::indexing::{IndexOptions, IndexPipeline};
use callimachus_core::kb::build::{self, BuildOutcome};
use callimachus_core::kb::report::{self, ExpandOptions};
use callimachus_core::query::{CodeByStateInput, CorpusOverviewInput, CoverageInput, EntityInput};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Corpus, Pass, ToolResult};
use callimachus_llm::DryRunProvider;
use kb_runs::RunSpec;
use serde_json::{Value, json};

const CORP: &str = "toy";
/// The cartridge hash the bundle manifest names.
const CART: &str = "def456";

// ── Bundle ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Parts {
    blocks: bool,
    fill: bool,
    size: bool,
}

const ALL: Parts = Parts {
    blocks: true,
    fill: true,
    size: true,
};

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{r}\n")).collect()
}

/// Function `0x001000` "weapon" (four blocks, range 0x1000-0x1023) and
/// `0x002000` "helper" (one block, 0x2000-0x200f).
fn write_bundle(root: &Path, parts: Parts) {
    let mut cartridge = json!({"sha256": CART});
    if parts.size {
        cartridge["size"] = json!(16384);
    }
    write(
        root,
        "manifest.json",
        &json!({
            "format": 1, "kind": "binary-export",
            "platform": {"id": "toy16", "profile_sha256": "abc123", "cpu": "toycpu", "address_bits": 24},
            "cartridge": cartridge,
            "tools": {"decompiler": "d", "exporter": "e"}, "rounds": 1,
            "counts": {"functions": 2, "decompile_failed": 1, "tables": 0, "ports": 0, "ram": 1}
        })
        .to_string(),
    );
    write(
        root,
        "functions.jsonl",
        &jsonl(&[
            json!({"address":"0x001000","name":"weapon","size":36,"c":"c/00001000.c","asm":"asm/00001000.s",
                   "decompile_ok":true,"discovered_by":["analysis"],"ranges":[["0x001000","0x001023"]]}),
            json!({"address":"0x002000","name":"helper","size":16,"c":null,"asm":"asm/00002000.s",
                   "decompile_ok":false,"discovered_by":["vector"]}),
        ]),
    );
    write(
        root,
        "c/00001000.c",
        "// weapon decompiled\nvoid weapon(void)\n{\n  RAM_ff0010 = 1;\n  return;\n}\n",
    );
    write(
        root,
        "asm/00001000.s",
        "001000\t4e71\tnop\n001002\t13fc\tmove.b #1,$ff0010\n001006\t4e75\trts\n",
    );
    write(root, "asm/00002000.s", "002000\t4e75\trts\n");
    write(
        root,
        "ram.jsonl",
        &json!({"address":"0xff0010","name":"RAM_ff0010","readers":[],"writers":["0x001000"]})
            .to_string(),
    );
    if parts.blocks {
        write(
            root,
            "blocks.jsonl",
            &jsonl(&[
                json!({"function":"0x001000","start":"0x001000","last":"0x001008","end":"0x001009","instructions":3,"succ":["0x00100a","0x001014"],"indirect":false}),
                json!({"function":"0x001000","start":"0x00100a","last":"0x001012","end":"0x001013","instructions":3,"succ":["0x001020"],"indirect":false}),
                json!({"function":"0x001000","start":"0x001014","last":"0x00101c","end":"0x00101f","instructions":3,"succ":["0x001020"],"indirect":false}),
                json!({"function":"0x001000","start":"0x001020","last":"0x001022","end":"0x001023","instructions":2,"succ":[],"indirect":false}),
                json!({"function":"0x002000","start":"0x002000","last":"0x00200e","end":"0x00200f","instructions":2,"succ":[],"indirect":false}),
            ]),
        );
    }
    if parts.fill {
        write(
            root,
            "fill.jsonl",
            &jsonl(&[json!({"start":"0x001800","end":"0x0018ff","byte":"0xff"})]),
        );
    }
}

fn write_facts(dir: &Path) -> PathBuf {
    let p = dir.join("facts.json");
    let facts = json!({"format": 1, "facts": [
        {"id": "routine.weapon", "kind": "routine", "topic": "weapons", "summary": "Fires the weapon",
         "data": {"space": "rom", "address": "0x001000", "role": "fires"},
         "confidence": "confirmed", "evidence": ["test"]},
        {"id": "var.flow", "kind": "variable", "topic": "flow", "summary": "Game flow",
         "data": {"space": "wram", "address": "0xff0010"},
         "confidence": "confirmed", "evidence": ["test"]},
    ]});
    std::fs::write(&p, facts.to_string()).unwrap();
    p
}

fn kb_config(dir: &Path, name: &str) -> (PathBuf, Vec<u8>) {
    let bytes = json!({"format": 1,
        "player_facing_topics": ["weapons"],
        "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}]
    })
    .to_string()
    .into_bytes();
    let p = dir.join(name);
    std::fs::write(&p, &bytes).unwrap();
    (p, bytes)
}

/// R1 reaches B0, B1 and B3 of `weapon` while the game flow is 4 ("play").
fn run_one(dir: &Path) -> PathBuf {
    RunSpec::new("r1", CART)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
        .executes_in(1, &[0x1000, 0x100a, 0x1020], 100)
        .write(dir)
}

/// R2 reaches B2.
fn run_two(dir: &Path) -> PathBuf {
    RunSpec::new("r2", CART)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 4}))
        .executes_in(0, &[0x1014], 30)
        .write(dir)
}

/// An indexed corpus (chunk + structure passes, no LLM) with the platform
/// config merged and the facts imported.
async fn corpus(bundle: &Path, scratch: &Path, with_facts: bool) -> Arc<SqliteBackend> {
    let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
    let c = Corpus::new(
        CORP.into(),
        "Toy".into(),
        "binary-export".into(),
        bundle.to_str().unwrap().into(),
    );
    db.corpus_insert(&c).unwrap();
    let mut cfg = json!({});
    merge_platform_config(&mut cfg, bundle).unwrap();
    db.corpus_set_config(CORP, &cfg).unwrap();
    let pipeline = IndexPipeline {
        db: db.clone(),
        adapter: Arc::new(BinExportAdapter::new()),
        llm: Arc::new(DryRunProvider::new()),
        embedder: None,
    };
    pipeline
        .run(
            &db.corpus_require(CORP).unwrap(),
            IndexOptions {
                passes: vec![Pass::Chunk, Pass::Structure],
                ..IndexOptions::default()
            },
        )
        .await
        .unwrap();
    if with_facts {
        import(db.as_ref(), CORP, &[write_facts(scratch)], false).unwrap();
    }
    db
}

fn build_now(db: &SqliteBackend, bundle: &Path, config: &[u8]) -> BuildOutcome {
    let map = code_map(bundle).unwrap();
    build::build(db, CORP, &map, config, "kb.json").unwrap_or_else(|e| panic!("{e}"))
}

fn register(db: &SqliteBackend, dir: &Path) {
    build::register_run(db, CORP, dir).unwrap();
}

fn ok<T: std::fmt::Debug>(r: ToolResult<T>) -> T {
    match r {
        ToolResult::Ok(s) => s.data,
        other => panic!("expected ok result, got {other:?}"),
    }
}

fn query(db: &Arc<SqliteBackend>) -> QueryService {
    let engine = CorrectionsEngine::load(db.as_ref(), CORP).unwrap();
    QueryService::with_corrections(db.clone(), engine)
}

fn player_facing() -> ExpandOptions {
    ExpandOptions {
        player_facing: true,
        ..Default::default()
    }
}

// ── Phase one: the unreached tail of a player-facing routine ─────────────────

#[tokio::test]
async fn an_unexecuted_block_of_a_player_facing_routine_is_listed_until_a_run_reaches_it() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let r1 = run_one(scratch.path());
    register(&db, &r1);

    let first = build_now(&db, bundle.path(), &config);
    assert!(first.stored);

    // The report lists the unreached tail under its routine.
    let text = report::report_text(&first.snapshot, None, None);
    assert!(text.contains("player-facing static-only blocks"), "{text}");
    let line = text
        .lines()
        .find(|l| l.contains("0x001014-0x00101f"))
        .unwrap_or_else(|| panic!("the block is not listed:\n{text}"));
    assert!(
        line.contains("0x001000"),
        "listed under its routine: {line}"
    );

    // So does the player-facing expansion.
    let list = report::expand(&first.snapshot, "blocks.static-only", &player_facing()).unwrap();
    assert_eq!(list["total"], 1, "{list}");
    assert_eq!(list["items"][0]["start"], "0x001014");
    assert_eq!(list["items"][0]["end"], "0x00101f");
    assert_eq!(list["items"][0]["function"], "0x001000");

    // The routine is player-facing by fact, and reached.
    let routine = first.snapshot.routine_at(0x1000).unwrap();
    assert!(routine.player_facing);
    assert!(routine.reached);
    // It writes the game-flow variable, which gives it that topic by edge too,
    // but the fact-anchored topic is reported as "by fact".
    assert!(
        routine
            .topics
            .iter()
            .any(|t| t.topic == "weapons" && t.basis == "fact"),
        "{:?}",
        routine.topics
    );
    // The untouched helper is static-only and has no usable C.
    let helper = first.snapshot.routine_at(0x2000).unwrap();
    assert!(!helper.reached && !helper.has_c);

    // A second run reaches the missing block.
    let r2 = run_two(scratch.path());
    register(&db, &r2);
    let second = build_now(&db, bundle.path(), &config);
    assert!(second.stored);
    let prev = second
        .previous
        .as_ref()
        .expect("compared with the first build");

    let list = report::expand(&second.snapshot, "blocks.static-only", &player_facing()).unwrap();
    assert_eq!(list["total"], 0, "{list}");
    let text = report::report_text(&second.snapshot, Some(prev), None);
    assert!(!text.contains("0x001014-0x00101f"), "{text}");
    assert_eq!(
        report::diff_line(&second.snapshot, Some(prev)),
        "changed: routines 0, blocks 1, hidden 0, claims 0"
    );
}

#[tokio::test]
async fn rebuilding_with_nothing_new_stores_nothing_and_changes_nothing() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    register(&db, &run_one(scratch.path()));

    let a = build_now(&db, bundle.path(), &config);
    let b = build_now(&db, bundle.path(), &config);
    assert!(a.stored);
    assert!(!b.stored, "an identical rebuild is not stored again");
    assert_eq!(
        report::diff_line(&b.snapshot, b.previous.as_ref()),
        "changed: routines 0, blocks 0, hidden 0, claims 0"
    );
}

#[tokio::test]
async fn the_image_bytes_are_classified_from_blocks_and_fill() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let s = build_now(&db, bundle.path(), &config).snapshot;

    let c = &s.bytes.counts;
    assert_eq!(s.bytes.size, Some(16384));
    assert_eq!(c["code"], 36 + 16, "blocks of weapon and helper");
    assert_eq!(c["fill"], 256);
    assert_eq!(c["unreached"], 0);
    assert_eq!(c["unclassified"], 16384 - 52 - 256);
}

// ── Determinism ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn two_builds_of_the_same_inputs_are_byte_identical() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let r1 = run_one(scratch.path());
    let r2 = run_two(scratch.path());

    let db_a = corpus(bundle.path(), scratch.path(), true).await;
    register(&db_a, &r1);
    register(&db_a, &r2);
    let a = build_now(&db_a, bundle.path(), &config).snapshot;

    // A fresh database, runs registered in the opposite order.
    let db_b = corpus(bundle.path(), scratch.path(), true).await;
    register(&db_b, &r2);
    register(&db_b, &r1);
    let b = build_now(&db_b, bundle.path(), &config).snapshot;

    assert_eq!(a.input_digest, b.input_digest);
    assert_eq!(
        report::report_text(&a, None, None),
        report::report_text(&b, None, None)
    );
    assert_eq!(
        report::report_json(&a, None, None).to_string(),
        report::report_json(&b, None, None).to_string()
    );
    assert_eq!(
        serde_json::to_string(&a).unwrap(),
        serde_json::to_string(&b).unwrap()
    );
}

#[tokio::test]
async fn a_different_run_set_gives_a_different_digest() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let db = corpus(bundle.path(), scratch.path(), true).await;
    register(&db, &run_one(scratch.path()));
    let a = build_now(&db, bundle.path(), &config).snapshot;
    register(&db, &run_two(scratch.path()));
    let b = build_now(&db, bundle.path(), &config).snapshot;
    assert_ne!(a.input_digest, b.input_digest);
}

#[tokio::test]
async fn building_needs_no_llm_provider() {
    // The index above uses a dry-run provider only for the indexing passes;
    // the build itself takes no provider at all and still produces a report.
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let s = build_now(&db, bundle.path(), &config).snapshot;
    assert!(!report::report_text(&s, None, None).is_empty());
}

// ── Unresolvable runs ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_tampered_run_is_listed_as_unresolved_and_contributes_nothing() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let r1 = run_one(scratch.path());
    register(&db, &r1);
    let r2 = run_two(scratch.path());
    register(&db, &r2);
    // Alter a byte of the second run after registering it.
    let cov = r2.join("coverage.jsonl");
    let text = std::fs::read_to_string(&cov)
        .unwrap()
        .replace("\"first\":30", "\"first\":31");
    std::fs::write(&cov, text).unwrap();

    let s = build_now(&db, bundle.path(), &config).snapshot;
    let text = report::report_text(&s, None, None);
    assert!(
        text.contains("unresolved runs: r2: hash mismatch: coverage.jsonl"),
        "{text}"
    );
    // r2's block stays static-only.
    let list = report::expand(&s, "blocks.static-only", &player_facing()).unwrap();
    assert_eq!(list["total"], 1);
}

#[tokio::test]
async fn a_run_for_another_program_is_unresolved() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    let other = RunSpec::new("r7", "0123abcd")
        .executes(&[0x1014], 5)
        .write(scratch.path());
    register(&db, &other);
    let s = build_now(&db, bundle.path(), &config).snapshot;
    assert!(report::report_text(&s, None, None).contains("unresolved runs: r7: cartridge differs"));
    assert!(!s.routine_at(0x1000).unwrap().reached);
}

// ── Older bundles ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_bundle_without_blocks_fill_or_size_still_indexes_and_builds() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(
        bundle.path(),
        Parts {
            blocks: false,
            fill: false,
            size: false,
        },
    );
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    register(&db, &run_one(scratch.path()));

    let s = build_now(&db, bundle.path(), &config).snapshot;
    let text = report::report_text(&s, None, None);
    assert!(text.contains("blocks: not in bundle"), "{text}");
    assert!(text.contains("ROM size unknown"), "{text}");
    // Each routine stands in as one block; weapon's entry executed.
    assert!(s.routine_at(0x1000).unwrap().reached);
    assert!(!s.routine_at(0x2000).unwrap().reached);
    assert_eq!(s.bytes.size, None);
}

#[tokio::test]
async fn the_platform_config_carries_the_manifest_counts() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let mut cfg = json!({"cpu_spaces": ["rom"]});
    merge_platform_config(&mut cfg, bundle.path()).unwrap();
    assert_eq!(cfg["counts"]["functions"], 2);
    assert_eq!(cfg["counts"]["decompile_failed"], 1);
    assert_eq!(cfg["counts"]["ram"], 1);
    assert_eq!(cfg["cartridge_sha256"], CART);
    assert_eq!(
        cfg["cpu_spaces"],
        json!(["rom"]),
        "other keys are left alone"
    );
}

#[test]
fn the_code_map_reads_blocks_functions_fill_and_size() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let map = code_map(bundle.path()).unwrap();
    assert_eq!(map.program_size, Some(16384));
    assert_eq!(map.functions.len(), 2);
    let weapon = &map.functions[0];
    assert_eq!((weapon.address, weapon.name.as_str()), (0x1000, "weapon"));
    assert_eq!(weapon.ranges, vec![(0x1000, 0x1023)]);
    assert!(weapon.has_c);
    let helper = &map.functions[1];
    assert!(!helper.has_c);
    assert_eq!(helper.ranges, vec![(0x2000, 0x2000 + 15)], "from its size");
    let blocks = map.blocks.as_ref().expect("blocks present");
    assert_eq!(blocks.len(), 5);
    assert_eq!(blocks[0].succ, vec![0x100a, 0x1014]);
    assert_eq!(map.fill.len(), 1);
    assert_eq!(
        (map.fill[0].start, map.fill[0].end, map.fill[0].byte),
        (0x1800, 0x18ff, 0xff)
    );
}

#[test]
fn the_code_map_of_an_older_bundle_has_no_blocks_fill_or_size() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(
        bundle.path(),
        Parts {
            blocks: false,
            fill: false,
            size: false,
        },
    );
    let map = code_map(bundle.path()).unwrap();
    assert!(map.blocks.is_none());
    assert!(map.fill.is_empty());
    assert_eq!(map.program_size, None);
}

#[test]
fn the_code_map_digest_changes_when_the_bundle_changes() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let a = code_map(bundle.path()).unwrap().source_digest;
    assert_eq!(a, code_map(bundle.path()).unwrap().source_digest);
    write(
        bundle.path(),
        "fill.jsonl",
        &jsonl(&[json!({"start":"0x001800","end":"0x0018fe","byte":"0xff"})]),
    );
    assert_ne!(a, code_map(bundle.path()).unwrap().source_digest);
}

#[test]
fn a_fill_byte_over_255_is_refused_with_a_clear_message() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    write(
        bundle.path(),
        "fill.jsonl",
        &jsonl(&[json!({"start":"0x001800","end":"0x0018ff","byte":"0x1ff"})]),
    );
    let err = format!("{:#}", code_map(bundle.path()).unwrap_err());
    assert!(err.contains("fill"), "{err}");
    assert!(err.contains("0x1ff") || err.contains("255"), "{err}");
}

#[test]
fn a_block_that_ends_before_it_starts_is_refused_with_a_clear_message() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    write(
        bundle.path(),
        "blocks.jsonl",
        &jsonl(&[
            json!({"function":"0x001000","start":"0x001010","last":"0x001010","end":"0x001008","instructions":1,"succ":[],"indirect":false}),
        ]),
    );
    let err = format!("{:#}", code_map(bundle.path()).unwrap_err());
    assert!(err.contains("blocks"), "{err}");
    assert!(err.contains("before it starts"), "{err}");
}

#[test]
fn a_fill_run_that_ends_before_it_starts_is_refused_with_a_clear_message() {
    let bundle = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    write(
        bundle.path(),
        "fill.jsonl",
        &jsonl(&[json!({"start":"0x0018ff","end":"0x001800","byte":"0xff"})]),
    );
    let err = format!("{:#}", code_map(bundle.path()).unwrap_err());
    assert!(err.contains("before it starts"), "{err}");
}

// ── Query surface ────────────────────────────────────────────────────────────

async fn built() -> (tempfile::TempDir, tempfile::TempDir, Arc<SqliteBackend>) {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    register(&db, &run_one(scratch.path()));
    build_now(&db, bundle.path(), &config);
    (bundle, scratch, db)
}

#[tokio::test]
async fn the_coverage_tool_returns_a_headline_with_expansion_keys() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let v = ok(q.coverage(CoverageInput {
        corpus_id: CORP.into(),
        ..Default::default()
    }));
    assert_eq!(v["routines"]["reached"]["expand"], "routines.reached");
    assert_eq!(v["routines"]["reached"]["count"], 1);
    assert_eq!(v["routines"]["known"], 2);
    assert_eq!(v["blocks"]["static_only"]["expand"], "blocks.static-only");
}

#[tokio::test]
async fn the_coverage_tool_returns_one_expansion_when_asked() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let v = ok(q.coverage(CoverageInput {
        corpus_id: CORP.into(),
        expand: Some("blocks.static-only".into()),
        player_facing: Some(true),
        ..Default::default()
    }));
    assert_eq!(v["key"], "blocks.static-only");
    assert_eq!(v["total"], 1);
    assert_eq!(v["items"][0]["start"], "0x001014");

    let limited = ok(q.coverage(CoverageInput {
        corpus_id: CORP.into(),
        expand: Some("blocks.static-only".into()),
        limit: Some(1),
        ..Default::default()
    }));
    assert_eq!(limited["shown"], 1);
    assert!(limited["total"].as_u64().unwrap() > 1);
}

#[tokio::test]
async fn the_coverage_tool_refuses_an_unknown_expansion_and_a_corpus_without_a_build() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let bad = q.coverage(CoverageInput {
        corpus_id: CORP.into(),
        expand: Some("routines.sideways".into()),
        ..Default::default()
    });
    assert!(matches!(bad, ToolResult::Err(_)), "{bad:?}");

    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let fresh = corpus(bundle.path(), scratch.path(), true).await;
    let none = query(&fresh).coverage(CoverageInput {
        corpus_id: CORP.into(),
        ..Default::default()
    });
    assert!(matches!(none, ToolResult::Err(_)), "{none:?}");
}

fn routine_names(v: &Value) -> Vec<String> {
    v["routines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn code_by_state_lists_what_ran_in_a_named_state() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let v = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!("play"),
        topic: None,
        touches: None,
        limit: None,
    }));
    assert_eq!(routine_names(&v), vec!["weapon"]);
    let blocks: Vec<&str> = v["routines"][0]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["start"].as_str().unwrap())
        .collect();
    assert_eq!(blocks, vec!["0x001000", "0x00100a", "0x001020"]);
    assert!(v["unevaluable"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn code_by_state_accepts_an_inline_condition() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let play = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!({"var": "var.flow", "eq": 4}),
        topic: None,
        touches: None,
        limit: None,
    }));
    assert_eq!(routine_names(&play), vec!["weapon"]);
    // Flow 2 was never observed with any code executing.
    let idle = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!({"var": "var.flow", "eq": 2}),
        topic: None,
        touches: None,
        limit: None,
    }));
    assert!(routine_names(&idle).is_empty());
}

#[tokio::test]
async fn code_by_state_refuses_an_unknown_state_name_and_an_unknown_variable() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let r = q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!("nonesuch"),
        topic: None,
        touches: None,
        limit: None,
    });
    assert!(matches!(r, ToolResult::Err(_)), "{r:?}");
    let r = q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!({"var": "var.ghost", "eq": 1}),
        topic: None,
        touches: None,
        limit: None,
    });
    assert!(matches!(r, ToolResult::Err(_)), "{r:?}");
}

#[tokio::test]
async fn touches_lists_routines_never_observed_in_the_state_separately() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    // `weapon` writes RAM_ff0010; `helper` does not touch it.
    let v = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!("play"),
        topic: None,
        touches: Some("RAM_ff0010".into()),
        limit: None,
    }));
    assert_eq!(routine_names(&v), vec!["weapon"]);
    assert!(v["not_observed"].as_array().unwrap().is_empty());

    // Observed in `play` is only block 0, 1 and 3; ask for a state no run
    // watched in, so the touching routine is known but not observed.
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db2 = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    // A run that executes only `helper`, in `play`.
    let helper_only = RunSpec::new("r3", CART)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 4}))
        .executes_in(0, &[0x2000], 9)
        .write(scratch.path());
    register(&db2, &helper_only);
    build_now(&db2, bundle.path(), &config);
    let v = ok(query(&db2).code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!("play"),
        topic: None,
        touches: Some("RAM_ff0010".into()),
        limit: None,
    }));
    assert!(routine_names(&v).is_empty(), "{v}");
    let missing: Vec<&str> = v["not_observed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(missing, vec!["weapon"], "{v}");
}

#[tokio::test]
async fn a_run_that_cannot_evaluate_the_state_is_listed_with_its_reason() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), true).await;
    let (_, config) = kb_config(scratch.path(), "kb.json");
    register(&db, &run_one(scratch.path()));
    // r5 watches nothing, so it cannot say whether the flow was 4.
    let blind = RunSpec::new("r5", CART)
        .executes(&[0x2000], 9)
        .write(scratch.path());
    register(&db, &blind);
    build_now(&db, bundle.path(), &config);

    let q = query(&db);
    let v = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!("play"),
        topic: None,
        touches: None,
        limit: None,
    }));
    let un = v["unevaluable"].as_array().unwrap();
    assert_eq!(un.len(), 1, "{v}");
    assert_eq!(un[0]["run"], "r5");
    assert!(!un[0]["reason"].as_str().unwrap().is_empty());
    assert_eq!(
        routine_names(&v),
        vec!["weapon"],
        "r5 adds nothing to `play`"
    );

    // The inline form reports the same blindness.
    let inline = ok(q.code_by_state(CodeByStateInput {
        corpus_id: CORP.into(),
        state: json!({"var": "var.flow", "eq": 4}),
        topic: None,
        touches: None,
        limit: None,
    }));
    assert_eq!(inline["unevaluable"][0]["run"], "r5");
}

#[tokio::test]
async fn a_function_entity_carries_its_coverage() {
    let (_b, _s, db) = built().await;
    let q = query(&db);
    let e = ok(q.entity(EntityInput {
        corpus_id: CORP.into(),
        name_or_id: "weapon".into(),
        kind: None,
    }));
    let cov = e.coverage.as_ref().expect("function entity has coverage");
    assert_eq!(cov["status"], "reached");
    let blocks = cov["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    let status_of = |start: &str| {
        blocks
            .iter()
            .find(|b| b["start"] == start)
            .map(|b| b["status"].as_str().unwrap().to_string())
    };
    assert_eq!(status_of("0x001000").as_deref(), Some("reached"));
    assert_eq!(status_of("0x001014").as_deref(), Some("static-only"));

    let helper = ok(q.entity(EntityInput {
        corpus_id: CORP.into(),
        name_or_id: "helper".into(),
        kind: None,
    }));
    assert_eq!(helper.coverage.as_ref().unwrap()["status"], "static-only");
}

#[tokio::test]
async fn an_entity_of_another_kind_or_before_any_build_has_no_coverage() {
    let (_b, _s, db) = built().await;
    let ram = ok(query(&db).entity(EntityInput {
        corpus_id: CORP.into(),
        name_or_id: "RAM_ff0010".into(),
        kind: None,
    }));
    assert!(ram.coverage.is_none());

    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let fresh = corpus(bundle.path(), scratch.path(), true).await;
    let weapon = ok(query(&fresh).entity(EntityInput {
        corpus_id: CORP.into(),
        name_or_id: "weapon".into(),
        kind: None,
    }));
    assert!(weapon.coverage.is_none());
}

#[tokio::test]
async fn the_corpus_overview_reports_routine_counts_from_the_manifest() {
    let bundle = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write_bundle(bundle.path(), ALL);
    let db = corpus(bundle.path(), scratch.path(), false).await;
    let o = ok(query(&db).corpus_overview(CorpusOverviewInput {
        corpus_id: CORP.into(),
    }));
    assert_eq!(o.routines, Some(2));
    assert_eq!(o.routines_without_c, Some(1));
}

#[tokio::test]
async fn the_corpus_overview_omits_routine_counts_when_the_config_has_none() {
    let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
    db.corpus_insert(&Corpus::new(
        CORP.into(),
        "Toy".into(),
        "binary-export".into(),
        "/nonexistent".into(),
    ))
    .unwrap();
    let o = ok(query(&db).corpus_overview(CorpusOverviewInput {
        corpus_id: CORP.into(),
    }));
    assert_eq!(o.routines, None);
    assert_eq!(o.routines_without_c, None);
}

#[tokio::test]
async fn code_by_state_with_an_inline_condition_uses_the_variables_of_the_build() {
    let (_b, scratch, db) = built().await;
    let ask = |db: &Arc<SqliteBackend>| {
        let q = query(db);
        let v = ok(q.code_by_state(CodeByStateInput {
            corpus_id: CORP.into(),
            state: json!({"var": "var.flow", "eq": 4}),
            topic: None,
            touches: None,
            limit: None,
        }));
        routine_names(&v)
    };
    assert_eq!(ask(&db), vec!["weapon"]);

    // Move the variable in the live facts: the build still says where it was.
    let moved = scratch.path().join("moved.json");
    std::fs::write(
        &moved,
        json!({"format": 1, "facts": [
            {"id": "routine.weapon", "kind": "routine", "topic": "weapons", "summary": "Fires the weapon",
             "data": {"space": "rom", "address": "0x001000", "role": "fires"},
             "confidence": "confirmed", "evidence": ["test"]},
            {"id": "var.flow", "kind": "variable", "topic": "flow", "summary": "Game flow",
             "data": {"space": "wram", "address": "0xff0040"},
             "confidence": "confirmed", "evidence": ["test"]},
        ]})
        .to_string(),
    )
    .unwrap();
    import(db.as_ref(), CORP, &[moved], false).unwrap();
    assert_eq!(ask(&db), vec!["weapon"], "moved variable");

    // Retract it: the stored build is still answerable.
    let only_routine = scratch.path().join("only_routine.json");
    std::fs::write(
        &only_routine,
        json!({"format": 1, "facts": [
            {"id": "routine.weapon", "kind": "routine", "topic": "weapons", "summary": "Fires the weapon",
             "data": {"space": "rom", "address": "0x001000", "role": "fires"},
             "confidence": "confirmed", "evidence": ["test"]},
        ]})
        .to_string(),
    )
    .unwrap();
    import(db.as_ref(), CORP, &[only_routine], true).unwrap();
    assert_eq!(ask(&db), vec!["weapon"], "retracted variable");
}
