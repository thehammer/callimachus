//! Behavioural tests for fact propagation: an artifact (summary, purpose,
//! contract) records the hash of the grounding it was made with, and a pass
//! re-derives exactly the entities whose current grounding differs.
//!
//! The story: a changed fact changes the verified-context block of the
//! entities that touch it (readers and writers of a variable, direct callers of
//! a routine, functions that access a layout field) and of nobody else, so
//! `find_stale` lists exactly those, the next pass makes exactly that many LLM
//! calls, and the run after that makes none. LLM-generated text is not part of
//! a grounding, so nothing cascades through it.
//!
//! Fictional platform `toy16`; see `common/propagation_world.rs` for the four
//! functions and who touches what. The passes run against a small test adapter
//! (the code adapter dev-depends on core) and `DryRunProvider`, whose call
//! counter is the observable "LLM calls".

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/propagation_adapter.rs"]
mod toy;
#[path = "common/propagation_world.rs"]
mod world;

use std::sync::Arc;

use callimachus_core::adapter::SourceAdapter;
use callimachus_core::indexing::change_manifest::ChangeManifest;
use callimachus_core::indexing::entity_filter::EntityFilter;
use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline, IndexResult};
use callimachus_core::indexing::staleness::{StaleEntry, StalePass, StaleReason, find_stale};
use callimachus_core::storage::run_log::PassStats;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{EntityPurpose, Pass, SummaryTargetKind};
use callimachus_llm::{DryRunProvider, EstimatingProvider, LlmProvider};
use fixture::*;
use serde_json::json;
use toy::{CORPUS, Toy};
use world::*;

// ── harness ──────────────────────────────────────────────────────────────────

fn pass_of(sp: StalePass) -> Pass {
    match sp {
        StalePass::Summarize => Pass::Summarize,
        StalePass::Purpose => Pass::Purpose,
        StalePass::Contract => Pass::Contract,
    }
}

/// What one pipeline run did, as observed from outside.
struct Outcome {
    stats: PassStats,
    /// LLM calls the run made.
    calls: u64,
    /// Entities the adapter was asked to derive (corpus-level summary left out).
    derived: Vec<String>,
}

struct Lab {
    db: Arc<SqliteBackend>,
    toy: Arc<Toy>,
    llm: Arc<DryRunProvider>,
}

impl Lab {
    fn new() -> Self {
        Self::with(propagation_world())
    }

