//! The calibrated `--estimate`: the estimate renders prompts in the selected
//! grounding mode, calibrates from the run log once enough completed calls
//! exist, records tokens on real runs, and is stored per pass and selection.
//! (The CLI's table and `inspect runs` are covered in the CLI crate.)
//!
//! Fictional platform `toy16`; no network, no real model.

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/observed_snapshot.rs"]
mod snap;
#[path = "common/propagation_adapter.rs"]
mod toy;
#[path = "common/propagation_world.rs"]
mod world;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use callimachus_core::indexing::entity_filter::EntityFilter;
use callimachus_core::indexing::estimate::{
    CALIBRATION_MIN_CALLS, Calibration, apply, calibration, selection_digest,
};
use callimachus_core::indexing::grounding::GroundingMode;
use callimachus_core::indexing::pipeline::{
    IndexOptions, IndexPipeline, IndexResult, PassEstimate,
};
use callimachus_core::storage::run_log::{EstimateRecord, PassStats, RunRecord};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Corpus, Pass, RunStatus};
use callimachus_llm::estimating::estimate_input_tokens;
use callimachus_llm::{
    CompletionRequest, CompletionResponse, DryRunProvider, EstimatingProvider, LlmError,
    LlmProvider, ProviderUsage,
};
use fixture::*;
use snap::{R, Snap};
use world::*;

/// The model name the estimating provider reports (the dry-run provider's).
const MODEL: &str = "dry-run";

// ── harness ──────────────────────────────────────────────────────────────────

struct Lab {
    db: Arc<SqliteBackend>,
    toy: Arc<toy::Toy>,
}

impl Lab {
    fn new() -> Self {
        Lab {
            db: propagation_world(),
            toy: toy::Toy::new(),
        }
    }

    fn pipeline(&self, llm: Arc<dyn LlmProvider>) -> IndexPipeline {
        IndexPipeline {
            db: self.db.clone(),
            adapter: self.toy.clone(),
            llm,
            embedder: None,
        }
    }

    /// An `--estimate` run of the purpose pass.
    async fn estimate_with(&self, tweak: impl FnOnce(&mut IndexOptions)) -> IndexResult {
        let llm: Arc<dyn LlmProvider> =
            Arc::new(EstimatingProvider::new(Arc::new(DryRunProvider::new()), 0));
        let mut opts = IndexOptions {
            passes: vec![Pass::Purpose],
            concurrency: Some(4),
            estimate: true,
            ..Default::default()
        };
        tweak(&mut opts);
        self.pipeline(llm)
            .run(&game_corpus(&self.db), opts)
            .await
            .unwrap()
    }

    async fn estimate(&self, mode: Option<GroundingMode>) -> PassEstimate {
        purpose(self.estimate_with(|o| o.grounding = mode).await)
    }

    /// Seed the run log with a completed run of `pass` on `model`.
    fn seed(&self, pass: &str, model: &str, status: RunStatus, stats: PassStats) {
        let id = self.db.run_start(GAME, pass, Some(model)).unwrap();
        self.db.run_finish(&id, status, &stats).unwrap();
    }
}

fn purpose(result: IndexResult) -> PassEstimate {
    result
        .estimates
        .into_iter()
        .find(|e| e.pass == "purpose")
        .expect("a purpose estimate")
}

fn used(requests: u64, tokens_in: u64, tokens_out: u64, estimated_in: u64) -> PassStats {
    PassStats {
        requests_made: Some(requests),
        tokens_in: Some(tokens_in),
        tokens_out: Some(tokens_out),
        estimated_input_tokens: Some(estimated_in),
        ..Default::default()
    }
}

fn runs(lab: &Lab) -> Vec<RunRecord> {
    lab.db.run_latest(GAME, 100).unwrap()
}

// ── the estimate follows the selected grounding mode ─────────────────────────

