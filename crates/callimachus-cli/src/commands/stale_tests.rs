//! Tests for the CLI side of fact propagation: `calli stale` (what a pass would
//! re-derive because a fact changed) and the hint `calli facts import` prints.
//! Shares the fictional `toy16` world with the core tests: four functions, of
//! which a variable fact reaches one, a routine fact two, and a layout field
//! rename one more.
//!
//! The passes run for real, over the real code adapter and `DryRunProvider`
//! (no network), so the artifacts, grounding hashes and Layer-2 cache entries
//! under test are the ones a user's run would leave behind.

use super::grounding_tests::fixture;
#[path = "../../../callimachus-core/tests/common/propagation_world.rs"]
mod world;

use std::sync::Arc;

use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::Pass;
use callimachus_llm::DryRunProvider;
use fixture::*;
use serde_json::Value;
use world::*;

use crate::commands::facts::import_hint;
use crate::commands::index::{default_registry, resolve_adapter};
use crate::commands::stale::stale_text;

// ── helpers ──────────────────────────────────────────────────────────────────

/// Run `passes` over the game corpus with the real code adapter.
async fn index(db: &Arc<SqliteBackend>, passes: Vec<Pass>) {
    let corpus = game_corpus(db);
    let adapter = resolve_adapter(&corpus, &default_registry()).unwrap();
    IndexPipeline {
        db: db.clone(),
        adapter,
        llm: Arc::new(DryRunProvider::new()),
        embedder: None,
    }
    .run(
        &corpus,
        IndexOptions {
            passes,
            concurrency: Some(4),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

/// The world with purposes derived for all four functions.
async fn purposes_made() -> Arc<SqliteBackend> {
    let db = propagation_world();
    index(&db, vec![Pass::Purpose]).await;
    db
}

fn stale_with(
    db: &Arc<SqliteBackend>,
    passes: &[&str],
    entities: &[&str],
    json: bool,
    why: Option<&str>,
) -> anyhow::Result<String> {
    let passes: Vec<String> = passes.iter().map(|s| s.to_string()).collect();
    let entities: Vec<String> = entities.iter().map(|s| s.to_string()).collect();
    stale_text(GAME, &passes, &entities, json, why, db.clone())
}

/// `calli stale game --pass purpose`
fn purpose_stale(db: &Arc<SqliteBackend>) -> String {
    stale_with(db, &["purpose"], &[], false, None).unwrap()
}

/// The `FUN_xxxxxxxx` names mentioned in `out`, sorted and de-duplicated.
fn listed(out: &str) -> Vec<String> {
    let mut found: Vec<String> = out
        .match_indices("FUN_")
        .filter_map(|(i, _)| out.get(i..i + 12))
        .map(String::from)
        .collect();
    found.sort();
    found.dedup();
    found
}

fn strs(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn json_of(out: &str) -> Value {
    serde_json::from_str(out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

// ── text output ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn nothing_is_listed_when_every_artifact_is_current() {
    let db = purposes_made().await;
    let out = purpose_stale(&db);
    assert!(listed(&out).is_empty(), "{out}");
    assert!(!out.contains("grounding changed"), "{out}");
}

#[tokio::test]
async fn a_fact_on_a_variable_lists_exactly_the_function_that_writes_it() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);

    let out = purpose_stale(&db);

    assert_eq!(listed(&out), strs(&[F1]), "{out}");
    let line = out
        .lines()
        .find(|l| l.contains(F1))
        .expect("a line for the entity");
    assert!(line.contains("purpose"), "{line}");
    assert!(line.contains("grounding changed"), "{line}");
    assert!(out.contains("purpose: 1 stale"), "{out}");
}

#[tokio::test]
async fn a_routine_fact_lists_the_routine_and_its_direct_caller() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![routine_fact("decompress a blob into RAM")]);

    let out = purpose_stale(&db);

    assert_eq!(listed(&out), strs(&[F1, F4]), "{out}");
    assert!(out.contains("purpose: 2 stale"), "{out}");
}

#[tokio::test]
async fn renaming_a_layout_field_lists_only_the_function_that_accesses_it() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![layout_with_y("ypos")]);

    let out = purpose_stale(&db);

    assert_eq!(listed(&out), strs(&[F2]), "{out}");
    assert!(out.contains("purpose: 1 stale"), "{out}");
}

