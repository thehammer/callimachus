//! CLI tests for observed grounding: what `calli kb build` says about entities
//! whose grounding changed (and that it calls no LLM), and `calli inspect runs`
//! showing a run's numbers next to the estimate made for it.
//! Fictional platform `toy16`; no LLM, no network.

#[path = "../../../callimachus-core/tests/common/observed_snapshot.rs"]
mod snap;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::kb_tests::kb_runs::RunSpec;
use callimachus_adapter_binexport::merge_platform_config;
use callimachus_core::indexing::IndexOptions;
use callimachus_core::indexing::estimate::selection_digest;
use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
use callimachus_core::kb::build;
use callimachus_core::storage::run_log::{EstimateRecord, PassStats};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Chunk, Corpus, Entity, EntityPurpose, Location, RunStatus};
use callimachus_llm::pricing::estimate_cost_usd;
use serde_json::json;

use crate::commands::index::{default_registry, resolve_adapter};
use crate::commands::inspect::runs_text;
use crate::commands::kb::{build_cmd, build_output, runs_add};
use crate::commands::run_control::RunControl;
use crate::commands::stale::stale_text;

const CORP: &str = "toy";
const CART: &str = "def456";
const SOURCE: &str = "void weapon(void)\n{\n  return;\n}\n";

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A bundle with one routine `weapon` of three blocks (0x1000, 0x100a, 0x1014).
fn write_bundle(root: &Path) {
    write(
        root,
        "manifest.json",
        &json!({
            "format": 1, "kind": "binary-export",
            "platform": {"id": "toy16", "profile_sha256": "abc123", "cpu": "toycpu", "address_bits": 24},
            "cartridge": {"sha256": CART, "size": 8192},
            "tools": {"decompiler": "d", "exporter": "e"}, "rounds": 1,
            "counts": {"functions": 1, "decompile_failed": 0}
        })
        .to_string(),
    );
    write(
        root,
        "functions.jsonl",
        &format!(
            "{}\n",
            json!({"address":"0x001000","name":"weapon","size":32,"c":null,"asm":null,
                   "decompile_ok":true,"discovered_by":["analysis"],"ranges":[["0x001000","0x00101f"]]})
        ),
    );
    let blocks = [
        ("0x001000", "0x001008", "0x001009"),
        ("0x00100a", "0x001012", "0x001013"),
        ("0x001014", "0x00101c", "0x00101f"),
    ];
    write(
        root,
        "blocks.jsonl",
        &blocks
            .iter()
            .map(|(s, l, e)| {
                format!(
                    "{}\n",
                    json!({"function":"0x001000","start":s,"last":l,"end":e,"instructions":3,"succ":[],"indirect":false})
                )
            })
            .collect::<String>(),
    );
}

struct Fixture {
    _bundle: tempfile::TempDir,
    scratch: tempfile::TempDir,
    db: Arc<SqliteBackend>,
}

impl Fixture {
    fn new() -> Self {
        let bundle = tempfile::tempdir().unwrap();
        write_bundle(bundle.path());
        let db = Arc::new(SqliteBackend::open_in_memory().unwrap());
        db.corpus_insert(&Corpus::new(
            CORP.into(),
            "Toy".into(),
            "binary-export".into(),
            bundle.path().to_str().unwrap().into(),
        ))
        .unwrap();
        let mut cfg = json!({});
        merge_platform_config(&mut cfg, bundle.path()).unwrap();
        db.corpus_set_config(CORP, &cfg).unwrap();
        Fixture {
            _bundle: bundle,
            scratch: tempfile::tempdir().unwrap(),
            db,
        }
    }

    fn dyn_db(&self) -> Arc<dyn StorageBackend> {
        self.db.clone()
    }

    fn config(&self) -> PathBuf {
        let p = self.scratch.path().join("kb.json");
        std::fs::write(&p, json!({"format": 1}).to_string()).unwrap();
        p
    }

    fn register(&self, spec: &RunSpec) {
        let dir = spec.write(&self.scratch.path().join(format!("runs-{}", spec.id)));
        runs_add(self.db.as_ref(), CORP, &[dir]).unwrap();
    }