/// A snapshot that knows F1 and F2 only (and has a resolved run).
fn snapshot_of_f1_and_f2(db: &SqliteBackend) {
    Snap::new(GAME, &["play"])
        .routine(
            R::new(F1, 0x1000)
                .blocks(&[(0x1000, 0x1009, true), (0x100a, 0x1013, false)])
                .states(&["play"])
                .topics(&[("weapons", "fact")]),
        )
        .routine(R::new(F2, 0x2000).blocks(&[(0x2000, 0x201f, false)]))
        .store(db);
}

#[tokio::test]
async fn an_observed_estimate_has_more_input_tokens_than_the_full_one() {
    let lab = Lab::new();
    snapshot_of_f1_and_f2(&lab.db);

    let full = lab.estimate(Some(GroundingMode::Full)).await;
    let observed = lab.estimate(Some(GroundingMode::Observed)).await;

    assert_eq!(
        observed.calls, full.calls,
        "same prompts to send, bigger ones"
    );
    assert!(
        observed.raw_input_tokens > full.raw_input_tokens,
        "{} vs {}",
        observed.raw_input_tokens,
        full.raw_input_tokens
    );
    assert!(observed.input_tokens > full.input_tokens);
    // Two routines get lines of at least a sub-header and two lines each.
    assert!(observed.raw_input_tokens - full.raw_input_tokens >= 2 * 20);
    assert_eq!(observed.output_tokens, full.output_tokens);
}

#[tokio::test]
async fn the_default_estimate_of_a_corpus_with_a_snapshot_is_the_observed_one() {
    let lab = Lab::new();
    snapshot_of_f1_and_f2(&lab.db);
    let default = lab.estimate(None).await;
    let observed = lab.estimate(Some(GroundingMode::Observed)).await;
    assert_eq!(default.raw_input_tokens, observed.raw_input_tokens);
}

#[tokio::test]
async fn an_observed_estimate_equals_the_full_one_when_the_snapshot_adds_no_lines_for_the_selection()
 {
    let lab = Lab::new();
    snapshot_of_f1_and_f2(&lab.db);
    // F3 and F4 are not in the snapshot: nothing is observed about them.
    let only_f3_f4 = |mode| {
        let lab = &lab;
        async move {
            purpose(
                lab.estimate_with(|o| {
                    o.grounding = Some(mode);
                    o.entity_filter =
                        EntityFilter::parse(&[format!("id:{F3}"), format!("id:{F4}")]).unwrap();
                })
                .await,
            )
        }
    };

    let full = only_f3_f4(GroundingMode::Full).await;
    let observed = only_f3_f4(GroundingMode::Observed).await;

    assert_eq!(full.calls, 2);
    assert_eq!(observed.raw_input_tokens, full.raw_input_tokens);
    assert_eq!(observed.input_tokens, full.input_tokens);

    // Selecting a routine the snapshot knows brings the difference back.
    let f1_only = |mode| {
        let lab = &lab;
        async move {
            purpose(
                lab.estimate_with(|o| {
                    o.grounding = Some(mode);
                    o.entity_filter = EntityFilter::parse(&[format!("id:{F1}")]).unwrap();
                })
                .await,
            )
        }
    };
    assert!(
        f1_only(GroundingMode::Observed).await.raw_input_tokens
            > f1_only(GroundingMode::Full).await.raw_input_tokens
    );
}

#[tokio::test]
async fn an_observed_estimate_without_a_usable_snapshot_fails_rather_than_guessing() {
    let lab = Lab::new();
    let llm: Arc<dyn LlmProvider> =
        Arc::new(EstimatingProvider::new(Arc::new(DryRunProvider::new()), 0));
    let result = lab
        .pipeline(llm)
        .run(
            &game_corpus(&lab.db),
            IndexOptions {
                passes: vec![Pass::Purpose],
                estimate: true,
                grounding: Some(GroundingMode::Observed),
                ..Default::default()
            },
        )
        .await;
    let text = match result {
        Ok(r) => format!("ok: {} estimates", r.estimates.len()),
        Err(e) => e.to_string(),
    };
    assert!(text.contains("observed"), "{text}");
}

// ── calibration ──────────────────────────────────────────────────────────────

