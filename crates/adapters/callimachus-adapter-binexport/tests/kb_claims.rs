//! End-to-end knowledge base, part two: claims files, reasons, statuses and
//! the query surface over a synthetic `toy16` bundle (job 1's fixture: the
//! `weapon` routine at 0x001000 whose block B2 0x1014-0x101f is reached only
//! by run R2). Fictional platform, fictional addresses, no LLM involved.
//!
//! The claims and reasons files sit next to the config file, in a folder
//! other than the working directory, so they must resolve relative to it.

#[path = "../../../callimachus-core/tests/common/kb_runs.rs"]
mod kb_runs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use callimachus_adapter_binexport::{BinExportAdapter, code_map, merge_platform_config};
use callimachus_core::QueryService;
use callimachus_core::corrections::CorrectionsEngine;
use callimachus_core::corrections::fact_import::import;
use callimachus_core::indexing::{IndexOptions, IndexPipeline};
use callimachus_core::kb::build::{self, BuildOptions, BuildOutcome};
use callimachus_core::kb::report::{self, ExpandOptions};
use callimachus_core::kb::snapshot::{ClaimEntry, Effect, Status};
use callimachus_core::query::{
    CodeByStateInput, EntityEdgesInput, EntityInput, ExplainComponentInput, FactQueryInput,
    ListFactsInput,
};
use callimachus_core::storage::kb_store::KbRunCacheRow;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{
    Corpus, EntityPurpose, Pass, Summary, SummaryTargetKind, ToolResult,
};
use callimachus_llm::DryRunProvider;
use kb_runs::RunSpec;
use serde_json::{Value, json};

const CORP: &str = "toy";
/// The cartridge hash the bundle manifest names.
const CART: &str = "def456";

// ── Bundle (job 1's fixture) ─────────────────────────────────────────────────

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{r}\n")).collect()
}

/// `weapon` 0x001000 (blocks B0 0x1000, B1 0x100a, B2 0x1014, B3 0x1020) and
/// `helper` 0x002000. `weapon` writes RAM_ff0010; with `helper_writes`,
/// `helper` writes it too (but never runs).
fn write_bundle(root: &Path, helper_writes: bool) {
    write(
        root,
        "manifest.json",
        &json!({
            "format": 1, "kind": "binary-export",
            "platform": {"id": "toy16", "profile_sha256": "abc123", "cpu": "toycpu", "address_bits": 24},
            "cartridge": {"sha256": CART, "size": 16384},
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
    let writers: Vec<&str> = if helper_writes {
        vec!["0x001000", "0x002000"]
    } else {
        vec!["0x001000"]
    };
    write(
        root,
        "ram.jsonl",
        &json!({"address":"0xff0010","name":"RAM_ff0010","readers":[],"writers":writers})
            .to_string(),
    );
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
    write(
        root,
        "fill.jsonl",
        &jsonl(&[json!({"start":"0x001800","end":"0x0018ff","byte":"0xff"})]),
    );
}

fn routine_fact() -> Value {
    json!({"id": "routine.weapon", "kind": "routine", "topic": "weapons", "summary": "Fires the weapon",
           "data": {"space": "rom", "address": "0x001000", "role": "fires"},
           "confidence": "confirmed", "evidence": ["test"]})
}

fn flow_fact() -> Value {
    json!({"id": "var.flow", "kind": "variable", "topic": "flow", "summary": "Game flow",
           "data": {"space": "wram", "address": "0xff0010", "size": 1},
           "confidence": "confirmed", "evidence": ["test"]})
}

// ── Runs ─────────────────────────────────────────────────────────────────────

/// R1 reaches B0, B1 and B3 of `weapon` while the flow is 4 ("play"); the
/// flow goes 2 -> 4 at frame 50.
fn r1() -> RunSpec {
    let mut spec = RunSpec::new("r1", CART)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 2}))
        .state(1, json!({"flow": 4}))
        .executes_in(1, &[0x1000, 0x100a, 0x1020], 100);
    spec.timeline = vec![
        json!({"first": 1, "last": 49, "state": 0, "values": {"flow": 2}}),
        json!({"first": 50, "last": 600, "state": 1, "values": {"flow": 4}}),
    ];
    spec
}

/// R2 reaches B2 (frames 30-32) in play.
fn r2() -> RunSpec {
    let mut spec = RunSpec::new("r2", CART)
        .watching("flow", Some(0xff_0010), true)
        .state(0, json!({"flow": 4}))
        .executes_in(0, &[0x1014], 30);
    spec.timeline = vec![json!({"first": 1, "last": 600, "state": 0, "values": {"flow": 4}})];
    spec
}

// ── Fixture ──────────────────────────────────────────────────────────────────

struct Fx {
    bundle: tempfile::TempDir,
    scratch: tempfile::TempDir,
    db: Arc<SqliteBackend>,
}

async fn indexed(bundle: &Path) -> Arc<SqliteBackend> {
    let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
    db.corpus_insert(&Corpus::new(
        CORP.into(),
        "Toy".into(),
        "binary-export".into(),
        bundle.to_str().unwrap().into(),
    ))
    .unwrap();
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
    db
}

impl Fx {
    async fn new() -> Fx {
        Fx::with(false, vec![routine_fact(), flow_fact()]).await
    }

    async fn with(helper_writes: bool, facts: Vec<Value>) -> Fx {
        let bundle = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        write_bundle(bundle.path(), helper_writes);
        let db = indexed(bundle.path()).await;
        let fx = Fx {
            bundle,
            scratch,
            db,
        };
        fx.import_facts(facts);
        fx.write_kb(None, None);
        fx
    }

    fn import_facts(&self, facts: Vec<Value>) {
        let p = self.scratch.path().join("facts.json");
        std::fs::write(&p, json!({"format": 1, "facts": facts}).to_string()).unwrap();
        import(self.db.as_ref(), CORP, &[p], true).unwrap();
    }

    /// The folder holding the config, claims and reasons files.
    fn kb_dir(&self) -> PathBuf {
        let d = self.scratch.path().join("kb");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn config_path(&self) -> PathBuf {
        self.kb_dir().join("kb.json")
    }

    /// Write the config, naming `claims.json` / `reasons.json` when given.
    fn write_kb(&self, claims: Option<Value>, reasons: Option<Value>) {
        let mut cfg = json!({"format": 1,
            "player_facing_topics": ["weapons"],
            "states": [{"name": "play", "when": {"var": "var.flow", "eq": 4}}]});
        if let Some(c) = claims {
            std::fs::write(self.kb_dir().join("claims.json"), c.to_string()).unwrap();
            cfg["claims"] = json!(["claims.json"]);
        }
        if let Some(r) = reasons {
            std::fs::write(self.kb_dir().join("reasons.json"), r.to_string()).unwrap();
            cfg["reasons"] = json!("reasons.json");
        }
        std::fs::write(self.config_path(), cfg.to_string()).unwrap();
    }

    fn try_build(&self) -> Result<BuildOutcome, String> {
        let map = code_map(self.bundle.path()).unwrap();
        let path = self.config_path();
        let bytes = std::fs::read(&path).unwrap();
        build::build(self.db.as_ref(), CORP, &map, &bytes, path.to_str().unwrap())
            .map_err(|e| e.to_string())
    }

    fn build(&self) -> BuildOutcome {
        self.try_build().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Write a run folder under `<scratch>/runs` and register it.
    fn register(&self, spec: &RunSpec) -> PathBuf {
        let dir = spec.write(&self.scratch.path().join("runs"));
        build::register_run(self.db.as_ref(), CORP, &dir).unwrap();
        dir
    }

    fn query(&self) -> QueryService {
        let engine = CorrectionsEngine::load(self.db.as_ref(), CORP).unwrap();
        QueryService::with_corrections(self.db.clone(), engine)
    }

    fn entity_id(&self, name: &str) -> String {
        ok(self.query().entity(EntityInput {
            corpus_id: CORP.into(),
            name_or_id: name.into(),
            kind: None,
        }))
        .entity
        .id
        .clone()
    }

    fn entity_json(&self, name: &str) -> Value {
        serde_json::to_value(ok(self.query().entity(EntityInput {
            corpus_id: CORP.into(),
            name_or_id: name.into(),
            kind: None,
        })))
        .unwrap()
    }
}

fn ok<T: std::fmt::Debug>(r: ToolResult<T>) -> T {
    match r {
        ToolResult::Ok(s) => s.data,
        other => panic!("expected ok result, got {other:?}"),
    }
}

fn claim<'a>(s: &'a callimachus_core::kb::Snapshot, id: &str) -> &'a ClaimEntry {
    s.claim(id).unwrap_or_else(|| {
        panic!(
            "no claim {id}: {:?}",
            s.claims.iter().map(|c| &c.id).collect::<Vec<_>>()
        )
    })
}