    /// The function `weapon` as an entity with its source chunk.
    fn add_weapon(&self) -> Entity {
        let loc = Location::new(CORP, "src/weapon.c");
        self.db
            .chunk_upsert(&Chunk::new(
                CORP.into(),
                None,
                "function".into(),
                loc.clone(),
                SOURCE.into(),
            ))
            .unwrap();
        let mut e = Entity::new(weapon_id(), CORP.into(), "weapon".into(), "function".into());
        e.first_location = Some(loc);
        self.db.entity_upsert(&e).unwrap();
        e
    }

    fn set_purpose_hash(&self, hash: &str) {
        self.db
            .purpose_upsert(&EntityPurpose {
                entity_id: weapon_id(),
                corpus_id: CORP.into(),
                purpose: "fires the weapon".into(),
                model: "m".into(),
                model_tier: "unknown".into(),
                generated_at: chrono::Utc::now().to_rfc3339(),
                provenance: None,
                grounding_hash: Some(hash.into()),
            })
            .unwrap();
    }

    /// The grounding hash the purpose pass would stamp on `weapon` now.
    fn observed_hash(&self) -> String {
        let corpus = self.db.corpus_require(CORP).unwrap();
        let adapter = resolve_adapter(&corpus, &default_registry()).unwrap();
        GroundingContext::load(
            self.dyn_db(),
            &corpus,
            adapter,
            Some(GroundingMode::Observed),
        )
        .unwrap()
        .build_for(&self.add_weapon_entity(), SOURCE)
        .unwrap()
        .artifact_hash()
        .to_string()
    }

    fn add_weapon_entity(&self) -> Entity {
        self.db.entity_get_by_id(&weapon_id()).unwrap().unwrap()
    }
}

fn weapon_id() -> String {
    format!("{CORP}:0x1000")
}

fn reaches_first_two() -> RunSpec {
    RunSpec::new("r1", CART).executes(&[0x1000, 0x100a], 10)
}

fn reaches_last() -> RunSpec {
    RunSpec::new("r2", CART).executes(&[0x1014], 20)
}

const HINT_MARK: &str = "changed grounding (observed)";

fn hint_line(out: &str) -> Option<&str> {
    out.lines().find(|l| l.contains(HINT_MARK))
}

// ── kb build: the changed-grounding hint ─────────────────────────────────────

#[test]
fn build_says_how_many_entities_have_a_purpose_made_with_another_grounding() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    f.set_purpose_hash("made-before-the-runs");

    let out = build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    assert_eq!(
        hint_line(&out),
        Some("1 entities have changed grounding (observed); run `calli stale toy` to list them"),
        "{out}"
    );
    assert_eq!(
        out.lines().last(),
        hint_line(&out),
        "the hint ends the output: {out}"
    );
    // The build summary is still there.
    assert!(
        out.lines().next().unwrap().contains("knowledge base"),
        "{out}"
    );
    assert!(out.contains("routines 1 known (1 reached"), "{out}");
}

#[test]
fn build_says_zero_when_every_purpose_is_current() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    f.set_purpose_hash(&f.observed_hash());
    // The stored purpose changes the snapshot's LLM artifact count once.
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    let out = build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    assert!(out.contains("nothing stored"), "{out}");
    assert_eq!(
        hint_line(&out),
        Some("0 entities have changed grounding (observed)"),
        "{out}"
    );
}

#[test]
fn a_run_that_reaches_a_new_block_makes_build_report_the_entity() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    f.set_purpose_hash(&f.observed_hash());
    assert!(
        hint_line(&build_output(&f.dyn_db(), CORP, &f.config()).unwrap())
            .unwrap()
            .starts_with("0 entities")
    );

    f.register(&reaches_last());
    let out = build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    assert_eq!(
        hint_line(&out),
        Some("1 entities have changed grounding (observed); run `calli stale toy` to list them"),
        "{out}"
    );
}

#[test]
fn a_run_that_shows_nothing_new_leaves_the_count_at_zero() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    f.set_purpose_hash(&f.observed_hash());

    // Another recording of the same blocks, with more frames.
    let mut again = RunSpec::new("r9", CART);
    for pc in [0x1000u64, 0x100a] {
        again.coverage.push((pc, 0, 5000, 1, 4000));
    }
    f.register(&again);
    let out = build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    assert!(
        !out.contains("nothing stored"),
        "the snapshot did change: {out}"
    );
    assert_eq!(
        hint_line(&out),
        Some("0 entities have changed grounding (observed)"),
        "{out}"
    );
}