fn record(pass: &str, model: &str, status: &str, stats: PassStats) -> RunRecord {
    RunRecord {
        id: "id".into(),
        corpus_id: GAME.into(),
        pass: pass.into(),
        started_at: "2026-01-01T00:00:00+00:00".into(),
        finished_at: None,
        status: status.into(),
        stats,
        provider: Some(model.into()),
    }
}

fn completed(requests: u64, tokens_in: u64, tokens_out: u64, estimated: u64) -> RunRecord {
    record(
        "purpose",
        "m",
        "completed",
        used(requests, tokens_in, tokens_out, estimated),
    )
}

#[test]
fn calibration_waits_for_twenty_completed_calls() {
    assert_eq!(CALIBRATION_MIN_CALLS, 20);
    assert_eq!(
        calibration(&[completed(19, 1900, 950, 1000)], "purpose", "m"),
        None
    );
    let c = calibration(&[completed(20, 2000, 1000, 1000)], "purpose", "m").expect("20 is enough");
    assert_eq!(c.calls, 20);
}

#[test]
fn calibration_without_any_runs_is_none() {
    assert_eq!(calibration(&[], "purpose", "m"), None);
}

#[test]
fn calibration_adds_up_calls_across_runs_and_averages_over_all_of_them() {
    let runs = [
        completed(12, 1200, 600, 800), // 12 calls
        completed(8, 1800, 400, 400),  // 8 calls
    ];
    let c = calibration(&runs, "purpose", "m").expect("12 + 8 calls");
    assert_eq!(c.calls, 20);
    // mean output = (600 + 400) / 20; ratio = (1200 + 1800) / (800 + 400)
    assert_eq!(
        c,
        Calibration {
            calls: 20,
            mean_output_tokens: 50.0,
            input_ratio: 2.5,
        }
    );
}

#[test]
fn calibration_nineteen_plus_one_across_two_runs_is_enough() {
    let runs = [completed(19, 100, 100, 100), completed(1, 100, 100, 100)];
    assert!(calibration(&runs, "purpose", "m").is_some());
}

#[test]
fn calibration_ignores_runs_that_do_not_say_what_they_cost_or_are_not_completed() {
    let enough = completed(20, 2000, 1000, 1000);
    let noise = [
        record("purpose", "m", "failed", used(50, 1, 1, 1)),
        record("purpose", "m", "stopped", used(50, 1, 1, 1)),
        record("purpose", "m", "running", used(50, 1, 1, 1)),
        record("purpose", "m", "cancelled", used(50, 1, 1, 1)),
        record("contract", "m", "completed", used(50, 1, 1, 1)),
        record("purpose", "other-model", "completed", used(50, 1, 1, 1)),
        // No recorded tokens in or out.
        record(
            "purpose",
            "m",
            "completed",
            PassStats {
                requests_made: Some(50),
                tokens_in: None,
                tokens_out: Some(1),
                estimated_input_tokens: Some(1),
                ..Default::default()
            },
        ),
        record(
            "purpose",
            "m",
            "completed",
            PassStats {
                requests_made: Some(50),
                tokens_in: Some(1),
                tokens_out: None,
                estimated_input_tokens: Some(1),
                ..Default::default()
            },
        ),
        // No calls recorded, or none estimated.
        record("purpose", "m", "completed", used(0, 1, 1, 1)),
        record("purpose", "m", "completed", used(50, 1, 1, 0)),
        record(
            "purpose",
            "m",
            "completed",
            PassStats {
                requests_made: None,
                tokens_in: Some(1),
                tokens_out: Some(1),
                estimated_input_tokens: Some(1),
                ..Default::default()
            },
        ),
        record(
            "purpose",
            "m",
            "completed",
            PassStats {
                requests_made: Some(50),
                tokens_in: Some(1),
                tokens_out: Some(1),
                estimated_input_tokens: None,
                ..Default::default()
            },
        ),
    ];
    // Alone, the noise calibrates nothing.
    assert_eq!(calibration(&noise, "purpose", "m"), None);
    // Next to a good run, it changes nothing about the figures.
    let mut all: Vec<RunRecord> = noise.to_vec();
    all.push(enough.clone());
    assert_eq!(
        calibration(&all, "purpose", "m"),
        calibration(&[enough], "purpose", "m")
    );
}