fn claims(items: Vec<Value>) -> Value {
    json!({"format": 1, "claims": items})
}

fn lock_on(check: Option<Value>, depends_on: &[&str]) -> Value {
    let mut c = json!({"id": "ext.lock-on", "origin": "external", "source": "instruction manual",
        "topic": "weapons", "text": "Holding fire locks on to the nearest target",
        "about": ["0x001000"]});
    if let Some(k) = check {
        c["check"] = k;
    }
    if !depends_on.is_empty() {
        c["depends_on"] = json!(depends_on);
    }
    c
}

fn executes_b2() -> Option<Value> {
    Some(json!({"executes": {"at": ["0x001014"]}}))
}

fn lines_with<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(needle)).collect()
}

/// The player-facing sub-list (`needs a reason` or `reason given`) a line
/// containing `needle` falls under: the line itself when it starts with one,
/// else the nearest such heading above it (a blank line ends a list).
fn listed_under(text: &str, needle: &str) -> Option<&'static str> {
    let mut current: Option<&'static str> = None;
    for line in text.lines() {
        let t = line.trim_start();
        if line.trim().is_empty() {
            current = None;
        } else if t.starts_with("needs a reason") {
            current = Some("needs a reason");
        } else if t.starts_with("reason given") {
            current = Some("reason given");
        }
        if line.contains(needle) {
            return current;
        }
    }
    None
}

const B2: &str = "0x001014-0x00101f";

fn sha_in_run_json(dir: &Path, file: &str) -> String {
    let v: Value = serde_json::from_slice(&std::fs::read(dir.join("run.json")).unwrap()).unwrap();
    v["files"][file]["sha256"].as_str().unwrap().to_string()
}

// ── An external mechanic and the unreached block (K18) ───────────────────────

#[tokio::test]
async fn with_r1_only_b2_needs_a_reason_and_the_external_mechanic_is_open() {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![lock_on(None, &[])])), None);
    fx.register(&r1());
    let s = fx.build().snapshot;

    assert_eq!(claim(&s, "ext.lock-on").status, Status::Open);
    let text = report::report_text(&s, None, None);
    assert!(text.contains("external mechanics: 1"), "{text}");
    assert!(
        lines_with(&text, "ext.lock-on")
            .iter()
            .any(|l| l.contains("(open)")),
        "{text}"
    );
    assert_eq!(listed_under(&text, B2), Some("needs a reason"), "{text}");
    let json = report::report_json(&s, None, None);
    assert_eq!(json["external_mechanics"][0]["id"], "ext.lock-on", "{json}");
    assert_eq!(json["external_mechanics"][0]["status"], "open", "{json}");
    assert!(
        json["player_facing_static_only"]["needs_reason"]
            .to_string()
            .contains("0x001014"),
        "{json}"
    );
}

#[tokio::test]
async fn a_check_nothing_has_observed_makes_the_external_claim_inferred() {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![lock_on(executes_b2(), &[])])), None);
    fx.register(&r1());
    let s = fx.build().snapshot;
    let c = claim(&s, "ext.lock-on");
    assert_eq!(c.status, Status::Inferred);
    assert!(c.evidence.is_empty());
}

#[tokio::test]
async fn a_run_that_executes_b2_verifies_the_claim_and_shows_its_observation() {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![lock_on(executes_b2(), &[])])), None);
    fx.register(&r1());
    let r2_dir = fx.register(&r2());
    let s = fx.build().snapshot;

    let c = claim(&s, "ext.lock-on");
    assert_eq!(c.status, Status::Verified);
    assert_eq!(c.supporting_runs, 1);
    assert_eq!(c.supporting_states, vec!["play"]);
    let rec = c
        .evidence
        .iter()
        .find(|e| e.effect == Effect::Supports && !e.perturbed)
        .unwrap_or_else(|| panic!("{:?}", c.evidence));
    assert_eq!(rec.run, "r2");
    assert_eq!((rec.first, rec.last), (30, 32));
    assert_eq!(rec.file, "coverage.jsonl");
    assert_eq!(rec.sha256, sha_in_run_json(&r2_dir, "coverage.jsonl"));
    assert!(rec.detail.contains("0x001014"), "{}", rec.detail);

    let b2 = s.blocks.iter().find(|b| b.start == 0x1014).unwrap();
    assert!(b2.reached);
    let text = report::report_text(&s, None, None);
    assert_eq!(
        listed_under(&text, B2),
        None,
        "B2 is no longer listed: {text}"
    );
    assert!(
        !lines_with(&text, "ext.lock-on")
            .iter()
            .any(|l| l.contains("(open)") || l.contains("(inferred)")),
        "verified is unmarked: {text}"
    );
}

#[tokio::test]
async fn r2_poked_on_a_variable_the_claim_depends_on_does_not_verify_it() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(claims(vec![lock_on(executes_b2(), &["var.flow"])])),
        None,
    );
    fx.register(&r1());
    // `poked` writes 0xff0010: the game-flow variable.
    fx.register(&r2().poked());
    let s = fx.build().snapshot;

    let c = claim(&s, "ext.lock-on");
    assert_eq!(c.status, Status::Inferred);
    assert_eq!(c.perturbed_runs, vec!["r2"]);
    assert!(c.evidence.iter().all(|e| e.perturbed), "{:?}", c.evidence);
    assert!(!c.evidence.is_empty());
    // The run still reaches the block: perturbation is about claims only.
    assert!(s.blocks.iter().find(|b| b.start == 0x1014).unwrap().reached);
    let text = report::report_text(&s, None, None);
    assert!(
        lines_with(&text, "ext.lock-on")
            .iter()
            .any(|l| l.contains("perturbed")),
        "{text}"
    );
}

#[tokio::test]
async fn a_waiver_for_b2_moves_it_to_reason_given() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(claims(vec![lock_on(None, &[])])),
        Some(json!({"format": 1, "reasons": [
            {"target": "0x001014", "kind": "block", "basis": "waiver",
             "reason": "test-only path", "by": "owner"}
        ]})),
    );
    fx.register(&r1());
    let s = fx.build().snapshot;
    let text = report::report_text(&s, None, None);
    assert_eq!(listed_under(&text, B2), Some("reason given"), "{text}");
    assert!(
        lines_with(&text, B2)
            .iter()
            .any(|l| l.contains("(waiver: test-only path)")),
        "{text}"
    );
}

#[tokio::test]
async fn an_inferred_reason_does_not_move_b2() {
    let fx = Fx::new().await;
    fx.write_kb(
        None,
        Some(json!({"format": 1, "reasons": [
            {"target": "0x001014", "kind": "block", "basis": "inferred",
             "reason": "looks like a debug path"}
        ]})),
    );
    fx.register(&r1());
    let s = fx.build().snapshot;
    let text = report::report_text(&s, None, None);
    assert_eq!(listed_under(&text, B2), Some("needs a reason"), "{text}");
}