#[test]
fn a_corpus_with_no_purposes_yet_has_zero_changed() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    let out = build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    assert_eq!(
        hint_line(&out),
        Some("0 entities have changed grounding (observed)"),
        "{out}"
    );
}

#[test]
fn build_gives_no_hint_when_the_snapshot_has_no_resolved_run() {
    // Compare with the plain build output of an identical corpus: no extra line.
    let with_hint_code = Fixture::new();
    with_hint_code.add_weapon();
    with_hint_code.set_purpose_hash("anything");
    let plain = Fixture::new();
    plain.add_weapon();
    // The same LLM artifact count, so only a hint line could differ.
    plain.set_purpose_hash("anything");

    // No runs registered at all.
    let a = build_output(&with_hint_code.dyn_db(), CORP, &with_hint_code.config()).unwrap();
    let b = build_cmd(plain.db.as_ref(), CORP, &plain.config()).unwrap();
    assert_eq!(a, b);
    assert!(hint_line(&a).is_none(), "{a}");

    // Only a run recorded for another program: unresolved.
    let foreign = RunSpec::new("r8", "0123abcd").executes(&[0x1000], 5);
    with_hint_code.register(&foreign);
    plain.register(&foreign);
    let a = build_output(&with_hint_code.dyn_db(), CORP, &with_hint_code.config()).unwrap();
    let b = build_cmd(plain.db.as_ref(), CORP, &plain.config()).unwrap();
    assert_eq!(a, b);
    assert!(hint_line(&a).is_none(), "{a}");
}

#[test]
fn build_makes_no_llm_call_and_writes_nothing_to_the_run_log_or_the_artifacts() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    f.set_purpose_hash("made-before-the-runs");
    let runs_before = f.db.run_latest(CORP, 50).unwrap().len();
    let purposes_before = f.db.purpose_list(CORP).unwrap();

    // The function takes no provider; and nothing it does leaves a trace.
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    assert_eq!(f.db.run_latest(CORP, 50).unwrap().len(), runs_before);
    assert_eq!(runs_before, 0);
    let after = f.db.purpose_list(CORP).unwrap();
    assert_eq!(after.len(), purposes_before.len());
    assert_eq!(after[0].grounding_hash, purposes_before[0].grounding_hash);
    assert!(f.db.estimate_list(CORP).unwrap().is_empty());
}

#[test]
fn the_snapshot_build_stores_is_the_one_the_hint_is_computed_from() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    let (snapshot, _) = build::latest(f.db.as_ref(), CORP).unwrap().unwrap();
    assert_eq!(snapshot.routines[0].entity_id, weapon_id());
}

// ── inspect runs: actual next to estimated ───────────────────────────────────

const SEL: &str = "sel-weapons";

struct Runs {
    db: SqliteBackend,
}

impl Runs {
    fn new() -> Self {
        let db = SqliteBackend::open_in_memory().unwrap();
        db.corpus_insert(&Corpus::new(
            "c".into(),
            "C".into(),
            "code".into(),
            "/tmp".into(),
        ))
        .unwrap();
        Runs { db }
    }