#[test]
fn calibration_is_per_pass_and_per_model() {
    let runs = [
        record("purpose", "m", "completed", used(20, 2000, 1000, 1000)),
        record("contract", "m", "completed", used(30, 3000, 6000, 1000)),
        record("purpose", "n", "completed", used(25, 500, 2500, 1000)),
    ];
    assert_eq!(calibration(&runs, "purpose", "m").unwrap().calls, 20);
    assert_eq!(calibration(&runs, "contract", "m").unwrap().calls, 30);
    assert_eq!(calibration(&runs, "purpose", "n").unwrap().calls, 25);
    assert_eq!(calibration(&runs, "summarize", "m"), None);
    assert_eq!(calibration(&runs, "purpose", "nope"), None);
}

#[test]
fn calibration_reads_the_run_log_as_the_backend_stores_it() {
    let lab = Lab::new();
    lab.seed(
        "purpose",
        "m",
        RunStatus::Completed,
        used(20, 2000, 1000, 1000),
    );
    lab.seed("purpose", "m", RunStatus::Failed, used(99, 1, 1, 1));
    lab.seed("purpose", "x", RunStatus::Completed, used(99, 1, 1, 1));
    let c = calibration(&runs(&lab), "purpose", "m").expect("one usable run");
    assert_eq!(
        (c.calls, c.mean_output_tokens, c.input_ratio),
        (20, 50.0, 2.0)
    );
}

#[test]
fn applying_a_calibration_rescales_input_and_output_and_keeps_the_calls() {
    let mut e = PassEstimate {
        pass: "purpose".into(),
        model: "m".into(),
        entities: 7,
        calls: 10,
        input_tokens: 1234,
        output_tokens: 5000,
        raw_input_tokens: 1001,
        calibrated_from: None,
    };
    apply(
        &mut e,
        &Calibration {
            calls: 25,
            mean_output_tokens: 123.4,
            input_ratio: 1.25,
        },
    );
    assert_eq!(e.input_tokens, 1251, "round(1001 * 1.25) = round(1251.25)");
    assert_eq!(e.output_tokens, 1234, "round(10 * 123.4)");
    assert_eq!(e.calibrated_from, Some(25));
    assert_eq!((e.calls, e.entities, e.raw_input_tokens), (10, 7, 1001));
}

// ── through the pipeline ─────────────────────────────────────────────────────

#[tokio::test]
async fn an_estimate_is_uncalibrated_with_nineteen_recorded_calls_and_calibrated_with_twenty() {
    let lab = Lab::new();
    lab.seed(
        "purpose",
        MODEL,
        RunStatus::Completed,
        used(19, 3800, 2850, 1900),
    );

    let raw = lab.estimate(None).await;
    assert_eq!(raw.calibrated_from, None);
    assert_eq!(raw.model, MODEL);
    assert_eq!(
        raw.input_tokens, raw.raw_input_tokens,
        "no overhead, no calibration"
    );

    // One more completed call tips it over.
    lab.seed(
        "purpose",
        MODEL,
        RunStatus::Completed,
        used(1, 200, 150, 100),
    );
    let calibrated = lab.estimate(None).await;
    assert_eq!(calibrated.calibrated_from, Some(20));
    assert_eq!(
        calibrated.calls, raw.calls,
        "the number of calls is exact either way"
    );
    // Ratio (3800 + 200) / (1900 + 100) = 2.0; mean output (2850 + 150) / 20 = 150.
    assert_eq!(calibrated.raw_input_tokens, raw.raw_input_tokens);
    assert_eq!(calibrated.input_tokens, 2 * raw.raw_input_tokens);
    assert_eq!(calibrated.output_tokens, calibrated.calls * 150);
}