#[tokio::test]
async fn a_static_only_routine_with_a_reason_is_counted_unreached() {
    let fx = Fx::new().await;
    fx.write_kb(
        None,
        Some(json!({"format": 1, "reasons": [
            {"target": "0x002000", "kind": "routine", "basis": "inferred",
             "reason": "only called by a removed menu"}
        ]})),
    );
    fx.register(&r1());
    let s = fx.build().snapshot;
    assert!(s.routine_at(0x2000).unwrap().unreached);
    let text = report::report_text(&s, None, None);
    assert!(
        text.lines().nth(1).unwrap().contains("1 unreached"),
        "{text}"
    );
}

// ── Claims files are validated and resolved next to the config ───────────────

#[tokio::test]
async fn an_invalid_claims_file_stops_the_build_naming_the_file_and_path() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(claims(vec![
            json!({"id": "survey.x", "origin": "hearsay", "text": "t"}),
        ])),
        None,
    );
    let err = fx.try_build().unwrap_err();
    assert!(err.contains("claims.json"), "{err}");
    assert!(err.contains("survey.x"), "{err}");
    assert!(err.contains("$.claims[0].origin"), "{err}");
}

#[tokio::test]
async fn a_missing_claims_file_stops_the_build() {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![])), None);
    std::fs::remove_file(fx.kb_dir().join("claims.json")).unwrap();
    let err = fx.try_build().unwrap_err();
    assert!(err.contains("claims.json"), "{err}");
}

#[tokio::test]
async fn an_about_entry_that_resolves_to_nothing_is_a_build_warning_not_an_error() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(claims(vec![
            json!({"id": "survey.lost", "origin": "survey",
            "text": "Somewhere", "about": ["0x007770"]}),
        ])),
        None,
    );
    let s = fx.build().snapshot;
    assert_eq!(claim(&s, "survey.lost").unresolved_about, vec!["0x007770"]);
    assert!(!s.warnings.is_empty());
}

// ── Evidence must keep resolving ─────────────────────────────────────────────

async fn verified_by_r2() -> (Fx, PathBuf) {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![lock_on(executes_b2(), &[])])), None);
    fx.register(&r1());
    let r2_dir = fx.register(&r2());
    let first = fx.build().snapshot;
    assert_eq!(claim(&first, "ext.lock-on").status, Status::Verified);
    (fx, r2_dir)
}

fn assert_back_to_base(fx: &Fx, reason: &str) {
    let out = fx.build();
    let s = &out.snapshot;
    assert_eq!(claim(s, "ext.lock-on").status, Status::Inferred);
    let r2 = s.runs.iter().find(|r| r.id == "r2").unwrap();
    assert!(
        r2.unresolved.as_deref().is_some_and(|u| u.contains(reason)),
        "{:?}",
        r2.unresolved
    );
    let line = report::diff_line(s, out.previous.as_ref());
    assert!(line.contains("claims 1"), "{line}");
    assert!(!s.blocks.iter().find(|b| b.start == 0x1014).unwrap().reached);
}

#[tokio::test]
async fn deleting_the_supporting_runs_coverage_file_returns_the_claim_to_its_base() {
    let (fx, r2_dir) = verified_by_r2().await;
    std::fs::remove_file(r2_dir.join("coverage.jsonl")).unwrap();
    assert_back_to_base(&fx, "missing: coverage.jsonl");
}

#[tokio::test]
async fn changing_a_byte_of_the_supporting_file_returns_the_claim_to_its_base() {
    let (fx, r2_dir) = verified_by_r2().await;
    let cov = r2_dir.join("coverage.jsonl");
    let text = std::fs::read_to_string(&cov)
        .unwrap()
        .replace("\"first\":30", "\"first\":31");
    std::fs::write(&cov, text).unwrap();
    assert_back_to_base(&fx, "hash mismatch: coverage.jsonl");
}

// ── Confirmed facts ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_confirmed_routine_fact_without_a_check_is_inferred_and_a_review_item() {
    let fx = Fx::new().await;
    fx.register(&r1());
    let s = fx.build().snapshot;
    assert_eq!(claim(&s, "routine.weapon").status, Status::Inferred);
    assert!(
        s.review
            .iter()
            .any(|r| r.kind == "confirmed-no-observation" && r.subject == "routine.weapon"),
        "{:?}",
        s.review
    );
    let weapon = s.routine_at(0x1000).unwrap();
    assert_eq!(weapon.role.as_deref(), Some("routine.weapon"));
    assert_eq!(weapon.status, Status::Inferred);
}

#[tokio::test]
async fn a_confirmed_routine_fact_with_a_supporting_check_is_verified() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})),
        None,
    );
    fx.register(&r1());
    let s = fx.build().snapshot;
    assert_eq!(claim(&s, "routine.weapon").status, Status::Verified);
    assert!(
        !s.review
            .iter()
            .any(|r| r.kind == "confirmed-no-observation" && r.subject == "routine.weapon")
    );
    assert_eq!(s.routine_at(0x1000).unwrap().status, Status::Verified);
}

// ── LLM artifacts ────────────────────────────────────────────────────────────

fn seed_llm(fx: &Fx) {
    let helper = fx.entity_id("helper");
    let weapon = fx.entity_id("weapon");
    fx.db
        .purpose_upsert(&EntityPurpose {
            entity_id: helper,
            corpus_id: CORP.into(),
            purpose: "Resets the frame counter".into(),
            model: "toy-model".into(),
            model_tier: "unknown".into(),
            generated_at: "2026-01-01T00:00:00Z".into(),
            provenance: None,
            grounding_hash: None,
        })
        .unwrap();
    fx.db
        .summary_upsert(&Summary {
            id: "summary-weapon".into(),
            corpus_id: CORP.into(),
            target_kind: SummaryTargetKind::Entity,
            target_id: weapon,
            depth: "entity".into(),
            text: "Moves the player's shot".into(),
            model: "toy-model".into(),
            model_tier: "unknown".into(),
            generated_at: "2026-01-01T00:00:00Z".into(),
            provenance: None,
            grounding_hash: None,
        })
        .unwrap();
}

#[tokio::test]
async fn llm_artifacts_are_counted_inferred_and_never_claims() {
    let fx = Fx::new().await;
    seed_llm(&fx);
    fx.register(&r1());
    let s = fx.build().snapshot;
    assert_eq!(s.llm_artifacts, 2);
    assert!(
        s.claims
            .iter()
            .all(|c| c.origin == "fact" || c.file.is_some()),
        "no claim comes from an LLM"
    );
    assert!(report::report_text(&s, None, None).contains("LLM artifacts 2 (all inferred)"));
    let helper = s.routine_at(0x2000).unwrap();
    assert!(helper.llm_purpose);
    assert_eq!(helper.status, Status::Inferred);
    assert_eq!(helper.role, None);
}