    fn with(db: Arc<SqliteBackend>) -> Self {
        Self {
            db,
            toy: Toy::new(),
            llm: Arc::new(DryRunProvider::new()),
        }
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

    async fn run_with(&self, pass: Pass, tweak: impl FnOnce(&mut IndexOptions)) -> Outcome {
        self.toy.clear();
        let before = self.llm.call_count();
        let mut opts = IndexOptions {
            passes: vec![pass.clone()],
            concurrency: Some(4),
            ..Default::default()
        };
        tweak(&mut opts);
        let result = self
            .pipeline(self.llm.clone())
            .run(&game_corpus(&self.db), opts)
            .await
            .unwrap();
        let calls = self.llm.call_count() - before;
        let name = pass.to_string();
        let stats = result
            .runs
            .iter()
            .find(|r| r.pass == name)
            .unwrap_or_else(|| panic!("no run record for {name}"))
            .stats
            .clone();
        let mut derived = self.toy.take(&name);
        derived.retain(|d| d != CORPUS);
        Outcome {
            stats,
            calls,
            derived,
        }
    }

    async fn run(&self, sp: StalePass) -> Outcome {
        self.run_with(pass_of(sp), |_| {}).await
    }

    /// An `--estimate` run of one pass: what it reports; nothing is sent.
    async fn estimate(&self, pass: Pass) -> IndexResult {
        let llm: Arc<dyn LlmProvider> = Arc::new(EstimatingProvider::new(self.llm.clone(), 0));
        self.pipeline(llm)
            .run(
                &game_corpus(&self.db),
                IndexOptions {
                    passes: vec![pass],
                    concurrency: Some(4),
                    estimate: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    }

    fn stale_with(
        &self,
        passes: &[StalePass],
        filter: &EntityFilter,
        mode: Option<GroundingMode>,
    ) -> Vec<StaleEntry> {
        find_stale(
            &self.dyn_db(),
            &game_corpus(&self.db),
            self.adapter(),
            passes,
            filter,
            mode,
        )
        .unwrap()
    }

    fn stale(&self, passes: &[StalePass]) -> Vec<StaleEntry> {
        self.stale_with(passes, &EntityFilter::All, None)
    }

    /// Sorted names of the entities stale for `sp`.
    fn stale_names(&self, sp: StalePass) -> Vec<String> {
        names(&self.stale(&[sp]), sp)
    }

    /// The grounding hash stored on the artifact: `None` when there is no
    /// artifact, `Some(None)` for a NULL hash.
    fn stored_hash(&self, sp: StalePass, function: &str) -> Option<Option<String>> {
        let id = function_id(function);
        match sp {
            StalePass::Purpose => self
                .db
                .purpose_get(GAME, &id)
                .unwrap()
                .map(|p| p.grounding_hash),
            StalePass::Contract => self
                .db
                .contract_get(GAME, &id)
                .unwrap()
                .map(|c| c.grounding_hash),
            StalePass::Summarize => {
                let chunk_id = self.chunk_of(function).0;
                self.db
                    .summary_get(GAME, &SummaryTargetKind::Chunk, &chunk_id)
                    .unwrap()
                    .map(|s| s.grounding_hash)
            }
        }
    }

    /// `(chunk id, content)` of a function's source chunk.
    fn chunk_of(&self, function: &str) -> (String, String) {
        let e = self
            .db
            .entity_get_by_id(&function_id(function))
            .unwrap()
            .unwrap();
        let chunk = self
            .db
            .chunk_get_by_uri(&e.first_location.unwrap().uri())
            .unwrap()
            .unwrap();
        (chunk.id, chunk.content)
    }

    /// The artifact hash the passes would stamp on `function` right now.
    fn current_hash(&self, function: &str) -> String {
        let corpus = game_corpus(&self.db);
        let ctx = GroundingContext::load(self.dyn_db(), &corpus, self.adapter(), None).unwrap();
        let entity = self
            .db
            .entity_get_by_id(&function_id(function))
            .unwrap()
            .unwrap();
        let (_, content) = self.chunk_of(function);
        ctx.build_for(&entity, &content)
            .unwrap()
            .artifact_hash()
            .to_string()
    }

    /// Overwrite the hash recorded on an existing artifact.
    fn set_hash(&self, sp: StalePass, function: &str, hash: Option<&str>) {
        let id = function_id(function);
        let hash = hash.map(String::from);
        match sp {
            StalePass::Purpose => {
                let mut p = self.db.purpose_get(GAME, &id).unwrap().unwrap();
                p.grounding_hash = hash;
                self.db.purpose_upsert(&p).unwrap();
            }
            StalePass::Contract => {
                let mut c = self.db.contract_get(GAME, &id).unwrap().unwrap();
                c.grounding_hash = hash;
                self.db.contract_upsert(&c).unwrap();
            }
            StalePass::Summarize => {
                let chunk_id = self.chunk_of(function).0;
                let mut s = self
                    .db
                    .summary_get(GAME, &SummaryTargetKind::Chunk, &chunk_id)
                    .unwrap()
                    .unwrap();
                s.grounding_hash = hash;
                self.db.summary_upsert(&s).unwrap();
            }
        }
    }
}

fn names(entries: &[StaleEntry], sp: StalePass) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .filter(|e| e.pass == sp)
        .map(|e| e.entity_name.clone())
        .collect();
    out.sort();
    out
}

fn strs(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn estimate_of(
    result: &IndexResult,
    pass: &str,
) -> callimachus_core::indexing::pipeline::PassEstimate {
    result
        .estimates
        .iter()
        .find(|e| e.pass == pass)
        .unwrap_or_else(|| panic!("no estimate for {pass}"))
        .clone()
}

/// A test body that runs once per pass (summarize, purpose, contract).
macro_rules! for_each_pass {
    ($test:ident => $case:ident) => {
        mod $test {
            use super::*;

            #[tokio::test]
            async fn summarize() {
                $case(StalePass::Summarize).await
            }

            #[tokio::test]
            async fn purpose() {
                $case(StalePass::Purpose).await
            }

            #[tokio::test]
            async fn contract() {
                $case(StalePass::Contract).await
            }
        }
    };
}

// ── names and labels ─────────────────────────────────────────────────────────

#[test]
fn passes_and_reasons_have_stable_names_for_the_cli() {
    assert_eq!(StalePass::Summarize.name(), "summarize");
    assert_eq!(StalePass::Purpose.name(), "purpose");
    assert_eq!(StalePass::Contract.name(), "contract");
    assert_eq!(StaleReason::GroundingChanged.label(), "grounding changed");
    assert_eq!(StaleReason::NoArtifact.label(), "no artifact");
}

#[test]
fn run_stats_written_before_restaled_existed_still_load() {
    let old = r#"{"processed":3,"skipped":1,"failed":0,"errors":[]}"#;
    let stats: PassStats = serde_json::from_str(old).unwrap();
    assert_eq!(stats.restaled, 0);
    assert_eq!(stats.processed, 3);
}

// ── 1. unchanged facts: nothing is re-derived ────────────────────────────────

async fn case_second_run_is_free(sp: StalePass) {
    let lab = Lab::new();

    let first = lab.run(sp).await;
    assert_eq!(
        first.derived,
        strs(&ALL_FUNCTIONS),
        "first run derives all four"
    );
    assert_eq!(first.calls, 4 + u64::from(sp == StalePass::Summarize));
    assert_eq!(
        first.stats.restaled, 0,
        "nothing existed, so nothing is re-derived"
    );

    let second = lab.run(sp).await;
    assert!(second.derived.is_empty(), "{:?}", second.derived);
    assert_eq!(second.calls, 0);
    assert_eq!(second.stats.restaled, 0);
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(a_second_run_over_unchanged_facts_makes_no_llm_calls => case_second_run_is_free);

async fn case_hashes_are_recorded(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    // FUN_00001000 has no verified context yet: the empty grounding is recorded
    // as "", not left NULL.
    assert_eq!(lab.stored_hash(sp, F1), Some(Some(String::new())));
    for f in [F2, F3, F4] {
        let stored = lab
            .stored_hash(sp, f)
            .expect("artifact")
            .expect("hash recorded");
        assert!(!stored.is_empty(), "{f} has verified context");
        assert_eq!(stored, lab.current_hash(f), "{f}");
    }
}
for_each_pass!(artifacts_record_the_hash_of_the_grounding_they_were_made_with => case_hashes_are_recorded);

// ── 2. a fact on a variable re-derives its readers and writers ───────────────

async fn case_variable_fact(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);

    let stale = lab.stale(&[sp]);
    assert_eq!(names(&stale, sp), strs(&[F1]));
    let entry = &stale[0];
    assert_eq!(entry.pass, sp);
    assert_eq!(entry.entity_id, function_id(F1));
    assert_eq!(entry.reason, StaleReason::GroundingChanged);
    assert!(
        entry.grounding.block.contains("Frame counter"),
        "{}",
        entry.grounding.block
    );

    let run = lab.run(sp).await;
    assert_eq!(run.derived, strs(&[F1]));
    assert_eq!(run.calls, 1);
    assert_eq!(run.stats.restaled, 1);

    let stored = lab
        .stored_hash(sp, F1)
        .unwrap()
        .expect("a hash is recorded now");
    assert!(!stored.is_empty());
    assert_eq!(stored, lab.current_hash(F1));
    assert!(lab.stale(&[sp]).is_empty());

    let again = lab.run(sp).await;
    assert!(again.derived.is_empty());
    assert_eq!(again.calls, 0);
    assert_eq!(again.stats.restaled, 0);
}
for_each_pass!(a_fact_on_a_variable_rederives_only_the_function_that_writes_it => case_variable_fact);

#[tokio::test]
async fn a_fact_on_a_variable_rederives_every_reader_and_writer() {
    // The version port is read by FUN_00003000 and FUN_00004000.
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;

    import_facts(
        &lab.db,
        REF,
        vec![var_fact(
            "io.version",
            "Version and region port",
            "confirmed",
            "0xA10001",
            "io",
        )],
    );

    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F3, F4]));
    let run = lab.run(StalePass::Purpose).await;
    assert_eq!(run.derived, strs(&[F3, F4]));
    assert_eq!(run.stats.restaled, 2);
}