#[tokio::test]
async fn recorded_calls_of_another_model_or_pass_do_not_calibrate_the_estimate() {
    let lab = Lab::new();
    lab.seed(
        "purpose",
        "some-other-model",
        RunStatus::Completed,
        used(40, 1, 1, 1),
    );
    lab.seed("contract", MODEL, RunStatus::Completed, used(40, 1, 1, 1));
    lab.seed("purpose", MODEL, RunStatus::Failed, used(40, 1, 1, 1));
    assert_eq!(lab.estimate(None).await.calibrated_from, None);
}

#[tokio::test]
async fn an_estimate_leaves_no_run_in_the_log() {
    let lab = Lab::new();
    lab.estimate(None).await;
    assert!(runs(&lab).is_empty());
}

// ── what a real run records ──────────────────────────────────────────────────

/// Reports fixed token usage per call and remembers the prompts it was sent.
struct Metered {
    prompts: Mutex<Vec<String>>,
    calls: AtomicU64,
}

const IN_PER_CALL: u32 = 100;
const OUT_PER_CALL: u32 = 40;

#[async_trait::async_trait]
impl LlmProvider for Metered {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().unwrap().push(req.prompt);
        Ok(CompletionResponse {
            text: "[metered]".into(),
            input_tokens: IN_PER_CALL,
            output_tokens: OUT_PER_CALL,
            model_used: "metered".into(),
        })
    }
    fn name(&self) -> &str {
        "metered"
    }
    fn supports_parallel(&self) -> bool {
        true
    }
    fn usage(&self) -> ProviderUsage {
        let n = self.calls.load(Ordering::SeqCst);
        ProviderUsage {
            input_tokens: n * u64::from(IN_PER_CALL),
            output_tokens: n * u64::from(OUT_PER_CALL),
            calls: n,
            ..ProviderUsage::default()
        }
    }
    fn reset_usage(&self) {}
}