#[tokio::test]
async fn the_entity_tool_tags_llm_artifacts_inferred() {
    let fx = Fx::new().await;
    seed_llm(&fx);
    fx.register(&r1());
    fx.build();
    let helper = fx.entity_json("helper");
    let arts = helper["llm_artifacts"]
        .as_array()
        .unwrap_or_else(|| panic!("{helper}"));
    let purpose = arts
        .iter()
        .find(|a| a["kind"] == "purpose")
        .unwrap_or_else(|| panic!("{helper}"));
    assert_eq!(purpose["text"], "Resets the frame counter");
    assert_eq!(purpose["status"], "inferred");
    assert_eq!(helper["routine_status"]["status"], "inferred", "{helper}");

    let weapon = fx.entity_json("weapon");
    let summary = weapon["llm_artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "summary")
        .cloned()
        .unwrap_or_else(|| panic!("{weapon}"));
    assert_eq!(summary["status"], "inferred");
}

// ── Queries ──────────────────────────────────────────────────────────────────

/// Claims about `weapon`: one verified, one contradicted (sorted after it by
/// id), one open external mechanic.
fn weapon_claims() -> Value {
    json!({"format": 1,
    "claims": [
        {"id": "survey.a-in-play", "origin": "survey", "topic": "weapons",
         "text": "The weapon runs only in play", "about": ["0x001000"],
         "check": {"executes_only_when": {"at": ["0x001000"], "when": {"state": "play"}}}},
        {"id": "survey.z-title-only", "origin": "survey", "topic": "weapons",
         "text": "The weapon runs only on the title screen", "about": ["0x001000"],
         "check": {"executes_only_when": {"at": ["0x001000"], "when": {"var": "var.flow", "eq": 2}}}},
        lock_on(None, &[]),
        {"id": "survey.flow-values", "origin": "survey", "topic": "flow",
         "text": "The flow is 2 or 4", "about": ["var.flow"],
         "check": {"values_within": {"var": "var.flow", "in": [2, 4]}}},
    ],
    "checks": [
        {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
    ]})
}

#[tokio::test]
async fn the_entity_tool_gives_fact_and_claim_statuses_contradicted_first() {
    let fx = Fx::new().await;
    fx.write_kb(Some(weapon_claims()), None);
    fx.register(&r1());
    fx.build();
    let e = fx.entity_json("weapon");

    let fact = e["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "routine.weapon")
        .cloned()
        .unwrap_or_else(|| panic!("{e}"));
    assert_eq!(fact["status"], "verified", "{fact}");
    assert!(
        !fact["observations"].as_array().unwrap().is_empty(),
        "{fact}"
    );

    let claims = e["claims"].as_array().unwrap_or_else(|| panic!("{e}"));
    let ids: Vec<&str> = claims.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids[0], "survey.z-title-only", "contradicted first: {ids:?}");
    assert_eq!(claims[0]["status"], "contradicted");
    assert!(
        claims[0]["observations"]
            .to_string()
            .contains("coverage.jsonl"),
        "{}",
        claims[0]
    );
    assert!(
        ids.contains(&"survey.a-in-play") && ids.contains(&"ext.lock-on"),
        "{ids:?}"
    );
    let ext = claims.iter().find(|c| c["id"] == "ext.lock-on").unwrap();
    assert_eq!(ext["status"], "open");
    assert_eq!(ext["origin"], "external");
    assert_eq!(ext["source"], "instruction manual");

    assert_eq!(e["routine_status"]["status"], "verified", "{e}");
    assert_eq!(e["routine_status"]["role"], "routine.weapon", "{e}");
}

#[tokio::test]
async fn the_entity_tool_lists_contradicted_facts_first_and_shows_perturbed_runs() {
    let mut facts = vec![routine_fact(), flow_fact()];
    facts.push(
        json!({"id": "routine.weapon-old", "kind": "routine", "topic": "weapons",
        "summary": "Old reading of the weapon routine",
        "data": {"space": "rom", "address": "0x001000", "role": "idle"},
        "confidence": "inferred", "evidence": ["test"]}),
    );
    let fx = Fx::with(false, facts).await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001014"]}},
             "depends_on": ["var.flow"]},
            {"fact": "routine.weapon-old",
             "check": {"executes_only_when": {"at": ["0x001000"], "when": {"var": "var.flow", "eq": 2}}}}
        ]})),
        None,
    );
    fx.register(&r1());
    fx.register(&r2().poked());
    fx.build();
    let e = fx.entity_json("weapon");
    let facts = e["facts"].as_array().unwrap();
    assert_eq!(facts[0]["id"], "routine.weapon-old", "{e}");
    assert_eq!(facts[0]["status"], "contradicted");
    let weapon = facts.iter().find(|f| f["id"] == "routine.weapon").unwrap();
    assert_eq!(weapon["status"], "inferred");
    assert_eq!(weapon["perturbed_runs"], json!(["r2"]), "{weapon}");
}

fn observed_of(fx: &Fx, name: &str) -> Value {
    let input: EntityEdgesInput = serde_json::from_value(json!({
        "corpus_id": CORP, "entity_id": fx.entity_id(name), "direction": "both"
    }))
    .unwrap();
    let out = serde_json::to_value(ok(fx.query().entity_edges(input))).unwrap();
    out["observed"].clone()
}

#[tokio::test]
async fn entity_edges_of_a_variable_show_observed_and_never_observed_writers() {
    let fx = Fx::with(true, vec![routine_fact(), flow_fact()]).await;
    fx.write_kb(Some(weapon_claims()), None);
    fx.register(&r1());
    fx.build();
    let obs = observed_of(&fx, "RAM_ff0010");
    assert!(
        obs.is_object(),
        "variable entities carry observations: {obs}"
    );

    let writers = obs["writers"].as_array().unwrap_or_else(|| panic!("{obs}"));
    let by_name = |n: &str| {
        writers
            .iter()
            .find(|w| w["name"] == n)
            .cloned()
            .unwrap_or_else(|| panic!("{n} missing: {obs}"))
    };
    let weapon = by_name("weapon");
    assert_eq!(weapon["status"], "observed");
    assert_eq!(weapon["edge"], "writes");
    let play = weapon["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["state"] == "play")
        .cloned()
        .unwrap_or_else(|| panic!("{weapon}"));
    assert_eq!(play["runs"], 1);
    assert_eq!(play["first"]["run"], "r1");
    assert_eq!(play["first"]["frame"], 100);

    let helper = by_name("helper");
    assert_eq!(helper["status"], "never observed running");

    let changes = obs["value_changes"]
        .as_array()
        .unwrap_or_else(|| panic!("{obs}"));
    let r1 = changes.iter().find(|c| c["run"] == "r1").unwrap();
    assert_eq!(r1["changes"], 1);
    assert_eq!(r1["first"][0]["frame"], 50);
    assert_eq!(r1["first"][0]["old"], 2);
    assert_eq!(r1["first"][0]["new"], 4);
    assert_eq!(r1["first"][0]["states"], json!(["play"]));

    let claim = obs["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "survey.flow-values")
        .cloned()
        .unwrap_or_else(|| panic!("{obs}"));
    assert_eq!(claim["status"], "verified");
}

#[tokio::test]
async fn entity_edges_of_a_routine_carry_no_observed_block() {
    let fx = Fx::new().await;
    fx.register(&r1());
    fx.build();
    assert!(observed_of(&fx, "helper").is_null());
}

#[tokio::test]
async fn explain_component_adds_the_knowledge_base_view_contradicted_claims_first() {
    let fx = Fx::new().await;
    fx.write_kb(Some(weapon_claims()), None);
    fx.register(&r1());
    fx.build();
    let input: ExplainComponentInput = serde_json::from_value(json!({
        "corpus_id": CORP, "entity_id": fx.entity_id("weapon"),
        "module_prefix": null, "max_depth": null, "topic": "weapons"
    }))
    .unwrap();
    let out = serde_json::to_value(ok(fx.query().explain_component(input))).unwrap();
    let kb = &out["kb"];
    assert!(kb.is_object(), "{out}");
    let routine = kb["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "weapon")
        .cloned()
        .unwrap_or_else(|| panic!("{kb}"));
    assert_eq!(routine["role"], "routine.weapon");
    assert_eq!(routine["status"], "verified");
    assert!(
        routine["writes"].to_string().contains("ff0010"),
        "{routine}"
    );
    let claims = kb["claims"].as_array().unwrap();
    assert_eq!(claims[0]["status"], "contradicted", "{kb}");
    assert_eq!(
        kb["not_captured"],
        "sound requests and timing are not captured in this phase"
    );
}

#[tokio::test]
async fn code_by_state_lists_claims_about_the_state_that_were_not_observed() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(claims(vec![
            json!({"id": "survey.helper-in-play", "origin": "survey", "topic": "weapons",
                   "text": "The helper runs during play",
                   "check": {"executes": {"at": ["0x002000"], "when": {"state": "play"}}}}),
            json!({"id": "survey.helper-in-play-inline", "origin": "survey", "topic": "weapons",
                   "text": "The helper runs while the flow is 4",
                   "check": {"executes": {"at": ["0x002000"], "when": {"var": "var.flow", "eq": 4}}}}),
            json!({"id": "survey.weapon-in-play", "origin": "survey", "topic": "weapons",
                   "text": "The weapon runs during play",
                   "check": {"executes": {"at": ["0x001000"], "when": {"state": "play"}}}}),
            json!({"id": "survey.helper-any", "origin": "survey", "topic": "weapons",
                   "text": "The helper runs at some point",
                   "check": {"executes": {"at": ["0x002000"]}}}),
        ])),
        None,
    );
    fx.register(&r1());
    fx.build();
    let input: CodeByStateInput = serde_json::from_value(json!({
        "corpus_id": CORP, "state": "play"
    }))
    .unwrap();
    let v = ok(fx.query().code_by_state(input));
    let listed = v["claimed_not_observed"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"));
    let ids: Vec<&str> = listed.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        vec!["survey.helper-in-play", "survey.helper-in-play-inline"],
        "{v}"
    );
    assert_eq!(listed[0]["status"], "inferred");
    assert_eq!(listed[0]["text"], "The helper runs during play");
    assert!(listed[0]["check"].to_string().contains("0x002000"), "{v}");
}

#[tokio::test]
async fn the_fact_query_refuses_a_fact_whose_status_is_not_the_one_required() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})),
        None,
    );
    fx.register(&r1());
    fx.build();
    let q = fx.query();
    let ask = |fact: &str, require: Option<&str>| -> Value {
        let input: FactQueryInput = serde_json::from_value(json!({
            "corpus_id": CORP, "fact": fact, "require_status": require
        }))
        .unwrap();
        ok(q.fact(input))
    };

    let verified = ask("routine.weapon", Some("verified"));
    assert_eq!(verified["status"], "verified", "{verified}");
    assert!(!verified["observations"].as_array().unwrap().is_empty());

    let refused = ask("var.flow", Some("verified"));
    assert_eq!(
        refused,
        json!({"refused": {"fact": "var.flow", "status": "inferred"}})
    );

    let plain = ask("var.flow", None);
    assert_eq!(plain["status"], "inferred", "{plain}");
}

