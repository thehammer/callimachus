//! Selecting entities from the knowledge base (`kb-topic:<topic>`,
//! `kb-player-facing`), and the snapshot's dispatch `targets` field staying
//! readable for snapshots stored before it existed. Fictional platform `toy16`.

#[path = "common/grounding_fixture.rs"]
mod fixture;
#[path = "common/observed_snapshot.rs"]
mod snap;
#[path = "common/propagation_adapter.rs"]
mod toy;
#[path = "common/propagation_world.rs"]
mod world;

use std::sync::Arc;

use callimachus_core::indexing::entity_filter::EntityFilter;
use callimachus_core::indexing::grounding::{GroundingContext, GroundingMode};
use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::indexing::staleness::{StalePass, find_stale};
use callimachus_core::kb::snapshot::DispatchObservation;
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::Pass;
use callimachus_llm::{DryRunProvider, EstimatingProvider, LlmProvider};
use fixture::*;
use serde_json::json;
use snap::{R, Snap};
use world::*;

/// F1 and F2 are `weapons` (by fact, by edge), F3 is `pickups` (by edge, and
/// player-facing), F4 is `audio` and also `weapons`; F2 and F3 and F4 are
/// player-facing. F1 is not.
fn world_with_topics() -> Arc<SqliteBackend> {
    let db = propagation_world();
    Snap::new(GAME, &[])
        .routine(
            R::new(F1, 0x1000)
                .blocks(&[(0x1000, 0x1009, true)])
                .topics(&[("weapons", "fact")]),
        )
        .routine(
            R::new(F2, 0x2000)
                .blocks(&[(0x2000, 0x2009, true)])
                .topics(&[("weapons", "edge")])
                .player_facing(),
        )
        .routine(
            R::new(F3, 0x3000)
                .blocks(&[(0x3000, 0x3009, false)])
                .topics(&[("pickups", "edge")])
                .player_facing(),
        )
        .routine(
            R::new(F4, 0x4000)
                .blocks(&[(0x4000, 0x4009, true)])
                .topics(&[("audio", "fact"), ("weapons", "edge")])
                .player_facing(),
        )
        .store(db.as_ref());
    db
}

fn selected(db: &Arc<SqliteBackend>, specs: &[&str]) -> Vec<String> {
    let filter = EntityFilter::build(specs, GAME, db.as_ref()).unwrap();
    let mut names: Vec<String> = db
        .entity_list(GAME)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "function" && filter.matches(e, db.as_ref()))
        .map(|e| e.canonical_name)
        .collect();
    names.sort();
    names
}