#[tokio::test]
async fn reimporting_identical_facts_lists_nothing_and_retracting_one_lists_its_users() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    index(&db, vec![Pass::Purpose]).await;
    assert!(listed(&purpose_stale(&db)).is_empty());

    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    import_facts(&db, GAME, baseline_game_facts());
    assert!(listed(&purpose_stale(&db)).is_empty());

    import_pruning(&db, baseline_game_facts());
    let out = purpose_stale(&db);
    assert_eq!(listed(&out), strs(&[F1]), "{out}");
}

#[tokio::test]
async fn an_entity_that_was_never_indexed_is_listed_as_having_no_artifact() {
    let db = propagation_world();
    let out = purpose_stale(&db);

    assert_eq!(listed(&out), strs(&ALL_FUNCTIONS), "{out}");
    assert!(out.contains("no artifact"), "{out}");
    assert!(!out.contains("grounding changed"), "{out}");
    assert!(out.contains("purpose: 4 stale"), "{out}");
}

#[tokio::test]
async fn without_a_pass_flag_every_pass_is_reported_with_its_own_count() {
    let db = propagation_world();
    index(&db, vec![Pass::Purpose, Pass::Contract]).await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);

    let out = stale_with(&db, &[], &[], false, None).unwrap();

    assert!(out.contains("purpose: 1 stale"), "{out}");
    assert!(out.contains("contract: 1 stale"), "{out}");
    // Summaries were never made, so every function lacks one.
    assert!(out.contains("summarize: 4 stale"), "{out}");
}

#[tokio::test]
async fn the_pass_flag_restricts_the_report_to_the_named_passes() {
    let db = propagation_world();
    index(&db, vec![Pass::Purpose, Pass::Contract]).await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);

    let only_contract = json_of(&stale_with(&db, &["contract"], &[], true, None).unwrap());
    let passes = only_contract["passes"].as_object().unwrap();
    assert_eq!(passes.keys().collect::<Vec<_>>(), vec!["contract"]);

    let two = json_of(&stale_with(&db, &["purpose", "contract"], &[], true, None).unwrap());
    let mut keys: Vec<&String> = two["passes"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, vec!["contract", "purpose"]);
}

#[tokio::test]
async fn an_unknown_pass_is_an_error_naming_it() {
    let db = purposes_made().await;
    let err = stale_with(&db, &["frobnicate"], &[], false, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("frobnicate"), "{err}");
}

#[tokio::test]
async fn the_entities_flag_narrows_the_report() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![routine_fact("decompress a blob into RAM")]);
    assert_eq!(listed(&purpose_stale(&db)), strs(&[F1, F4]));

    let by_name = stale_with(&db, &["purpose"], &["name:FUN_00004*"], false, None).unwrap();
    assert_eq!(listed(&by_name), strs(&[F4]), "{by_name}");
    assert!(by_name.contains("purpose: 1 stale"), "{by_name}");

    // Graph clauses are resolved against the corpus.
    let callers = stale_with(&db, &["purpose"], &["callers-of:FUN_00001000"], false, None).unwrap();
    assert_eq!(listed(&callers), strs(&[F4]), "{callers}");

    let none = stale_with(&db, &["purpose"], &["name:FUN_00002*"], false, None).unwrap();
    assert!(listed(&none).is_empty(), "{none}");
}

// ── JSON output ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn json_output_has_the_documented_shape() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);

    let v = json_of(&stale_with(&db, &["purpose"], &[], true, None).unwrap());

    assert_eq!(v["corpus"], "game");
    let purpose = &v["passes"]["purpose"];
    assert_eq!(purpose["count"], 1);
    let entities = purpose["entities"].as_array().unwrap();
    assert_eq!(entities.len(), 1);
    assert_eq!(entities[0]["entity"], F1);
    assert_eq!(entities[0]["id"], function_id(F1));
    assert_eq!(entities[0]["reason"], "grounding changed");
}

#[tokio::test]
async fn json_output_reports_no_artifact_and_an_empty_pass() {
    let db = propagation_world();
    index(&db, vec![Pass::Purpose]).await;

    let v = json_of(&stale_with(&db, &["purpose", "contract"], &[], true, None).unwrap());

    assert_eq!(v["passes"]["purpose"]["count"], 0);
    assert_eq!(
        v["passes"]["purpose"]["entities"].as_array().unwrap().len(),
        0
    );
    assert_eq!(v["passes"]["contract"]["count"], 4);
    let entities = v["passes"]["contract"]["entities"].as_array().unwrap();
    assert!(entities.iter().all(|e| e["reason"] == "no artifact"));
}