#[tokio::test]
async fn list_facts_with_a_required_status_refuses_the_others_item_by_item() {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})),
        None,
    );
    fx.register(&r1());
    fx.build();
    let input: ListFactsInput = serde_json::from_value(json!({
        "corpus_id": CORP, "require_status": "verified"
    }))
    .unwrap();
    let out = serde_json::to_value(ok(fx.query().list_facts(input))).unwrap();
    let items = out["facts"].as_array().unwrap_or_else(|| panic!("{out}"));
    assert_eq!(items.len(), 2, "{out}");
    let weapon = items
        .iter()
        .find(|f| f["id"] == "routine.weapon")
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(weapon["status"], "verified");
    assert!(
        items
            .iter()
            .any(|f| f["refused"] == json!({"fact": "var.flow", "status": "inferred"})),
        "{out}"
    );
}

// ── Determinism and cost ─────────────────────────────────────────────────────

#[tokio::test]
async fn two_builds_with_claims_are_byte_identical_whatever_the_record_order() {
    let a = Fx::new().await;
    a.write_kb(Some(weapon_claims()), None);
    a.register(&r1());
    a.register(&r2());
    let sa = a.build().snapshot;

    let b = Fx::new().await;
    let mut reversed = weapon_claims();
    reversed["claims"].as_array_mut().unwrap().reverse();
    b.write_kb(Some(reversed), None);
    b.register(&r2());
    b.register(&r1());
    let sb = b.build().snapshot;

    let strip = |s: &callimachus_core::kb::Snapshot| {
        let mut s = s.clone();
        for r in &mut s.runs {
            r.path.clear();
        }
        // The claims file is written in a different order, so its bytes (and
        // their digest) differ by construction; everything computed from it
        // must not.
        if let Some(inputs) = s.inputs.as_mut() {
            inputs.files.clear();
        }
        s
    };
    assert_eq!(
        serde_json::to_string(&strip(&sa)).unwrap(),
        serde_json::to_string(&strip(&sb)).unwrap()
    );
    assert_eq!(
        report::report_json(&strip(&sa), None, None).to_string(),
        report::report_json(&strip(&sb), None, None).to_string()
    );
}

#[tokio::test]
async fn a_rebuild_parses_only_runs_it_has_not_parsed_before() {
    let fx = Fx::new().await;
    fx.register(&r1());
    assert_eq!(fx.build().parsed_runs, 1, "first build parses r1");
    assert_eq!(fx.build().parsed_runs, 0, "nothing new");
    fx.register(&r2());
    assert_eq!(fx.build().parsed_runs, 1, "only r2 is new");
}

#[tokio::test]
async fn a_run_whose_files_changed_is_parsed_again() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    fx.build();
    // Rewrite the run with different, validly hashed content.
    r1().executes_in(1, &[0x1014], 400)
        .write(dir.parent().unwrap());
    let out = fx.build();
    assert_eq!(out.parsed_runs, 1);
    assert!(
        out.snapshot
            .blocks
            .iter()
            .find(|b| b.start == 0x1014)
            .unwrap()
            .reached
    );
}

#[tokio::test]
async fn snapshot_run_paths_stay_relative_to_the_evidence_root() {
    let fx = Fx::new().await;
    let mut cfg = fx.db.corpus_require(CORP).unwrap().config;
    cfg["evidence_root"] = json!(fx.scratch.path().to_str().unwrap());
    fx.db.corpus_set_config(CORP, &cfg).unwrap();
    fx.register(&r1());
    let s = fx.build().snapshot;
    assert_eq!(s.runs[0].path, "runs/r1");
    let runs = report::expand(&s, "runs", &ExpandOptions::default()).unwrap();
    assert_eq!(runs["items"][0]["path"], "runs/r1", "{runs}");
}

#[tokio::test]
async fn the_diff_line_counts_claims_that_changed_status() {
    let fx = Fx::new().await;
    fx.write_kb(Some(claims(vec![lock_on(executes_b2(), &[])])), None);
    fx.register(&r1());
    fx.build();
    fx.register(&r2());
    let out = fx.build();
    assert_eq!(
        report::diff_line(&out.snapshot, out.previous.as_ref()),
        "changed: routines 0, blocks 1, hidden 0, claims 1"
    );
    let changed = report::expand_with(
        &out.snapshot,
        out.previous.as_ref(),
        "claims.changed",
        &ExpandOptions::default(),
    )
    .unwrap();
    assert_eq!(changed["items"][0]["id"], "ext.lock-on", "{changed}");
}

// ── A stale status never passes ──────────────────────────────────────────────

/// `routine.weapon` verified by r1 (it executes 0x001000); `var.flow` inferred.
async fn built_with_weapon_verified() -> (Fx, PathBuf) {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})),
        None,
    );
    let r1_dir = fx.register(&r1());
    fx.build();
    (fx, r1_dir)
}

fn ask_fact(fx: &Fx, fact: &str, require: Option<&str>) -> Value {
    let input: FactQueryInput = serde_json::from_value(json!({
        "corpus_id": CORP, "fact": fact, "require_status": require
    }))
    .unwrap();
    ok(fx.query().fact(input))
}

fn list_all(fx: &Fx, require: Option<&str>) -> Value {
    let input: ListFactsInput = serde_json::from_value(json!({
        "corpus_id": CORP, "require_status": require
    }))
    .unwrap();
    serde_json::to_value(ok(fx.query().list_facts(input))).unwrap()
}