fn strs(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

// ── kb-topic and kb-player-facing ────────────────────────────────────────────

#[test]
fn kb_topic_selects_the_routines_of_the_topic_by_fact_or_by_edge() {
    let db = world_with_topics();
    assert_eq!(selected(&db, &["kb-topic:weapons"]), strs(&[F1, F2, F4]));
    assert_eq!(selected(&db, &["kb-topic:pickups"]), strs(&[F3]));
    assert_eq!(selected(&db, &["kb-topic:audio"]), strs(&[F4]));
}

#[test]
fn kb_topic_also_selects_routines_that_only_read_player_facing_state_of_the_topic() {
    let db = propagation_world();
    Snap::new(GAME, &[])
        .player_facing_topics(&["weapons"])
        .routine(
            R::new(F1, 0x1000)
                .blocks(&[(0x1000, 0x1009, true)])
                .topics(&[("weapons", "fact")])
                .player_facing_by("fact", "weapons", "game:fun_00001000"),
        )
        // F2 only reads a weapons variable: no topic tag, player-facing by read.
        .routine(
            R::new(F2, 0x2000)
                .blocks(&[(0x2000, 0x2009, true)])
                .player_facing_by("read", "weapons", "game:ram_ff0030"),
        )
        // F3 reads nothing player-facing.
        .routine(R::new(F3, 0x3000).blocks(&[(0x3000, 0x3009, true)]))
        .store(db.as_ref());
    assert_eq!(selected(&db, &["kb-topic:weapons"]), strs(&[F1, F2]));
    assert_eq!(selected(&db, &["kb-topic:audio"]), Vec::<String>::new());
}

#[test]
fn a_topic_nothing_has_selects_nothing_and_is_not_an_error() {
    let db = world_with_topics();
    assert_eq!(selected(&db, &["kb-topic:lives"]), Vec::<String>::new());
}

#[test]
fn kb_player_facing_selects_the_routines_flagged_player_facing() {
    let db = world_with_topics();
    assert_eq!(selected(&db, &["kb-player-facing"]), strs(&[F2, F3, F4]));
}

#[test]
fn kb_clauses_or_together_with_each_other_and_with_the_other_clauses() {
    let db = world_with_topics();
    assert_eq!(
        selected(&db, &["kb-topic:pickups", "kb-topic:audio"]),
        strs(&[F3, F4])
    );
    assert_eq!(
        selected(&db, &["kb-topic:pickups", "name:FUN_00001000"]),
        strs(&[F1, F3])
    );
    assert_eq!(
        selected(&db, &["kb-player-facing", "id:FUN_00001000"]),
        strs(&[F1, F2, F3, F4])
    );
    assert_eq!(
        selected(&db, &["kb-topic:weapons", "kb-player-facing"]),
        strs(&[F1, F2, F3, F4])
    );
}

#[test]
fn kb_clauses_can_be_resolved_after_parsing_like_the_graph_clauses() {
    let db = world_with_topics();
    let parsed = EntityFilter::parse(&["kb-topic:pickups", "kb-player-facing"]).unwrap();
    let f3 = db.entity_get_by_id(&function_id(F3)).unwrap().unwrap();
    assert!(
        !parsed.matches(&f3, db.as_ref()),
        "unresolved clauses match nothing until resolved"
    );
    let resolved = parsed.resolved(GAME, db.as_ref()).unwrap();
    assert!(resolved.matches(&f3, db.as_ref()));
    // Resolving again is harmless.
    assert!(
        resolved
            .resolved(GAME, db.as_ref())
            .unwrap()
            .matches(&f3, db.as_ref())
    );
}

#[test]
fn the_latest_snapshot_decides() {
    let db = world_with_topics();
    let mut newer = Snap::new(GAME, &[])
        .routine(
            R::new(F3, 0x3000)
                .blocks(&[(0x3000, 0x3009, true)])
                .topics(&[("weapons", "fact")]),
        )
        .build();
    newer.input_digest = "a-newer-digest".into();
    snap::store_snapshot(db.as_ref(), &newer);
    assert_eq!(selected(&db, &["kb-topic:weapons"]), strs(&[F3]));
    assert_eq!(selected(&db, &["kb-player-facing"]), Vec::<String>::new());
}

#[test]
fn without_a_snapshot_a_kb_clause_is_an_error_that_names_the_fix() {
    let db = propagation_world();
    for spec in ["kb-topic:weapons", "kb-player-facing"] {
        let err = EntityFilter::build(&[spec], GAME, db.as_ref()).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("calli kb build"), "{spec}: {text}");
        let err = EntityFilter::parse(&[spec])
            .unwrap()
            .resolved(GAME, db.as_ref())
            .unwrap_err();
        assert!(err.to_string().contains("calli kb build"), "{spec}: {err}");
    }
    // Other clauses do not need a snapshot.
    assert!(EntityFilter::build(&["kind:function"], GAME, db.as_ref()).is_ok());
}

#[test]
fn unknown_clauses_still_error_and_the_message_lists_the_kb_clauses() {
    let err = EntityFilter::parse(&["bogus:x"]).unwrap_err();
    assert!(err.contains("bogus"), "{err}");
    assert!(err.contains("kb-topic:"), "{err}");
    assert!(err.contains("kb-player-facing"), "{err}");
    // A topic is required after the colon.
    assert!(EntityFilter::parse(&["kb-topic:"]).is_err());
    // `kb-player-facing` is a bare clause; it takes no value.
    assert!(EntityFilter::parse(&["kb-player-facing"]).is_ok());
}

#[test]
fn kb_clauses_work_from_an_entity_list_file() {
    use std::io::Write;
    let db = world_with_topics();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        file,
        "# the weapons\nkb-topic:pickups  # one topic\nkb-player-facing"
    )
    .unwrap();
    let spec = format!("@{}", file.path().display());
    assert_eq!(selected(&db, &[spec.as_str()]), strs(&[F2, F3, F4]));
}

// ── what the selection does to a pass and to find_stale ──────────────────────

