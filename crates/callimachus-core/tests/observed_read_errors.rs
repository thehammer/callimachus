//! A failed read must never silently change a grounding. When the chunk a
//! grounding is built from cannot be read, building it is an error (it fails
//! that entity), never a different hash; and in the summarize pass a failed
//! grounding fails only its own chunk.
//!
//! The storage backend here is a wrapper that delegates to SQLite and fails
//! `chunk_get_by_uri` on demand. Fictional platform `toy16`.

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/hooked_backend.rs"]
mod hooked;
#[path = "common/observed_snapshot.rs"]
mod snap;
#[path = "common/propagation_adapter.rs"]
mod toy;
#[path = "common/propagation_world.rs"]
mod world;

use std::sync::Arc;

use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{Pass, SummaryTargetKind};
use callimachus_llm::DryRunProvider;
use fixture::*;
use hooked::HookedBackend;
use snap::{R, Snap};
use world::*;

fn ctx(
    hooked: &Arc<HookedBackend>,
    db: &Arc<SqliteBackend>,
    mode: GroundingMode,
) -> GroundingContext {
    GroundingContext::load(
        hooked.clone(),
        &game_corpus(db),
        toy::Toy::new(),
        Some(mode),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// A snapshot that reaches all four functions.
fn observe_everything(db: &SqliteBackend) {
    let mut s = Snap::new(GAME, &[]);
    for (name, addr) in [(F1, 0x1000), (F2, 0x2000), (F3, 0x3000), (F4, 0x4000)] {
        s = s.routine(R::new(name, addr).blocks(&[(addr, addr + 7, true)]));
    }
    s.store(db);
}

// ── annotate: a chunk read that fails fails the build ────────────────────────

#[test]
fn a_failed_chunk_read_fails_the_grounding_in_full_and_observed_modes() {
    let db = propagation_world();
    observe_everything(db.as_ref());
    let hooked = HookedBackend::new(db.clone());
    let f4 = db.entity_get_by_id(&function_id(F4)).unwrap().unwrap();

    for mode in [GroundingMode::Full, GroundingMode::Observed] {
        let c = ctx(&hooked, &db, mode);
        // Healthy first: a grounding is built and has a hash.
        let ok = c.build_for(&f4, FUNC_SOURCE).unwrap();
        assert!(!ok.hash.is_empty());

        hooked.fail("chunk_get_by_uri");
        let err = c.build_for(&f4, FUNC_SOURCE).expect_err(&format!(
            "{} mode must not paper over a failed read",
            mode.name()
        ));
        assert!(err.to_string().contains("injected failure"), "{err}");
        hooked.heal();

        // Healed again, the same grounding comes back (the failure changed nothing).
        assert_eq!(c.build_for(&f4, FUNC_SOURCE).unwrap(), ok);
    }
}

#[test]
fn facts_mode_reads_no_chunk_so_a_failed_chunk_read_does_not_matter() {
    let db = propagation_world();
    let hooked = HookedBackend::new(db.clone());
    let f4 = db.entity_get_by_id(&function_id(F4)).unwrap().unwrap();
    let c = ctx(&hooked, &db, GroundingMode::Facts);
    let healthy = c.build_for(&f4, FUNC_SOURCE).unwrap();
    hooked.fail("chunk_get_by_uri");
    assert_eq!(c.build_for(&f4, FUNC_SOURCE).unwrap(), healthy);
}

#[tokio::test]
async fn a_failed_chunk_read_never_makes_find_stale_list_an_entity_as_changed() {
    use callimachus_core::indexing::entity_filter::EntityFilter;
    use callimachus_core::indexing::staleness::{StalePass, find_stale};

    let db = propagation_world();
    observe_everything(db.as_ref());
    let toy = toy::Toy::new();
    IndexPipeline {
        db: db.clone(),
        adapter: toy.clone(),
        llm: Arc::new(DryRunProvider::new()),
        embedder: None,
    }
    .run(
        &game_corpus(&db),
        IndexOptions {
            passes: vec![Pass::Purpose],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let hooked = HookedBackend::new(db.clone());
    let as_db: Arc<dyn StorageBackend> = hooked.clone();
    let list = || {
        find_stale(
            &as_db,
            &game_corpus(&db),
            toy.clone(),
            &[StalePass::Purpose],
            &EntityFilter::All,
            None,
        )
    };
    assert!(
        list().unwrap().is_empty(),
        "healthy reads: nothing is stale"
    );

    hooked.fail("chunk_get_by_uri");
    // Whether the unreadable entities are skipped or the call fails, a read
    // error must not turn into "this entity's grounding changed".
    if let Ok(entries) = list() {
        assert!(
            entries.is_empty(),
            "{:?}",
            entries.iter().map(|e| &e.entity_name).collect::<Vec<_>>()
        );
    }
}

// ── the summarize pass: one chunk fails, the pass goes on ────────────────────

async fn summarize_with_failing_f2(mode: Option<GroundingMode>) {
    let db = propagation_world();
    if mode == Some(GroundingMode::Observed) {
        observe_everything(db.as_ref());
    }
    let hooked = HookedBackend::new(db.clone());
    // Only F2's chunk cannot be read when its grounding is built.
    hooked.fail_chunk_reads_of("FUN_00002000");
    let toy = toy::Toy::new();

    let result = IndexPipeline {
        db: hooked.clone(),
        adapter: toy.clone(),
        llm: Arc::new(DryRunProvider::new()),
        embedder: None,
    }
    .run(
        &game_corpus(&db),
        IndexOptions {
            passes: vec![Pass::Summarize],
            concurrency: Some(1),
            grounding: mode,
            ..Default::default()
        },
    )
    .await
    .unwrap_or_else(|e| panic!("the pass must not fail as a whole: {e}"));

    let run = result
        .runs
        .iter()
        .find(|r| r.pass == "summarize")
        .expect("a summarize run");
    let stats = &run.stats;
    assert_eq!(stats.failed, 1, "{stats:?}");
    assert_eq!(stats.errors.len(), 1, "{:?}", stats.errors);
    assert!(
        stats.errors[0].message.contains("grounding"),
        "{:?}",
        stats.errors
    );
    assert!(
        stats.errors[0].message.contains("FUN_00002000"),
        "{:?}",
        stats.errors
    );

    // The failed chunk has no summary; the others were summarised.
    let has_summary = |name: &str| {
        let chunk_id = {
            let e = db.entity_get_by_id(&function_id(name)).unwrap().unwrap();
            db.chunk_get_by_uri(&e.first_location.unwrap().uri())
                .unwrap()
                .unwrap()
                .id
        };
        db.summary_get(GAME, &SummaryTargetKind::Chunk, &chunk_id)
            .unwrap()
            .is_some()
    };
    assert!(!has_summary(F2), "the chunk whose grounding failed");
    for ok in [F1, F3, F4] {
        assert!(has_summary(ok), "{ok} should have been summarised");
    }
    let mut derived = toy.take("summarize");
    derived.retain(|d| d != toy::CORPUS);
    assert_eq!(derived, [F1, F3, F4]);
}

#[tokio::test]
async fn a_failed_grounding_fails_only_its_own_chunk_in_the_summarize_pass() {
    summarize_with_failing_f2(Some(GroundingMode::Full)).await;
}

#[tokio::test]
async fn a_failed_grounding_fails_only_its_own_chunk_in_observed_mode_too() {
    summarize_with_failing_f2(Some(GroundingMode::Observed)).await;
}