// ── 3. a fact on a routine re-derives it and its direct callers ──────────────

async fn case_routine_fact(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    import_facts(
        &lab.db,
        GAME,
        vec![routine_fact("decompress a blob into RAM")],
    );

    // The routine itself (its own role) and its direct caller (a callee line).
    assert_eq!(lab.stale_names(sp), strs(&[F1, F4]));

    let run = lab.run(sp).await;
    assert_eq!(run.derived, strs(&[F1, F4]));
    assert_eq!(run.calls, 2);
    assert_eq!(run.stats.restaled, 2);
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(a_routine_fact_rederives_the_routine_and_its_direct_callers_only => case_routine_fact);

// ── 4. a layout field change re-derives only the functions touching it ───────

async fn case_layout_rename(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    // Rename the field at 0x20; only FUN_00002000 accesses it.
    import_facts(&lab.db, GAME, vec![layout_with_y("ypos")]);

    let stale = lab.stale(&[sp]);
    assert_eq!(names(&stale, sp), strs(&[F2]));
    assert!(
        stale[0].grounding.block.contains("obj.ypos"),
        "{}",
        stale[0].grounding.block
    );

    let run = lab.run(sp).await;
    assert_eq!(run.derived, strs(&[F2]));
    assert_eq!(run.stats.restaled, 1);
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(renaming_a_layout_field_rederives_only_the_functions_that_access_it => case_layout_rename);

async fn case_layout_field_nobody_touches(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    let mut layout = layout_with_y("y");
    layout["data"]["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "offset": "0x30", "name": "z", "type": "s16",
            "summary": "z position, whole pixels", "confidence": "confirmed"
        }));
    import_facts(&lab.db, GAME, vec![layout]);

    assert!(lab.stale(&[sp]).is_empty());
    let run = lab.run(sp).await;
    assert_eq!(run.calls, 0);
}
for_each_pass!(adding_a_layout_field_no_function_accesses_rederives_nothing => case_layout_field_nobody_touches);