#[tokio::test]
async fn a_real_run_records_its_calls_tokens_predicted_input_and_selection() {
    let lab = Lab::new();
    let provider = Arc::new(Metered {
        prompts: Mutex::new(vec![]),
        calls: AtomicU64::new(0),
    });

    lab.pipeline(provider.clone())
        .run(
            &game_corpus(&lab.db),
            IndexOptions {
                passes: vec![Pass::Purpose],
                concurrency: Some(2),
                selection: Some("sel-one".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let run = runs(&lab)
        .into_iter()
        .find(|r| r.pass == "purpose")
        .expect("a purpose run");
    let s = &run.stats;
    assert_eq!(run.status, "completed");
    assert_eq!(run.provider.as_deref(), Some("metered"));
    assert_eq!(s.requests_made, Some(4));
    assert_eq!(s.tokens_in, Some(4 * u64::from(IN_PER_CALL)));
    assert_eq!(s.tokens_out, Some(4 * u64::from(OUT_PER_CALL)));
    let predicted: u64 = provider
        .prompts
        .lock()
        .unwrap()
        .iter()
        .map(|p| estimate_input_tokens(p.len(), 0))
        .sum();
    assert_eq!(s.estimated_input_tokens, Some(predicted));
    assert!(predicted > 0);
    assert_eq!(s.selection.as_deref(), Some("sel-one"));
}

#[tokio::test]
async fn a_run_without_a_selection_records_none() {
    let lab = Lab::new();
    let provider = Arc::new(Metered {
        prompts: Mutex::new(vec![]),
        calls: AtomicU64::new(0),
    });
    lab.pipeline(provider)
        .run(
            &game_corpus(&lab.db),
            IndexOptions {
                passes: vec![Pass::Purpose],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let run = runs(&lab)
        .into_iter()
        .find(|r| r.pass == "purpose")
        .unwrap();
    assert_eq!(run.stats.selection, None);
    assert_eq!(run.stats.requests_made, Some(4));
}

#[tokio::test]
async fn real_runs_feed_the_next_estimate_once_there_are_enough_calls() {
    // Twenty functions: one real run makes twenty calls.
    let lab = Lab::new();
    for i in 0..16u64 {
        let name = format!("FUN_{:08x}", 0x6000 + i * 0x10);
        add_function_with_source(
            lab.db.as_ref(),
            &name,
            Some(0x6000 + i * 0x10),
            &format!("void {name}(void)\n{{\n  return;\n}}\n"),
        );
    }
    let provider = Arc::new(Metered {
        prompts: Mutex::new(vec![]),
        calls: AtomicU64::new(0),
    });
    lab.pipeline(provider.clone())
        .run(
            &game_corpus(&lab.db),
            IndexOptions {
                passes: vec![Pass::Purpose],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let calls_logged: u64 = runs(&lab)
        .iter()
        .filter(|r| r.pass == "purpose")
        .map(|r| r.stats.requests_made.unwrap_or(0))
        .sum();
    assert_eq!(calls_logged, 20);

    // The estimate for the same model, on a corpus with more to do.
    add_function_with_source(
        lab.db.as_ref(),
        "FUN_00009000",
        Some(0x9000),
        "void FUN_00009000(void)\n{\n  return;\n}\n",
    );
    let llm: Arc<dyn LlmProvider> = Arc::new(EstimatingProvider::new(provider.clone(), 0));
    let e = purpose(
        lab.pipeline(llm)
            .run(
                &game_corpus(&lab.db),
                IndexOptions {
                    passes: vec![Pass::Purpose],
                    estimate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
    );
    assert_eq!(e.model, "metered");
    assert_eq!(e.calls, 1, "only the new function would be derived");
    assert_eq!(e.calibrated_from, Some(20));
    // Every real call reported exactly 40 output tokens.
    assert_eq!(e.output_tokens, u64::from(OUT_PER_CALL));
}

// ── the stored estimate ──────────────────────────────────────────────────────

#[tokio::test]
async fn an_estimate_with_a_selection_is_stored_and_a_later_one_for_the_same_selection_replaces_it()
{
    let lab = Lab::new();
    assert!(lab.db.estimate_list(GAME).unwrap().is_empty());

    let first = purpose(
        lab.estimate_with(|o| o.selection = Some("sel-a".into()))
            .await,
    );
    let rows = lab.db.estimate_list(GAME).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (
            row.corpus_id.as_str(),
            row.pass.as_str(),
            row.selection.as_str(),
            row.model.as_str()
        ),
        (GAME, "purpose", "sel-a", MODEL)
    );
    assert_eq!(
        (
            row.calls,
            row.input_tokens,
            row.output_tokens,
            row.calibrated_from
        ),
        (first.calls, first.input_tokens, first.output_tokens, None)
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(&row.created_at).is_ok(),
        "{}",
        row.created_at
    );

    // The corpus grows by a function: the next estimate for the same selection
    // replaces the stored one.
    add_function_with_source(
        lab.db.as_ref(),
        "FUN_00005000",
        Some(0x5000),
        "void FUN_00005000(void)\n{\n  return;\n}\n",
    );
    let second = purpose(
        lab.estimate_with(|o| o.selection = Some("sel-a".into()))
            .await,
    );
    assert_eq!(second.calls, first.calls + 1);
    let rows = lab.db.estimate_list(GAME).unwrap();
    assert_eq!(rows.len(), 1, "replaced, not added");
    assert_eq!(rows[0].calls, second.calls);
    assert!(rows[0].created_at >= row.created_at);
}

#[tokio::test]
async fn estimates_for_other_selections_are_kept_apart() {
    let lab = Lab::new();
    lab.estimate_with(|o| o.selection = Some("sel-a".into()))
        .await;
    lab.estimate_with(|o| o.selection = Some("sel-b".into()))
        .await;
    let mut selections: Vec<String> = lab
        .db
        .estimate_list(GAME)
        .unwrap()
        .into_iter()
        .map(|e| e.selection)
        .collect();
    selections.sort();
    assert_eq!(selections, ["sel-a", "sel-b"]);
}

#[tokio::test]
async fn an_estimate_without_a_selection_stores_nothing() {
    let lab = Lab::new();
    lab.estimate_with(|_| {}).await;
    assert!(lab.db.estimate_list(GAME).unwrap().is_empty());
}

#[tokio::test]
async fn a_calibrated_estimate_is_stored_with_what_it_was_calibrated_from() {
    let lab = Lab::new();
    lab.seed(
        "purpose",
        MODEL,
        RunStatus::Completed,
        used(20, 2000, 1000, 1000),
    );
    lab.estimate_with(|o| o.selection = Some("sel-a".into()))
        .await;
    assert_eq!(
        lab.db.estimate_list(GAME).unwrap()[0].calibrated_from,
        Some(20)
    );
}

// ── the estimate log in storage (migration 022) ──────────────────────────────

fn row(corpus: &str, pass: &str, selection: &str, at: &str, calls: u64) -> EstimateRecord {
    EstimateRecord {
        corpus_id: corpus.into(),
        pass: pass.into(),
        selection: selection.into(),
        created_at: at.into(),
        model: "m".into(),
        calls,
        input_tokens: calls * 10,
        output_tokens: calls * 5,
        calibrated_from: None,
    }
}

#[test]
fn the_estimate_log_round_trips_replaces_and_lists_newest_first() {
    let db = SqliteBackend::open_in_memory().unwrap();
    for id in ["c1", "c2"] {
        db.corpus_insert(&Corpus::new(
            id.into(),
            id.into(),
            "code".into(),
            "/tmp".into(),
        ))
        .unwrap();
    }
    assert!(db.estimate_list("c1").unwrap().is_empty());

    let a = row("c1", "purpose", "sel", "2026-01-01T00:00:00+00:00", 3);
    let b = EstimateRecord {
        calibrated_from: Some(42),
        ..row("c1", "contract", "sel", "2026-01-02T00:00:00+00:00", 4)
    };
    db.estimate_put(&a).unwrap();
    db.estimate_put(&b).unwrap();
    db.estimate_put(&row("c2", "purpose", "sel", "2026-01-03T00:00:00+00:00", 9))
        .unwrap();

    assert_eq!(db.estimate_list("c1").unwrap(), vec![b.clone(), a.clone()]);
    assert_eq!(db.estimate_list("c2").unwrap().len(), 1);

    // Same corpus, pass and selection: replaced.
    let a2 = row("c1", "purpose", "sel", "2026-01-04T00:00:00+00:00", 7);
    db.estimate_put(&a2).unwrap();
    assert_eq!(db.estimate_list("c1").unwrap(), vec![a2, b]);

    // Deleting a corpus takes its estimates with it.
    db.corpus_delete("c1").unwrap();
    assert!(db.estimate_list("c1").unwrap().is_empty());
    assert_eq!(db.estimate_list("c2").unwrap().len(), 1);
}

// ── the selection digest ─────────────────────────────────────────────────────

fn digest(entities: &[&str], grounding: Option<&str>) -> String {
    let e: Vec<String> = entities.iter().map(|s| s.to_string()).collect();
    selection_digest(&e, grounding)
}

#[test]
fn the_selection_digest_does_not_depend_on_the_order_of_the_entity_specs() {
    assert_eq!(
        digest(&["kb-topic:weapons", "name:FUN_*"], None),
        digest(&["name:FUN_*", "kb-topic:weapons"], None)
    );
}

#[test]
fn the_selection_digest_changes_with_the_grounding_flag_and_the_selection() {
    let base = digest(&["kb-topic:weapons"], None);
    assert_ne!(base, digest(&["kb-topic:weapons"], Some("full")));
    assert_ne!(
        digest(&["kb-topic:weapons"], Some("full")),
        digest(&["kb-topic:weapons"], Some("observed"))
    );
    assert_ne!(base, digest(&["kb-topic:pickups"], None));
    assert_ne!(base, digest(&[], None));
    assert_ne!(
        digest(&["kb-topic:weapons"], None),
        digest(&["kb-topic:weapons", "kb-player-facing"], None)
    );
}

#[test]
fn the_selection_digest_is_stable_and_short_enough_to_print() {
    let d = digest(&["kb-topic:weapons"], Some("observed"));
    assert_eq!(d, digest(&["kb-topic:weapons"], Some("observed")));
    assert!(
        !d.is_empty() && d.len() <= 32 && d.chars().all(|c| c.is_ascii_hexdigit()),
        "{d}"
    );
}