    /// Record a finished run (started now).
    fn run(&self, pass: &str, selection: Option<&str>) {
        let id = self
            .db
            .run_start("c", pass, Some("claude-sonnet-5-5"))
            .unwrap();
        self.db
            .run_finish(
                &id,
                RunStatus::Completed,
                &PassStats {
                    processed: 12,
                    requests_made: Some(12),
                    tokens_in: Some(31_000),
                    tokens_out: Some(4_200),
                    cost_usd: Some(0.12),
                    selection: selection.map(String::from),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn estimate(&self, pass: &str, selection: &str, age_hours: i64) {
        let at = chrono::Utc::now() - chrono::Duration::hours(age_hours);
        self.db
            .estimate_put(&EstimateRecord {
                corpus_id: "c".into(),
                pass: pass.into(),
                selection: selection.into(),
                created_at: at.to_rfc3339(),
                model: "claude-sonnet-5-5".into(),
                calls: 14,
                input_tokens: 2_000_000,
                output_tokens: 500_000,
                calibrated_from: None,
            })
            .unwrap();
    }

    /// The fields of the first row of `calli inspect runs`.
    fn row(&self) -> Vec<String> {
        let out = runs_text("c", 20, &self.db).unwrap();
        let row = out
            .lines()
            .nth(2)
            .unwrap_or_else(|| panic!("no row in\n{out}"));
        row.split_whitespace().map(String::from).collect()
    }
}

/// Column positions in a row (cost and est cost are single tokens here).
const COL_CALLS: usize = 5;
const COL_IN: usize = 6;
const COL_OUT: usize = 7;
const COL_COST: usize = 8;
const COL_EST: std::ops::Range<usize> = 9..13;

fn estimate_columns(row: &[String]) -> Vec<&str> {
    row[COL_EST].iter().map(String::as_str).collect()
}

#[test]
fn a_run_is_shown_with_the_estimate_made_for_its_selection_before_it() {
    let r = Runs::new();
    r.estimate("purpose", SEL, 2);
    r.run("purpose", Some(SEL));

    let row = r.row();

    assert_eq!(row.len(), 13, "{row:?}");
    assert_eq!(&row[0], "purpose");
    assert_eq!(&row[1], "completed");
    // actual
    assert_eq!(&row[COL_CALLS], "12");
    assert_eq!(&row[COL_IN], "31000");
    assert_eq!(&row[COL_OUT], "4200");
    assert_eq!(&row[COL_COST], "$0.12");
    // estimated, side by side
    let est_cost = format!(
        "${:.2}",
        estimate_cost_usd("claude-sonnet-5-5", 2_000_000, 500_000)
    );
    assert_eq!(
        estimate_columns(&row),
        vec!["14", "2000000", "500000", est_cost.as_str()]
    );
}

#[test]
fn the_header_names_the_actual_and_the_estimated_columns() {
    let r = Runs::new();
    r.run("purpose", None);
    let out = runs_text("c", 20, &r.db).unwrap();
    let header: Vec<&str> = out.lines().next().unwrap().split_whitespace().collect();
    for col in [
        "PASS",
        "STATUS",
        "STARTED",
        "CALLS",
        "IN_TOK",
        "OUT_TOK",
        "COST",
        "EST_CALLS",
        "EST_IN_TOK",
        "EST_OUT_TOK",
        "EST_COST",
    ] {
        assert!(header.contains(&col), "{col} in {header:?}");
    }
}

#[test]
fn an_estimate_older_than_a_day_is_not_shown() {
    let r = Runs::new();
    r.estimate("purpose", SEL, 25);
    r.run("purpose", Some(SEL));
    let row = r.row();
    assert_eq!(estimate_columns(&row), vec!["-", "-", "-", "-"]);
    assert_eq!(&row[COL_CALLS], "12", "the actual numbers stay");
}

#[test]
fn an_estimate_made_within_the_last_day_is_shown() {
    let r = Runs::new();
    r.estimate("purpose", SEL, 23);
    r.run("purpose", Some(SEL));
    assert_eq!(estimate_columns(&r.row())[0], "14");
}

#[test]
fn an_estimate_made_after_the_run_started_is_not_shown() {
    let r = Runs::new();
    r.run("purpose", Some(SEL));
    // "Made" an hour from now: after the run began.
    r.estimate("purpose", SEL, -1);
    assert_eq!(estimate_columns(&r.row()), vec!["-", "-", "-", "-"]);
}

#[test]
fn an_estimate_for_another_selection_is_not_shown() {
    let r = Runs::new();
    r.estimate("purpose", "some-other-selection", 1);
    r.run("purpose", Some(SEL));
    assert_eq!(estimate_columns(&r.row()), vec!["-", "-", "-", "-"]);
}

#[test]
fn an_estimate_for_another_pass_is_not_shown() {
    let r = Runs::new();
    r.estimate("contract", SEL, 1);
    r.run("purpose", Some(SEL));
    assert_eq!(estimate_columns(&r.row()), vec!["-", "-", "-", "-"]);
}

#[test]
fn a_run_without_a_recorded_selection_has_no_estimate() {
    let r = Runs::new();
    r.estimate("purpose", SEL, 1);
    r.run("purpose", None);
    assert_eq!(estimate_columns(&r.row()), vec!["-", "-", "-", "-"]);
}

#[test]
fn each_run_is_paired_with_the_estimate_of_its_own_pass() {
    let r = Runs::new();
    r.estimate("purpose", SEL, 1);
    r.estimate("contract", SEL, 1);
    r.db.estimate_put(&EstimateRecord {
        corpus_id: "c".into(),
        pass: "contract".into(),
        selection: SEL.into(),
        created_at: (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        model: "claude-sonnet-5-5".into(),
        calls: 99,
        input_tokens: 1,
        output_tokens: 1,
        calibrated_from: Some(30),
    })
    .unwrap();
    r.run("purpose", Some(SEL));
    assert_eq!(estimate_columns(&r.row())[0], "14");
}

#[test]
fn the_limit_caps_the_number_of_runs_shown_and_none_prints_a_placeholder() {
    let r = Runs::new();
    assert!(runs_text("c", 20, &r.db).unwrap().contains("(none)"));
    r.run("purpose", None);
    r.run("contract", None);
    r.run("summarize", None);
    let out = runs_text("c", 2, &r.db).unwrap();
    assert_eq!(
        out.lines().count(),
        2 + 2,
        "header, rule and two runs: {out}"
    );
}

#[test]
fn a_subscription_run_shows_its_api_equivalent_cost() {
    let r = Runs::new();
    let id =
        r.db.run_start("c", "purpose", Some("claude-sonnet-5-5"))
            .unwrap();
    r.db.run_finish(
        &id,
        RunStatus::Completed,
        &PassStats {
            processed: 3,
            requests_made: Some(3),
            tokens_in: Some(1000),
            tokens_out: Some(200),
            cost_usd: None,
            equivalent_cost_usd: Some(1.5),
            ..Default::default()
        },
    )
    .unwrap();
    let out = runs_text("c", 20, &r.db).unwrap();
    assert!(out.contains("$1.50 (API-equivalent)"), "{out}");
}

// ── calli stale after a new run ──────────────────────────────────────────────

#[test]
fn stale_lists_the_entity_whose_observations_changed_and_shows_its_current_block() {
    let f = Fixture::new();
    f.add_weapon();
    f.register(&reaches_first_two());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();
    f.set_purpose_hash(&f.observed_hash());
    let passes = vec!["purpose".to_string()];
    let none: Vec<String> = vec![];

    let quiet = stale_text(CORP, &passes, &none, false, None, f.dyn_db()).unwrap();
    assert!(!quiet.contains("weapon"), "{quiet}");
    assert!(quiet.contains("purpose: 0 stale"), "{quiet}");

    f.register(&reaches_last());
    build_output(&f.dyn_db(), CORP, &f.config()).unwrap();

    let out = stale_text(CORP, &passes, &none, false, None, f.dyn_db()).unwrap();
    let line = out
        .lines()
        .find(|l| l.contains("weapon"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        line.contains("purpose") && line.contains("grounding changed"),
        "{line}"
    );
    assert!(out.contains("purpose: 1 stale"), "{out}");

    let why = stale_text(CORP, &passes, &none, false, Some("weapon"), f.dyn_db()).unwrap();
    assert!(why.contains("Current block:"), "{why}");
    assert!(
        why.contains("Observed in recorded runs (absence is not proof):"),
        "{why}"
    );
    assert!(why.contains("- blocks: 3 of 3 reached"), "{why}");
}

/// `weapon` (topic weapons, player-facing) and `armor` (topic pickups) in a
/// corpus whose snapshot was stored by hand.
fn topic_fixture() -> Fixture {
    let f = Fixture::new();
    for name in ["weapon", "armor"] {
        let loc = Location::new(CORP, format!("src/{name}.c"));
        f.db.chunk_upsert(&Chunk::new(
            CORP.into(),
            None,
            "function".into(),
            loc.clone(),
            format!("void {name}(void)\n{{\n  return;\n}}\n"),
        ))
        .unwrap();
        let mut e = Entity::new(
            format!("{CORP}:{name}"),
            CORP.into(),
            name.into(),
            "function".into(),
        );
        e.first_location = Some(loc);
        f.db.entity_upsert(&e).unwrap();
    }
    snap::Snap::new(CORP, &[])
        .routine(
            snap::R::new("weapon", 0x1000)
                .blocks(&[(0x1000, 0x100f, true)])
                .topics(&[("weapons", "fact")])
                .player_facing(),
        )
        .routine(
            snap::R::new("armor", 0x2000)
                .blocks(&[(0x2000, 0x200f, true)])
                .topics(&[("pickups", "edge")]),
        )
        .store(f.db.as_ref());
    f
}

fn stale_names(f: &Fixture, entities: &[&str]) -> anyhow::Result<Vec<String>> {
    let entities: Vec<String> = entities.iter().map(|s| s.to_string()).collect();
    let out = stale_text(
        CORP,
        &["purpose".to_string()],
        &entities,
        false,
        None,
        f.dyn_db(),
    )?;
    Ok(["weapon", "armor"]
        .iter()
        .filter(|n| out.lines().any(|l| l.contains(*n)))
        .map(|n| n.to_string())
        .collect())
}

#[test]
fn stale_entities_can_be_selected_by_knowledge_base_topic_and_player_facing() {
    let f = topic_fixture();
    assert_eq!(stale_names(&f, &[]).unwrap(), ["weapon", "armor"]);
    assert_eq!(stale_names(&f, &["kb-topic:weapons"]).unwrap(), ["weapon"]);
    assert_eq!(stale_names(&f, &["kb-topic:pickups"]).unwrap(), ["armor"]);
    assert_eq!(stale_names(&f, &["kb-player-facing"]).unwrap(), ["weapon"]);
    assert_eq!(
        stale_names(&f, &["kb-topic:pickups", "kb-topic:weapons"]).unwrap(),
        ["weapon", "armor"]
    );
}

#[test]
fn a_kb_clause_without_a_snapshot_tells_the_user_to_build_one() {
    let f = Fixture::new();
    f.add_weapon();
    let err = stale_names(&f, &["kb-topic:weapons"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("calli kb build"), "{err}");
}

// ── the run-control flags ────────────────────────────────────────────────────

#[test]
fn the_grounding_flag_accepts_observed_and_files_the_selection_under_a_digest() {
    let control = RunControl {
        entities: vec!["kb-topic:weapons".into()],
        grounding: Some("observed".into()),
        estimate: true,
        ..Default::default()
    };
    let mut opts = IndexOptions::default();
    control.apply(&mut opts).unwrap();

    assert_eq!(opts.grounding, Some(GroundingMode::Observed));
    assert!(opts.estimate);
    assert!(!opts.entity_filter.is_all());
    assert_eq!(
        opts.selection,
        Some(selection_digest(
            &["kb-topic:weapons".to_string()],
            Some("observed")
        ))
    );
}

#[test]
fn the_same_flags_give_the_same_selection_whatever_their_order() {
    let digest = |entities: &[&str], grounding: Option<&str>| {
        let control = RunControl {
            entities: entities.iter().map(|s| s.to_string()).collect(),
            grounding: grounding.map(String::from),
            ..Default::default()
        };
        let mut opts = IndexOptions::default();
        control.apply(&mut opts).unwrap();
        opts.selection.unwrap()
    };
    assert_eq!(
        digest(&["kb-topic:weapons", "kb-player-facing"], Some("observed")),
        digest(&["kb-player-facing", "kb-topic:weapons"], Some("observed"))
    );
    assert_ne!(digest(&[], None), digest(&[], Some("observed")));
    assert_ne!(
        digest(&["kb-topic:weapons"], None),
        digest(&["kb-topic:pickups"], None)
    );
}

#[test]
fn an_unknown_grounding_mode_is_refused_naming_observed() {
    let control = RunControl {
        grounding: Some("bogus".into()),
        ..Default::default()
    };
    let err = control
        .apply(&mut IndexOptions::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("observed"), "{err}");
}