// ── 5. identical re-import and retraction ────────────────────────────────────

async fn case_identical_reimport(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;
    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);
    lab.run(sp).await;

    // The same records again: no scholion is appended, so nothing changes.
    import_facts(&lab.db, GAME, baseline_game_facts());
    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);

    assert!(lab.stale(&[sp]).is_empty());
    let run = lab.run(sp).await;
    assert_eq!(run.calls, 0);
    assert_eq!(run.stats.restaled, 0);
}
for_each_pass!(reimporting_identical_facts_makes_nothing_stale => case_identical_reimport);

async fn case_retraction(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;
    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);
    lab.run(sp).await;
    assert!(
        lab.stored_hash(sp, F1)
            .unwrap()
            .is_some_and(|h| !h.is_empty())
    );

    // An import that no longer lists var.counter, with --prune, retracts it.
    import_pruning(&lab.db, baseline_game_facts());

    // Its only writer is grounded differently again (back to nothing).
    assert_eq!(lab.stale_names(sp), strs(&[F1]));

    // The artifact is re-stamped. The old empty-grounding result may come
    // from the Layer-2 cache, so the number of LLM calls is not asserted.
    let run = lab.run(sp).await;
    assert_eq!(run.stats.restaled, 1);
    assert_eq!(lab.stored_hash(sp, F1), Some(Some(String::new())));
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(retracting_a_fact_rederives_the_entities_that_relied_on_it => case_retraction);

// ── never indexed, other models, missing hashes ──────────────────────────────

#[test]
fn before_any_pass_has_run_every_candidate_has_no_artifact() {
    let lab = Lab::new();
    let all = [
        StalePass::Summarize,
        StalePass::Purpose,
        StalePass::Contract,
    ];
    let stale = lab.stale(&all);

    for sp in all {
        assert_eq!(names(&stale, sp), strs(&ALL_FUNCTIONS), "{sp:?}");
    }
    assert_eq!(stale.len(), 12);
    assert!(stale.iter().all(|e| e.reason == StaleReason::NoArtifact));
}