fn list_item<'a>(out: &'a Value, id: &str) -> &'a Value {
    out["facts"]
        .as_array()
        .unwrap_or_else(|| panic!("{out}"))
        .iter()
        .find(|f| f["id"] == id || f["refused"]["fact"] == id)
        .unwrap_or_else(|| panic!("no {id} in {out}"))
}

fn assert_refused_stale(v: &Value, fact: &str, why: &str) {
    let r = &v["refused"];
    assert_eq!(r["fact"], fact, "{v}");
    assert_eq!(r["status"], "stale", "{v}");
    let reason = r["reason"].as_str().unwrap_or_else(|| panic!("{v}"));
    assert!(reason.contains("stale build: rebuild"), "{reason}");
    assert!(reason.contains(why), "{reason}");
}

fn edited_weapon_fact() -> Value {
    let mut f = routine_fact();
    f["summary"] = json!("Fires the weapon, twice");
    f
}

#[tokio::test]
async fn an_unchanged_build_is_not_stale_and_still_passes_require() {
    let (fx, _) = built_with_weapon_verified().await;
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_eq!(v["status"], "verified", "{v}");
    assert!(v.get("stale").is_none_or(Value::is_null), "{v}");
    let out = list_all(&fx, Some("verified"));
    assert_eq!(list_item(&out, "routine.weapon")["status"], "verified");
}

#[tokio::test]
async fn a_fact_edited_after_the_build_is_stale_and_refused_whatever_status_is_required() {
    let (fx, _) = built_with_weapon_verified().await;
    fx.import_facts(vec![edited_weapon_fact(), flow_fact()]);

    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "edited");
    // Stale is refused under any required status.
    for status in ["inferred", "open", "contradicted"] {
        let v = ask_fact(&fx, "routine.weapon", Some(status));
        assert_eq!(v["refused"]["status"], "stale", "{status}: {v}");
    }

    let plain = ask_fact(&fx, "routine.weapon", None);
    assert_eq!(plain["status"], "stale", "{plain}");
    assert_eq!(plain["build_status"], "verified", "{plain}");
    assert!(
        plain["stale"].as_str().is_some_and(|s| !s.is_empty()),
        "{plain}"
    );

    let out = list_all(&fx, Some("verified"));
    assert_refused_stale(
        &list_item(&out, "routine.weapon").clone(),
        "routine.weapon",
        "edited",
    );
    // The untouched fact is not stale.
    assert_eq!(
        list_item(&out, "var.flow")["refused"],
        json!({"fact": "var.flow", "status": "inferred"})
    );

    let out = list_all(&fx, None);
    assert_eq!(
        list_item(&out, "routine.weapon")["status"],
        "stale",
        "{out}"
    );
}

#[tokio::test]
async fn rebuilding_clears_a_stale_status() {
    let (fx, _) = built_with_weapon_verified().await;
    fx.import_facts(vec![edited_weapon_fact(), flow_fact()]);
    assert_eq!(ask_fact(&fx, "routine.weapon", None)["status"], "stale");
    fx.build();
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_eq!(v["status"], "verified", "{v}");
}

#[tokio::test]
async fn a_fact_retracted_after_the_build_is_stale() {
    let (fx, _) = built_with_weapon_verified().await;
    // Importing with prune retracts the facts the file no longer lists.
    fx.import_facts(vec![flow_fact()]);
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "retracted");
    let plain = ask_fact(&fx, "routine.weapon", None);
    assert_eq!(plain["status"], "stale", "{plain}");
}

#[tokio::test]
async fn a_fact_added_after_the_build_is_stale_in_list_facts() {
    let (fx, _) = built_with_weapon_verified().await;
    let mut extra = flow_fact();
    extra["id"] = json!("var.extra");
    extra["data"]["address"] = json!("0xff0020");
    fx.import_facts(vec![routine_fact(), flow_fact(), extra]);

    let out = list_all(&fx, None);
    assert_eq!(list_item(&out, "var.extra")["status"], "stale", "{out}");
    let out = list_all(&fx, Some("inferred"));
    assert_refused_stale(&list_item(&out, "var.extra").clone(), "var.extra", "added");
    // Existing facts are unaffected.
    assert_eq!(
        list_item(&out, "routine.weapon")["refused"]["status"],
        "verified"
    );
}

#[tokio::test]
async fn a_verified_claim_whose_run_folder_is_gone_is_stale_until_it_returns() {
    let (fx, r1_dir) = built_with_weapon_verified().await;
    let away = fx.scratch.path().join("away");
    std::fs::rename(&r1_dir, &away).unwrap();

    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "r1");
    assert_eq!(ask_fact(&fx, "routine.weapon", None)["status"], "stale");
    let out = list_all(&fx, Some("verified"));
    assert_eq!(
        list_item(&out, "routine.weapon")["refused"]["status"],
        "stale"
    );

    std::fs::rename(&away, &r1_dir).unwrap();
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_eq!(v["status"], "verified", "{v}");
}

#[tokio::test]
async fn a_verified_claim_whose_run_left_the_registry_is_stale() {
    let (fx, _) = built_with_weapon_verified().await;
    assert!(fx.db.kb_run_remove(CORP, "r1").unwrap());
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "r1");
}

#[tokio::test]
async fn a_run_whose_evidence_file_is_deleted_makes_the_claim_stale() {
    let (fx, r1_dir) = built_with_weapon_verified().await;
    std::fs::remove_file(r1_dir.join("coverage.jsonl")).unwrap();
    let v = ask_fact(&fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "r1");
}

#[tokio::test]
async fn a_missing_run_does_not_make_an_unobserved_claim_stale() {
    // var.flow rests on no observation, so no run folder backs its status.
    let (fx, r1_dir) = built_with_weapon_verified().await;
    std::fs::rename(&r1_dir, fx.scratch.path().join("away")).unwrap();
    let v = ask_fact(&fx, "var.flow", Some("inferred"));
    assert_eq!(v["status"], "inferred", "{v}");
}

// ── Parse cache ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_rebuild_with_unchanged_runs_parses_nothing_and_gives_the_same_snapshot() {
    let fx = Fx::new().await;
    fx.register(&r1());
    fx.register(&r2());
    let first = fx.build();
    assert_eq!(first.parsed_runs, 2);
    let second = fx.build();
    assert_eq!(second.parsed_runs, 0);
    assert_eq!(
        serde_json::to_string(&first.snapshot).unwrap(),
        serde_json::to_string(&second.snapshot).unwrap()
    );
    assert!(!second.stored, "an identical result stores nothing");
}

#[tokio::test]
async fn the_cache_row_of_a_registered_run_survives_its_folder_being_away_for_a_build() {
    let fx = Fx::new().await;
    let r1_dir = fx.register(&r1());
    fx.register(&r2());
    assert_eq!(fx.build().parsed_runs, 2);
    assert!(fx.db.kb_run_cache_get(CORP, "r1").unwrap().is_some());

    let away = fx.scratch.path().join("away");
    std::fs::rename(&r1_dir, &away).unwrap();
    let out = fx.build();
    let r = out.snapshot.runs.iter().find(|r| r.id == "r1").unwrap();
    assert!(r.unresolved.is_some(), "{r:?}");
    assert!(
        fx.db.kb_run_cache_get(CORP, "r1").unwrap().is_some(),
        "a registered run keeps its cache row while its folder is missing"
    );

    std::fs::rename(&away, &r1_dir).unwrap();
    let out = fx.build();
    assert_eq!(out.parsed_runs, 0, "the cache still serves r1");
    let r = out.snapshot.runs.iter().find(|r| r.id == "r1").unwrap();
    assert!(r.unresolved.is_none(), "{r:?}");
}

#[tokio::test]
async fn a_run_removed_from_the_registry_loses_its_cache_row() {
    let fx = Fx::new().await;
    fx.register(&r1());
    fx.register(&r2());
    fx.build();
    assert!(fx.db.kb_run_cache_get(CORP, "r2").unwrap().is_some());
    assert!(fx.db.kb_run_remove(CORP, "r2").unwrap());
    fx.build();
    assert!(fx.db.kb_run_cache_get(CORP, "r2").unwrap().is_none());
    assert!(fx.db.kb_run_cache_get(CORP, "r1").unwrap().is_some());
}