// ── --why ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn why_shows_the_old_and_the_new_block_when_the_old_one_was_recorded() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![routine_fact("decompress a blob into RAM")]);

    let out = stale_with(&db, &["purpose"], &[], false, Some(F4)).unwrap();

    assert!(!out.contains("previous block not recorded"), "{out}");
    // Both blocks, each under the grounding header.
    assert!(out.matches(HEADER).count() >= 2, "{out}");
    // The line that is new, and one that was there before.
    assert!(
        out.contains("- calls FUN_00001000 = decompress a blob into RAM (confirmed)"),
        "{out}"
    );
    assert!(
        out.contains("- writes unaff_A2+0x10 = obj.x: x position, whole pixels (s16, confirmed)"),
        "{out}"
    );
}

#[tokio::test]
async fn why_for_an_entity_that_had_no_context_before_shows_the_new_block() {
    let db = purposes_made().await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);

    let out = stale_with(&db, &["purpose"], &[], false, Some(F1)).unwrap();

    assert!(out.contains(HEADER), "{out}");
    assert!(
        out.contains("- writes RAM_ff0010 = Frame counter (confirmed)"),
        "{out}"
    );
}

/// Make the stored purpose of `function` look as it would have if it had been
/// made by an earlier version: it records `hash` (`None` for a pre-migration
/// NULL) and no cache entry holds the block it was made with.
fn forget_how_it_was_made(db: &Arc<SqliteBackend>, function: &str, hash: Option<&str>) {
    let mut p = db
        .purpose_get(GAME, &function_id(function))
        .unwrap()
        .unwrap();
    p.grounding_hash = hash.map(String::from);
    db.purpose_upsert(&p).unwrap();
}

#[tokio::test]
async fn why_says_so_when_an_artifact_predates_recorded_hashes() {
    let db = purposes_made().await;
    // FUN_00003000 reads the version port, so its grounding is not empty; a
    // NULL hash (made before the migration) cannot match it.
    forget_how_it_was_made(&db, F3, None);
    assert_eq!(listed(&purpose_stale(&db)), strs(&[F3]));

    let out = stale_with(&db, &["purpose"], &[], false, Some(F3)).unwrap();

    assert!(out.contains("previous block not recorded"), "{out}");
    assert_eq!(out.matches(HEADER).count(), 1, "only the new block: {out}");
    assert!(out.contains("- reads DAT_00a10001 = Version port"), "{out}");
}

#[tokio::test]
async fn why_says_so_when_no_cache_entry_holds_the_old_block() {
    let db = purposes_made().await;
    forget_how_it_was_made(&db, F3, Some("a-grounding-nobody-cached"));

    let out = stale_with(&db, &["purpose"], &[], false, Some(F3)).unwrap();

    assert!(out.contains("previous block not recorded"), "{out}");
    assert!(out.contains(HEADER), "{out}");
}

// ── the hint after `calli facts import` ──────────────────────────────────────

fn hint(db: &Arc<SqliteBackend>) -> Option<String> {
    let db: Arc<dyn StorageBackend> = db.clone();
    import_hint(&db, GAME).unwrap()
}

#[tokio::test]
async fn an_import_that_changes_groundings_says_how_many_entities_and_where_to_look() {
    let db = purposes_made().await;
    assert_eq!(hint(&db), None, "nothing changed yet");

    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    let one = hint(&db).expect("a hint");
    assert!(one.starts_with("1 "), "{one}");
    assert!(one.contains("changed grounding"), "{one}");
    assert!(one.contains("`calli stale game`"), "{one}");

    import_facts(&db, GAME, vec![routine_fact("decompress a blob into RAM")]);
    // FUN_00001000 (now also a routine) and FUN_00004000 (its caller).
    let two = hint(&db).expect("a hint");
    assert!(two.starts_with("2 "), "{two}");
}

#[tokio::test]
async fn an_import_that_changes_nothing_has_no_hint() {
    let db = purposes_made().await;
    import_facts(&db, GAME, baseline_game_facts());
    assert_eq!(hint(&db), None);
}

#[tokio::test]
async fn entities_that_were_never_indexed_do_not_trigger_the_hint() {
    // No artifact means "not derived yet", not "grounding changed".
    let db = propagation_world();
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    assert_eq!(hint(&db), None);
}

#[tokio::test]
async fn the_hint_counts_purposes_only() {
    let db = propagation_world();
    index(&db, vec![Pass::Contract]).await;
    import_facts(&db, GAME, vec![counter_fact("Frame counter")]);
    assert_eq!(hint(&db), None);
}