#[tokio::test]
async fn only_the_passes_that_have_not_run_report_no_artifact() {
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;
    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);

    let stale = lab.stale(&[
        StalePass::Summarize,
        StalePass::Purpose,
        StalePass::Contract,
    ]);
    let reason_of = |sp: StalePass| -> Vec<StaleReason> {
        stale
            .iter()
            .filter(|e| e.pass == sp)
            .map(|e| e.reason)
            .collect()
    };
    assert_eq!(
        reason_of(StalePass::Purpose),
        vec![StaleReason::GroundingChanged]
    );
    assert_eq!(
        reason_of(StalePass::Contract),
        vec![StaleReason::NoArtifact; 4]
    );
    assert_eq!(
        reason_of(StalePass::Summarize),
        vec![StaleReason::NoArtifact; 4]
    );
}

#[tokio::test]
async fn an_artifact_from_any_model_with_a_matching_hash_keeps_the_entity_up_to_date() {
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;
    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);
    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F1]));

    lab.db
        .purpose_upsert(&EntityPurpose {
            entity_id: function_id(F1),
            corpus_id: GAME.into(),
            purpose: "made by another model".into(),
            model: "some-other-model".into(),
            model_tier: "unknown".into(),
            generated_at: "2026-01-01T00:00:00Z".into(),
            provenance: None,
            grounding_hash: Some(lab.current_hash(F1)),
        })
        .unwrap();

    assert!(lab.stale(&[StalePass::Purpose]).is_empty());
}

#[tokio::test]
async fn an_artifact_without_a_recorded_hash_counts_as_made_without_grounding() {
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;

    // FUN_00001000 has no verified context: a NULL hash is as good as "".
    lab.set_hash(StalePass::Purpose, F1, None);
    assert!(lab.stale(&[StalePass::Purpose]).is_empty());

    // FUN_00003000 has context a NULL-hash artifact cannot have been made with.
    lab.set_hash(StalePass::Purpose, F3, None);
    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F3]));
}

#[tokio::test]
async fn the_stale_entry_carries_the_hash_the_artifact_was_made_with() {
    let lab = Lab::new();
    lab.run(StalePass::Contract).await;
    lab.set_hash(StalePass::Contract, F3, Some("an-older-grounding"));

    let stale = lab.stale(&[StalePass::Contract]);
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].entity_name, F3);
    assert_eq!(stale[0].old_hash.as_deref(), Some("an-older-grounding"));
    assert!(!stale[0].grounding.block.is_empty());
}

#[tokio::test]
async fn the_entity_filter_narrows_what_is_listed() {
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;
    import_facts(
        &lab.db,
        GAME,
        vec![routine_fact("decompress a blob into RAM")],
    );
    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F1, F4]));

    let filter = EntityFilter::build(&["name:FUN_00001*"], GAME, lab.db.as_ref()).unwrap();
    let stale = lab.stale_with(&[StalePass::Purpose], &filter, None);
    assert_eq!(names(&stale, StalePass::Purpose), strs(&[F1]));
}

// ── no transitive cascade ────────────────────────────────────────────────────

#[tokio::test]
async fn a_changed_purpose_text_does_not_make_its_callers_stale() {
    let lab = Lab::new();
    for sp in [
        StalePass::Summarize,
        StalePass::Purpose,
        StalePass::Contract,
    ] {
        lab.run(sp).await;
    }

    // FUN_00001000 is re-derived with different words (as if its source and
    // facts had been re-read): LLM text is not part of anyone's grounding.
    let mut p = lab.db.purpose_get(GAME, &function_id(F1)).unwrap().unwrap();
    p.purpose = "an entirely different explanation".into();
    lab.db.purpose_upsert(&p).unwrap();

    assert!(
        lab.stale(&[
            StalePass::Summarize,
            StalePass::Purpose,
            StalePass::Contract
        ])
        .is_empty()
    );
}

// ── --full ───────────────────────────────────────────────────────────────────