#[tokio::test]
async fn a_data_file_edited_in_place_with_its_hash_updated_is_parsed_again() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    fx.build();
    // The same run id and folder, one data file changed, run.json rehashed.
    let mut changed = r1();
    changed.coverage.push((0x1014, 1, 3, 400, 402));
    changed.write(dir.parent().unwrap());
    let out = fx.build();
    assert_eq!(out.parsed_runs, 1);
    assert!(
        out.snapshot
            .blocks
            .iter()
            .find(|b| b.start == 0x1014)
            .unwrap()
            .reached
    );
    assert_eq!(fx.build().parsed_runs, 0, "and then it is cached again");
}

#[tokio::test]
async fn a_data_file_changed_without_updating_run_json_is_unresolved_even_when_cached() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    assert_eq!(fx.build().parsed_runs, 1);
    let cov = dir.join("coverage.jsonl");
    let mut text = std::fs::read_to_string(&cov).unwrap();
    text.push_str(&format!(
        "{}\n",
        json!({"pc": "0x001014", "state": 1, "frames": 1, "first": 9, "last": 9})
    ));
    std::fs::write(&cov, text).unwrap();
    let out = fx.build();
    let r = out.snapshot.runs.iter().find(|r| r.id == "r1").unwrap();
    assert!(
        r.unresolved
            .as_deref()
            .is_some_and(|u| u.contains("hash mismatch")),
        "{:?}",
        r.unresolved
    );
    assert!(
        !out.snapshot
            .blocks
            .iter()
            .find(|b| b.start == 0x1014)
            .unwrap()
            .reached
    );
}

// ── A stale build: runs, config and claims files ─────────────────────────────

/// `routine.weapon` verified by r1; r2 registered too; the config names a
/// claims file and a reasons file, so every kind of input exists on disk.
async fn built_from_files() -> Fx {
    let fx = Fx::new().await;
    fx.write_kb(
        Some(json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000"]}}}
        ]})),
        Some(json!({"format": 1, "reasons": [
            {"target": "0x002000", "kind": "routine", "basis": "inferred",
             "reason": "only called by a removed menu"}
        ]})),
    );
    fx.register(&r1());
    fx.register(&r2());
    fx.build();
    fx
}

/// A third run, registered after the build.
fn r3() -> RunSpec {
    RunSpec::new("r3", CART).executes(&[0x2000], 5)
}

/// Every status is refused as stale, in `fact`, in `list_facts`, and shown as
/// stale when no status is required; a fact that was already verified is not
/// let through.
fn assert_build_is_stale(fx: &Fx) {
    let v = ask_fact(fx, "routine.weapon", Some("verified"));
    assert_refused_stale(&v, "routine.weapon", "");
    let plain = ask_fact(fx, "routine.weapon", None);
    assert_eq!(plain["status"], "stale", "{plain}");
    assert_eq!(plain["build_status"], "verified", "{plain}");
    assert!(
        plain["stale"].as_str().is_some_and(|s| !s.is_empty()),
        "{plain}"
    );
    let out = list_all(fx, Some("verified"));
    assert_refused_stale(
        &list_item(&out, "routine.weapon").clone(),
        "routine.weapon",
        "",
    );
    // A fact that never was verified is stale too, not merely "inferred".
    let out = list_all(fx, Some("inferred"));
    assert_refused_stale(&list_item(&out, "var.flow").clone(), "var.flow", "");
}

fn assert_build_is_current(fx: &Fx) {
    let v = ask_fact(fx, "routine.weapon", Some("verified"));
    assert_eq!(v["status"], "verified", "{v}");
    let out = list_all(fx, Some("verified"));
    assert_eq!(list_item(&out, "routine.weapon")["status"], "verified");
}

#[tokio::test]
async fn a_build_made_from_files_is_current_until_something_it_read_changes() {
    let fx = built_from_files().await;
    assert_build_is_current(&fx);
}

#[tokio::test]
async fn a_run_registered_after_the_build_makes_every_status_stale() {
    let fx = built_from_files().await;
    fx.register(&r3());
    assert_build_is_stale(&fx);
    fx.build();
    assert_build_is_current(&fx);
}

#[tokio::test]
async fn a_run_removed_after_the_build_makes_every_status_stale() {
    // r2 backs none of routine.weapon's observations: only the registry changed.
    let fx = built_from_files().await;
    assert!(fx.db.kb_run_remove(CORP, "r2").unwrap());
    assert_build_is_stale(&fx);
    fx.build();
    assert_build_is_current(&fx);
}

#[tokio::test]
async fn an_edited_config_file_makes_every_status_stale() {
    let fx = built_from_files().await;
    let path = fx.config_path();
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cfg["player_facing_topics"] = json!(["weapons", "flow"]);
    std::fs::write(&path, cfg.to_string()).unwrap();
    assert_build_is_stale(&fx);
    fx.build();
    assert_build_is_current(&fx);
}

#[tokio::test]
async fn an_edited_claims_file_makes_every_status_stale() {
    let fx = built_from_files().await;
    std::fs::write(
        fx.kb_dir().join("claims.json"),
        json!({"format": 1, "checks": [
            {"fact": "routine.weapon", "check": {"executes": {"at": ["0x001000", "0x001014"]}}}
        ]})
        .to_string(),
    )
    .unwrap();
    assert_build_is_stale(&fx);
    fx.build();
    assert_build_is_current(&fx);
}

#[tokio::test]
async fn an_edited_reasons_file_makes_every_status_stale() {
    let fx = built_from_files().await;
    std::fs::write(
        fx.kb_dir().join("reasons.json"),
        json!({"format": 1, "reasons": [
            {"target": "0x002000", "kind": "routine", "basis": "waiver",
             "reason": "dead code", "by": "owner"}
        ]})
        .to_string(),
    )
    .unwrap();
    assert_build_is_stale(&fx);
    fx.build();
    assert_build_is_current(&fx);
}

// ── Stale statuses on the other query surfaces ───────────────────────────────

/// Weapon verified (and a writer of the variable, which has facts and claims
/// about it) from r1 alone.
async fn built_for_surfaces() -> Fx {
    let fx = Fx::with(true, vec![routine_fact(), flow_fact()]).await;
    fx.write_kb(Some(weapon_claims()), None);
    fx.register(&r1());
    fx.build();
    fx
}

fn explain_json(fx: &Fx) -> Value {
    let input: ExplainComponentInput = serde_json::from_value(json!({
        "corpus_id": CORP, "entity_id": fx.entity_id("weapon"),
        "module_prefix": null, "max_depth": null, "topic": "weapons"
    }))
    .unwrap();
    serde_json::to_value(ok(fx.query().explain_component(input))).unwrap()
}