#[tokio::test]
async fn an_estimate_over_a_topic_prices_only_that_topics_routines() {
    let db = world_with_topics();
    let estimate = |specs: &'static [&'static str]| {
        let db = db.clone();
        async move {
            let llm: Arc<dyn LlmProvider> =
                Arc::new(EstimatingProvider::new(Arc::new(DryRunProvider::new()), 0));
            let result = IndexPipeline {
                db: db.clone(),
                adapter: toy::Toy::new(),
                llm,
                embedder: None,
            }
            .run(
                &game_corpus(&db),
                IndexOptions {
                    passes: vec![Pass::Purpose],
                    estimate: true,
                    entity_filter: EntityFilter::parse(specs).unwrap(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            result
                .estimates
                .iter()
                .find(|e| e.pass == "purpose")
                .unwrap()
                .calls
        }
    };
    assert_eq!(estimate(&["kb-topic:weapons"]).await, 3);
    assert_eq!(estimate(&["kb-topic:pickups"]).await, 1);
    assert_eq!(estimate(&["kb-player-facing"]).await, 3);
    assert_eq!(estimate(&["kb-topic:pickups", "kb-topic:audio"]).await, 2);
}

#[test]
fn find_stale_honours_the_kb_clauses() {
    let db = world_with_topics();
    let as_db: Arc<dyn StorageBackend> = db.clone();
    let stale_for = |specs: &[&str]| {
        let filter = EntityFilter::build(specs, GAME, db.as_ref()).unwrap();
        let mut names: Vec<String> = find_stale(
            &as_db,
            &game_corpus(&db),
            toy::Toy::new(),
            &[StalePass::Purpose],
            &filter,
            None,
        )
        .unwrap()
        .into_iter()
        .map(|e| e.entity_name)
        .collect();
        names.sort();
        names
    };
    // Nothing has been derived yet: everything selected "has no artifact".
    assert_eq!(stale_for(&["kb-topic:pickups"]), strs(&[F3]));
    assert_eq!(stale_for(&["kb-topic:weapons"]), strs(&[F1, F2, F4]));
    assert_eq!(stale_for(&[]), strs(&[F1, F2, F3, F4]));
}

// ── snapshots stored before `targets` existed ────────────────────────────────

fn obs(targets: Vec<Option<u64>>) -> DispatchObservation {
    DispatchObservation {
        address: 0x2188,
        name: "TBL_2188".into(),
        count: 4,
        observed: vec![0, 3],
        highest: Some(3),
        targets,
        ambiguous: vec![],
        per_run: vec![],
    }
}

#[test]
fn dispatch_targets_are_written_only_when_there_are_some() {
    let without = serde_json::to_value(obs(vec![])).unwrap();
    assert!(without.get("targets").is_none(), "{without}");
    let with = serde_json::to_value(obs(vec![Some(0x1000), None])).unwrap();
    assert_eq!(with["targets"], json!([0x1000, null]));
}

#[test]
fn dispatch_targets_default_to_none_when_an_old_snapshot_lacks_them() {
    let old =
        json!({"address": 8584, "name": "TBL_2188", "count": 4, "observed": [0, 3], "highest": 3});
    let parsed: DispatchObservation = serde_json::from_value(old).unwrap();
    assert_eq!(parsed, obs(vec![]));
    // And a round trip keeps targets, undecodable entries included.
    let rich = obs(vec![Some(0x1000), None, Some(0x2000)]);
    let again: DispatchObservation =
        serde_json::from_str(&serde_json::to_string(&rich).unwrap()).unwrap();
    assert_eq!(again, rich);
}

#[test]
fn a_stored_snapshot_without_dispatch_targets_still_grounds_in_observed_mode() {
    let db = propagation_world();
    let mut value = serde_json::to_value(
        Snap::new(GAME, &[])
            .routine(R::new(F1, 0x1000).blocks(&[(0x1000, 0x1009, true)]))
            .table(0x2188, &[Some(0x1000)], &[0])
            .build(),
    )
    .unwrap();
    // As an older build would have stored it: no `targets` on the dispatch rows.
    for d in value["dispatch"].as_array_mut().unwrap() {
        d.as_object_mut().unwrap().remove("targets");
    }
    db.kb_snapshot_put(GAME, "old-digest", &value.to_string())
        .unwrap();

    let ctx = GroundingContext::load(db.clone(), &game_corpus(&db), toy::Toy::new(), None).unwrap();
    assert_eq!(ctx.mode, GroundingMode::Observed);
    let f1 = db.entity_get_by_id(&function_id(F1)).unwrap().unwrap();
    let g = ctx.build_for(&f1, "void FUN_00001000(void) {}").unwrap();
    assert!(g.block.contains("- blocks: 1 of 1 reached"), "{}", g.block);
    assert!(!g.block.contains("dispatched"), "{}", g.block);
}