async fn case_full_ignores_hashes(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;
    for f in ALL_FUNCTIONS {
        lab.set_hash(sp, f, Some("not-the-current-grounding"));
    }
    assert_eq!(lab.stale_names(sp), strs(&ALL_FUNCTIONS));

    let full = lab.run_with(pass_of(sp), |o| o.full = true).await;

    assert_eq!(full.stats.skipped, 0, "--full skips nothing");
    assert_eq!(
        full.stats.restaled, 0,
        "--full is not a staleness re-derivation"
    );
    for f in ALL_FUNCTIONS {
        assert_eq!(
            lab.stored_hash(sp, f),
            Some(Some(lab.current_hash(f))),
            "{f}"
        );
    }
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(full_rederives_everything_regardless_of_hashes => case_full_ignores_hashes);

async fn case_mismatch_without_full_is_counted(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;
    lab.set_hash(sp, F2, Some("not-the-current-grounding"));

    let run = lab.run(sp).await;

    assert_eq!(run.stats.restaled, 1);
    assert_eq!(lab.stored_hash(sp, F2), Some(Some(lab.current_hash(F2))));
    assert!(lab.stale(&[sp]).is_empty());
}
for_each_pass!(an_artifact_with_a_different_hash_is_rederived_and_counted_as_restaled => case_mismatch_without_full_is_counted);

// ── --grounding none over an already grounded corpus ─────────────────────────

#[tokio::test]
async fn artifacts_made_with_grounding_are_stale_relative_to_no_grounding() {
    let lab = Lab::new();
    lab.run(StalePass::Purpose).await;

    // By default (facts exist, so full grounding) everything is current.
    assert!(lab.stale(&[StalePass::Purpose]).is_empty());

    // Against the empty grounding, those made with context are stale; the one
    // that never had any (FUN_00001000) is not.
    let none = lab.stale_with(
        &[StalePass::Purpose],
        &EntityFilter::All,
        Some(GroundingMode::None),
    );
    assert_eq!(names(&none, StalePass::Purpose), strs(&[F2, F3, F4]));
    assert!(
        none.iter()
            .all(|e| e.reason == StaleReason::GroundingChanged)
    );
    assert!(none.iter().all(|e| e.grounding.is_empty()));

    // A `--grounding none` run does re-derive exactly those.
    let run = lab
        .run_with(Pass::Purpose, |o| o.grounding = Some(GroundingMode::None))
        .await;
    assert_eq!(run.derived, strs(&[F2, F3, F4]));
    assert_eq!(run.stats.restaled, 3);
    assert!(
        lab.stale_with(
            &[StalePass::Purpose],
            &EntityFilter::All,
            Some(GroundingMode::None)
        )
        .is_empty()
    );
    // ... and now the default (grounded) view disagrees with them.
    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F2, F3, F4]));
}

// ── incremental runs ─────────────────────────────────────────────────────────

async fn case_incremental(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;
    import_facts(
        &lab.db,
        GAME,
        vec![routine_fact("decompress a blob into RAM")],
    );

    // No source file changed since the last run, but two entities are stale.
    let run = lab
        .run_with(pass_of(sp), |o| {
            o.change_manifest = Some(ChangeManifest::empty("v2"));
        })
        .await;
    assert_eq!(run.derived, strs(&[F1, F4]));
    assert_eq!(run.stats.restaled, 2);
    assert!(lab.stale(&[sp]).is_empty());

    // With nothing stale, an incremental run over clean files does nothing.
    let quiet = lab
        .run_with(pass_of(sp), |o| {
            o.change_manifest = Some(ChangeManifest::empty("v3"));
        })
        .await;
    assert_eq!(quiet.calls, 0);
    assert_eq!(quiet.stats.restaled, 0);
}
for_each_pass!(an_incremental_run_over_unchanged_files_still_rederives_stale_entities => case_incremental);