fn all_claim_statuses(claims: &Value) -> Vec<String> {
    claims
        .as_array()
        .unwrap_or_else(|| panic!("{claims}"))
        .iter()
        .map(|c| c["status"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_entity_tool_shows_the_recorded_statuses_while_the_build_is_current() {
    let fx = built_for_surfaces().await;
    let e = fx.entity_json("weapon");
    let fact = e["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "routine.weapon")
        .unwrap();
    assert_eq!(fact["status"], "verified", "{e}");
    assert_eq!(e["routine_status"]["status"], "verified", "{e}");
    assert!(
        all_claim_statuses(&e["claims"])
            .iter()
            .any(|s| s == "contradicted"),
        "{e}"
    );
}

#[tokio::test]
async fn the_entity_tool_shows_stale_instead_of_the_recorded_status_after_a_run_is_registered() {
    let fx = built_for_surfaces().await;
    fx.register(&r2());
    let e = fx.entity_json("weapon");
    let fact = e["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "routine.weapon")
        .unwrap_or_else(|| panic!("{e}"));
    assert_eq!(fact["status"], "stale", "{fact}");
    assert!(
        fact["stale"].as_str().is_some_and(|s| !s.is_empty()),
        "a stale status says why: {fact}"
    );
    assert_eq!(e["routine_status"]["status"], "stale", "{e}");
    let statuses = all_claim_statuses(&e["claims"]);
    assert!(!statuses.is_empty(), "{e}");
    assert!(statuses.iter().all(|s| s == "stale"), "{statuses:?}");
    // Rebuilding makes the statuses real again.
    fx.build();
    let e = fx.entity_json("weapon");
    assert_eq!(e["routine_status"]["status"], "verified", "{e}");
}

#[tokio::test]
async fn explain_component_shows_the_recorded_statuses_while_the_build_is_current() {
    let fx = built_for_surfaces().await;
    let kb = explain_json(&fx)["kb"].clone();
    let routine = kb["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "weapon")
        .unwrap_or_else(|| panic!("{kb}"));
    assert_eq!(routine["status"], "verified", "{kb}");
    assert!(
        all_claim_statuses(&kb["claims"])
            .iter()
            .any(|s| s == "contradicted"),
        "{kb}"
    );
}

#[tokio::test]
async fn explain_component_shows_stale_instead_of_the_recorded_status_after_a_run_is_registered() {
    let fx = built_for_surfaces().await;
    fx.register(&r2());
    let kb = explain_json(&fx)["kb"].clone();
    let routine = kb["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "weapon")
        .unwrap_or_else(|| panic!("{kb}"));
    assert_eq!(routine["status"], "stale", "{kb}");
    let statuses = all_claim_statuses(&kb["claims"]);
    assert!(!statuses.is_empty(), "{kb}");
    assert!(statuses.iter().all(|s| s == "stale"), "{statuses:?}");
}

fn writer<'a>(obs: &'a Value, name: &str) -> &'a Value {
    obs["writers"]
        .as_array()
        .unwrap_or_else(|| panic!("{obs}"))
        .iter()
        .find(|w| w["name"] == name)
        .unwrap_or_else(|| panic!("{name} missing: {obs}"))
}

#[tokio::test]
async fn entity_edges_show_the_recorded_role_status_while_the_build_is_current() {
    let fx = built_for_surfaces().await;
    let obs = observed_of(&fx, "RAM_ff0010");
    assert_eq!(writer(&obs, "weapon")["role_status"], "verified", "{obs}");
    assert!(
        all_claim_statuses(&obs["claims"])
            .iter()
            .any(|s| s == "verified"),
        "{obs}"
    );
}

#[tokio::test]
async fn entity_edges_show_stale_instead_of_the_recorded_status_after_a_run_is_registered() {
    let fx = built_for_surfaces().await;
    fx.register(&r2());
    let obs = observed_of(&fx, "RAM_ff0010");
    // Both the observed writer and the one never observed running.
    assert_eq!(writer(&obs, "weapon")["role_status"], "stale", "{obs}");
    assert_eq!(writer(&obs, "helper")["role_status"], "stale", "{obs}");
    let statuses = all_claim_statuses(&obs["claims"]);
    assert!(!statuses.is_empty(), "{obs}");
    assert!(statuses.iter().all(|s| s == "stale"), "{statuses:?}");
}

// ── `kb build --verify` and a cache that cannot serve a run ──────────────────

/// Set a file's modification time to `ago` seconds before now.
fn set_mtime_ago(path: &Path, ago: u64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(ago);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn mtime_of(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Make every file of a run folder look an hour old, so the cache trusts it
/// by size and mtime once it has been hashed.
fn age_run_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        set_mtime_ago(&entry.unwrap().path(), 3600);
    }
}

/// Change `coverage.jsonl` without changing its length or its mtime: r1's
/// execution of 0x00100a becomes one of 0x001014 (run.json still lists the
/// old hash).
fn tamper_keeping_size_and_mtime(dir: &Path) {
    let path = dir.join("coverage.jsonl");
    let mtime = mtime_of(&path);
    let text = std::fs::read_to_string(&path).unwrap();
    let changed = text.replace("0x00100a", "0x001014");
    assert_eq!(changed.len(), text.len());
    assert_ne!(changed, text);
    std::fs::write(&path, changed).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

fn run_state(out: &BuildOutcome, id: &str) -> Option<String> {
    out.snapshot
        .runs
        .iter()
        .find(|r| r.id == id)
        .unwrap()
        .unresolved
        .clone()
}

fn build_verified(fx: &Fx) -> BuildOutcome {
    let map = code_map(fx.bundle.path()).unwrap();
    let path = fx.config_path();
    let bytes = std::fs::read(&path).unwrap();
    build::build_with(
        fx.db.as_ref(),
        CORP,
        &map,
        &bytes,
        path.to_str().unwrap(),
        &BuildOptions { verify: true },
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

#[tokio::test]
async fn a_verified_build_notices_a_data_file_changed_behind_the_size_and_mtime_record() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    age_run_files(&dir);
    assert_eq!(fx.build().parsed_runs, 1);
    tamper_keeping_size_and_mtime(&dir);

    // Precondition: a normal build trusts size and mtime (the documented
    // limit), so the change is invisible to it.
    let normal = fx.build();
    assert_eq!(run_state(&normal, "r1"), None);

    let out = build_verified(&fx);
    assert_eq!(
        run_state(&out, "r1").as_deref(),
        Some("hash mismatch: coverage.jsonl")
    );
    assert!(
        !out.snapshot
            .blocks
            .iter()
            .find(|b| b.start == 0x1014)
            .unwrap()
            .reached,
        "the tampered bytes were not used"
    );
}

#[tokio::test]
async fn a_verified_build_of_untouched_runs_gives_the_same_snapshot_as_a_normal_one() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    fx.register(&r2());
    age_run_files(&dir);
    let normal = fx.build();
    let verified = build_verified(&fx);
    assert_eq!(
        serde_json::to_string(&normal.snapshot).unwrap(),
        serde_json::to_string(&verified.snapshot).unwrap()
    );
    assert_eq!(verified.parsed_runs, 0, "the cached data still serves");
}

#[tokio::test]
async fn an_undecodable_cache_body_never_lets_changed_bytes_be_parsed() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    age_run_files(&dir);
    assert_eq!(fx.build().parsed_runs, 1);

    // Same key and stats, a body that does not decode.
    let row = fx.db.kb_run_cache_get(CORP, "r1").unwrap().unwrap();
    fx.db
        .kb_run_cache_put(
            CORP,
            "r1",
            &KbRunCacheRow {
                data_key: row.data_key,
                stats: row.stats,
                body: b"not a run".to_vec(),
            },
        )
        .unwrap();
    tamper_keeping_size_and_mtime(&dir);

    let out = fx.build();
    assert_eq!(
        run_state(&out, "r1").as_deref(),
        Some("hash mismatch: coverage.jsonl")
    );
    assert!(
        !out.snapshot
            .blocks
            .iter()
            .find(|b| b.start == 0x1014)
            .unwrap()
            .reached
    );
}

#[tokio::test]
async fn an_undecodable_cache_body_with_untouched_files_is_parsed_again_and_resolves() {
    let fx = Fx::new().await;
    let dir = fx.register(&r1());
    age_run_files(&dir);
    fx.build();
    let row = fx.db.kb_run_cache_get(CORP, "r1").unwrap().unwrap();
    fx.db
        .kb_run_cache_put(
            CORP,
            "r1",
            &KbRunCacheRow {
                body: b"not a run".to_vec(),
                ..row
            },
        )
        .unwrap();
    let out = fx.build();
    assert_eq!(run_state(&out, "r1"), None);
    assert_eq!(out.parsed_runs, 1);
}