// ── --estimate ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn estimate_counts_the_same_entities_as_find_stale_and_changes_nothing() {
    let lab = Lab::new();

    // Nothing indexed yet: all four candidates have no artifact.
    let fresh = lab.estimate(Pass::Purpose).await;
    assert_eq!(
        estimate_of(&fresh, "purpose").entities as usize,
        lab.stale(&[StalePass::Purpose]).len()
    );
    assert_eq!(lab.stale(&[StalePass::Purpose]).len(), 4);

    lab.run(StalePass::Purpose).await;
    let up_to_date = lab.estimate(Pass::Purpose).await;
    assert_eq!(estimate_of(&up_to_date, "purpose").entities, 0);

    import_facts(&lab.db, GAME, vec![counter_fact("Frame counter")]);
    let stale_before = lab.stale(&[StalePass::Purpose]);
    let purposes_before: Vec<(String, String, Option<String>)> = lab
        .db
        .purpose_list(GAME)
        .unwrap()
        .into_iter()
        .map(|p| (p.entity_id, p.generated_at, p.grounding_hash))
        .collect();
    let sent_before = lab.llm.call_count();

    let est = lab.estimate(Pass::Purpose).await;

    let purpose = estimate_of(&est, "purpose");
    assert_eq!(purpose.entities as usize, stale_before.len());
    assert_eq!(purpose.entities, 1);
    assert_eq!(purpose.calls, 1);
    assert_eq!(
        lab.llm.call_count(),
        sent_before,
        "an estimate sends nothing"
    );

    let purposes_after: Vec<(String, String, Option<String>)> = lab
        .db
        .purpose_list(GAME)
        .unwrap()
        .into_iter()
        .map(|p| (p.entity_id, p.generated_at, p.grounding_hash))
        .collect();
    assert_eq!(
        purposes_after, purposes_before,
        "an estimate writes no artifacts"
    );
    assert_eq!(lab.stale_names(StalePass::Purpose), strs(&[F1]));

    // The estimate did not consume the work: the real run still derives it.
    let run = lab.run(StalePass::Purpose).await;
    assert_eq!(run.derived, strs(&[F1]));
    assert_eq!(run.calls, 1);
}

// ── 9. determinism: the hash does not depend on database read order ──────────

/// Every edge of the world, as `(from, to, kind)`, in the order they were added.
fn all_edges(lab: &Lab) -> Vec<(String, String, String)> {
    let mut edges: Vec<_> = lab
        .db
        .edge_list(GAME)
        .unwrap()
        .into_iter()
        .map(|e| (e.id, e.from_entity_id, e.to_entity_id, e.kind))
        .collect();
    edges.sort();
    edges
        .into_iter()
        .map(|(_, from, to, kind)| (from, to, kind))
        .collect()
}

async fn case_edge_order_does_not_change_the_hash(sp: StalePass) {
    let lab = Lab::new();
    // Give FUN_00004000 several reads of described variables, so edge order
    // decides line order.
    import_facts(
        &lab.db,
        GAME,
        vec![
            counter_fact("Frame counter"),
            var_fact("var.timer", "Timer", "confirmed", "0xFF0020", "wram"),
            constant_fact(),
            layout_with_y("y"),
        ],
    );
    for (i, to) in ["game:ram_ff0010", "game:dat_00ff0020"].iter().enumerate() {
        add_edge(
            lab.db.as_ref(),
            &format!("extra{i}"),
            &function_id(F4),
            to,
            "reads",
        );
    }
    lab.run(sp).await;
    let before: Vec<String> = ALL_FUNCTIONS.iter().map(|f| lab.current_hash(f)).collect();

    // A reindex that rewrites the edges: delete them all, reinsert reversed
    // under new ids.
    let edges = all_edges(&lab);
    for kind in ["reads", "writes", "calls"] {
        lab.db
            .edge_delete_by_scope(GAME, kind, "production")
            .unwrap();
    }
    assert_eq!(lab.db.edge_count(GAME).unwrap(), 0);
    for (i, (from, to, kind)) in edges.iter().rev().enumerate() {
        add_edge(lab.db.as_ref(), &format!("re{i}"), from, to, kind);
    }

    let after: Vec<String> = ALL_FUNCTIONS.iter().map(|f| lab.current_hash(f)).collect();
    assert_eq!(before, after);
    assert!(lab.stale(&[sp]).is_empty());
    let rerun = lab.run(sp).await;
    assert_eq!(rerun.calls, 0);
    assert!(rerun.derived.is_empty());
}
for_each_pass!(reinserting_edges_in_another_order_changes_nothing => case_edge_order_does_not_change_the_hash);

// ── 10. a code edit with unchanged facts ─────────────────────────────────────

/// Replace the source chunk of `function`, as a reindex of an edited file does.
fn edit_source(lab: &Lab, function: &str, source: &str) {
    let (chunk_id, _) = lab.chunk_of(function);
    lab.db.chunk_delete_by_id(&chunk_id).unwrap();
    add_function_with_source(lab.db.as_ref(), function, None, source);
}

async fn case_code_edit_stales_only_that_entity(sp: StalePass) {
    let lab = Lab::new();
    lab.run(sp).await;

    // FUN_00003000 has verified context; edit its body, leave every fact alone.
    let (_, source) = lab.chunk_of(F3);
    edit_source(&lab, F3, &format!("{source}\n/* edited */\n"));

    assert_eq!(lab.stale_names(sp), strs(&[F3]));
    let run = lab.run(sp).await;
    assert_eq!(run.derived, strs(&[F3]));
    assert!(lab.stale(&[sp]).is_empty());
    assert_eq!(lab.run(sp).await.calls, 0);
}
for_each_pass!(a_code_edit_with_unchanged_facts_rederives_that_entity_only => case_code_edit_stales_only_that_entity);

// ── 11. read errors fail the build ───────────────────────────────────────────

#[test]
fn a_failing_edge_read_is_an_error_not_a_different_hash() {
    const SRC: &str = "void FUN_00001000(void)\n{\n  return;\n}\n";
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("t.db");
    let db = Arc::new(SqliteBackend::open(&path).unwrap());
    add_corpus(db.as_ref(), GAME, corpus_config(None));
    let entity = add_function_with_source(db.as_ref(), F1, Some(0x1000), SRC);
    import_facts(&db, GAME, vec![constant_fact()]);
    let toy: Arc<dyn SourceAdapter> = Toy::new();
    let ctx = GroundingContext::load(
        db.clone(),
        &game_corpus(&db),
        toy,
        Some(GroundingMode::Facts),
    )
    .unwrap();
    assert!(ctx.build_for(&entity, SRC).is_ok());

    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("DROP TABLE edges").unwrap();
    assert!(ctx.build_for(&entity, SRC).is_err());
}

// ── 12. cost of a rebuild where nothing changed ──────────────────────────────

#[tokio::test]
async fn a_no_op_rebuild_of_a_thousand_entities_makes_no_calls_within_the_allowance() {
    const N: usize = 1000;
    let db = bare_game();
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    add_entity(db.as_ref(), GAME, "RAM_ff0010", "variable", Some(0xff0010));
    for i in 0..N {
        let name = format!("FUN_{:08x}", 0x10000 + i);
        add_function_with_source(
            db.as_ref(),
            &name,
            None,
            &format!("void {name}(void)\n{{\n  return;\n}}\n"),
        );
        if i % 10 == 0 {
            add_edge(
                db.as_ref(),
                &format!("e{i}"),
                &format!("game:{}", name.to_lowercase()),
                "game:ram_ff0010",
                "writes",
            );
        }
    }
    let lab = Lab::with(db);
    for pass in [Pass::Summarize, Pass::Purpose, Pass::Contract] {
        let first = lab.run_with(pass.clone(), |_| {}).await;
        assert!(first.calls >= N as u64);
        let started = std::time::Instant::now();
        let second = lab.run_with(pass.clone(), |_| {}).await;
        let took = started.elapsed();
        eprintln!("NOOP {pass} {took:?}");
        assert_eq!(second.calls, 0, "{pass}");
        assert!(second.derived.is_empty(), "{pass}");
        // RK-1.12 allows five minutes for a real corpus. This is only the
        // coarse wall-clock bound (the debug build on a busy machine is slow);
        // that the cost grows no faster than linearly is pinned by query
        // counts in `observed_stability.rs`.
        assert!(took.as_secs() < 300, "{pass}: no-op rebuild took {took:?}");
    }
}
