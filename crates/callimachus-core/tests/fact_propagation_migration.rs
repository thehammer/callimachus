//! Storage behaviour behind fact propagation: the grounding hash column
//! (migration 020), what an upgraded corpus does with artifacts that pre-date
//! it, and that superseding a head artifact keeps its hash in history.
//!
//! A schema-19 database is built by applying migrations 001..019 and seeding
//! rows with raw SQL, the way a corpus indexed before this feature looks on
//! disk. Fictional platform `toy16`; no facts are involved, so the empty
//! grounding is what every entity has.

#[path = "common/propagation_adapter.rs"]
mod toy;

use std::path::Path;
use std::sync::Arc;

use callimachus_core::indexing::pipeline::{IndexOptions, IndexPipeline};
use callimachus_core::storage::{SqliteBackend, StorageBackend};
use callimachus_core::types::{
    Corpus, Entity, EntityContract, EntityPurpose, Location, Pass, Provenance, Summary,
    SummaryTargetKind,
};
use callimachus_llm::DryRunProvider;
use rusqlite::{Connection, params};
use rusqlite_migration::{M, Migrations};
use tempfile::TempDir;
use toy::{CORPUS, Toy};

const GAME: &str = "game";
/// The model name `DryRunProvider` reports; the seeded artifacts carry it so
/// the passes recognise them as their own.
const MODEL: &str = "dry-run";
const FUNCTIONS: [&str; 2] = ["FUN_00001000", "FUN_00002000"];

fn schema_19() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(include_str!("../migrations/001_initial.sql")),
        M::up(include_str!("../migrations/002_fts.sql")),
        M::up(include_str!("../migrations/003_embeddings.sql")),
        M::up(include_str!("../migrations/004_libraries.sql")),
        M::up(include_str!("../migrations/005_collections.sql")),
        M::up(include_str!("../migrations/006_contracts_themes.sql")),
        M::up(include_str!("../migrations/007_pipeline_version.sql")),
        M::up(include_str!("../migrations/008_kind_taxonomy.sql")),
        M::up(include_str!("../migrations/009_change_manifest.sql")),
        M::up(include_str!("../migrations/010_multi_model_artifacts.sql")),
        M::up(include_str!("../migrations/011_scholia.sql")),
        M::up(include_str!("../migrations/012_provenance_and_history.sql")),
        M::up(include_str!("../migrations/013_honest_provenance.sql")),
        M::up(include_str!("../migrations/014_backfill_cursor.sql")),
        M::up(include_str!("../migrations/015_edge_occurrence_count.sql")),
        M::up(include_str!("../migrations/016_edge_origin_scope.sql")),
        M::up(include_str!("../migrations/017_line_spans.sql")),
        M::up(include_str!(
            "../migrations/018_drop_legacy_version_columns.sql"
        )),
        M::up(include_str!("../migrations/019_chunk_language.sql")),
    ])
}

fn user_version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn location_uri(function: &str) -> String {
    Location::new(GAME, format!("src/main.c#{function}")).uri()
}

/// A corpus indexed before grounding hashes existed: two functions, each with
/// a source chunk and a summary, purpose and contract made by `MODEL`.
fn legacy_corpus(path: &Path) {
    let mut conn = Connection::open(path).unwrap();
    schema_19().to_latest(&mut conn).unwrap();
    assert_eq!(user_version(&conn), 19);

    conn.execute(
        "INSERT INTO corpora (id, name, kind, source, config, status, created_at)
         VALUES (?1, ?1, 'code', '/tmp/dummy', '{}', 'registered', '2026-01-01T00:00:00Z')",
        params![GAME],
    )
    .unwrap();
    for f in FUNCTIONS {
        let id = format!("{GAME}:{}", f.to_lowercase());
        let chunk_id = format!("chunk-{f}");
        let uri = location_uri(f);
        conn.execute(
            "INSERT INTO entities
               (id, corpus_id, canonical_name, kind, first_location_uri, last_location_uri)
             VALUES (?1, ?2, ?3, 'function', ?4, ?4)",
            params![id, GAME, f, uri],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks (id, corpus_id, kind, location_uri, content, byte_length, created_at)
             VALUES (?1, ?2, 'function', ?3, ?4, 40, '2026-01-01T00:00:00Z')",
            params![chunk_id, GAME, uri, format!("void {f}(void)\n{{\n}}\n")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entity_purposes (entity_id, corpus_id, purpose, model, model_tier, generated_at)
             VALUES (?1, ?2, 'an old purpose', ?3, 'unknown', '2026-01-01T00:00:00Z')",
            params![id, GAME, MODEL],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entity_contracts (entity_id, corpus_id, model, model_tier, generated_at)
             VALUES (?1, ?2, ?3, 'unknown', '2026-01-01T00:00:00Z')",
            params![id, GAME, MODEL],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO summaries
               (id, corpus_id, target_kind, target_id, depth, text, model, model_tier, generated_at)
             VALUES (?1, ?2, 'chunk', ?3, 'function', 'an old summary', ?4, 'unknown', '2026-01-01T00:00:00Z')",
            params![format!("sum-{f}"), GAME, chunk_id, MODEL],
        )
        .unwrap();
    }
}

fn columns(path: &Path, table: &str) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

// ── schema ───────────────────────────────────────────────────────────────────

#[test]
fn opening_a_schema_19_database_adds_the_grounding_hash_column_everywhere() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy.db");
    legacy_corpus(&path);
    for table in [
        "summaries",
        "entity_purposes",
        "entity_contracts",
        "summaries_history",
        "entity_purposes_history",
        "entity_contracts_history",
    ] {
        assert!(
            !columns(&path, table).contains(&"grounding_hash".to_string()),
            "{table} should not have it yet"
        );
    }

    SqliteBackend::open(&path).unwrap();

    for table in [
        "summaries",
        "entity_purposes",
        "entity_contracts",
        "summaries_history",
        "entity_purposes_history",
        "entity_contracts_history",
    ] {
        assert!(
            columns(&path, table).contains(&"grounding_hash".to_string()),
            "{table} gained grounding_hash"
        );
    }
    let conn = Connection::open(&path).unwrap();
    assert!(user_version(&conn) >= 20);
}

// ── artifacts from before the migration ──────────────────────────────────────

#[test]
fn artifacts_from_before_the_migration_read_back_without_a_hash() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy.db");
    legacy_corpus(&path);
    let db = SqliteBackend::open(&path).unwrap();

    for f in FUNCTIONS {
        let id = format!("{GAME}:{}", f.to_lowercase());
        let purpose = db
            .purpose_get(GAME, &id)
            .unwrap()
            .expect("purpose survives");
        assert_eq!(purpose.purpose, "an old purpose");
        assert_eq!(purpose.grounding_hash, None);

        let contract = db
            .contract_get(GAME, &id)
            .unwrap()
            .expect("contract survives");
        assert_eq!(contract.grounding_hash, None);

        let summary = db
            .summary_get(GAME, &SummaryTargetKind::Chunk, &format!("chunk-{f}"))
            .unwrap()
            .expect("summary survives");
        assert_eq!(summary.text, "an old summary");
        assert_eq!(summary.grounding_hash, None);
    }
}

#[tokio::test]
async fn a_corpus_without_facts_is_not_rederived_after_the_upgrade() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy.db");
    legacy_corpus(&path);
    let db = Arc::new(SqliteBackend::open(&path).unwrap());
    let corpus = db.corpus_get(GAME).unwrap().unwrap();
    let toy = Toy::new();
    let llm = Arc::new(DryRunProvider::new());

    for pass in [Pass::Purpose, Pass::Contract, Pass::Summarize] {
        toy.clear();
        let before = llm.call_count();
        let result = IndexPipeline {
            db: db.clone(),
            adapter: toy.clone(),
            llm: llm.clone(),
            embedder: None,
        }
        .run(
            &corpus,
            IndexOptions {
                passes: vec![pass.clone()],
                concurrency: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let name = pass.to_string();

        let mut derived = toy.take(&name);
        derived.retain(|d| d != CORPUS);
        assert!(derived.is_empty(), "{name} re-derived {derived:?}");
        if pass != Pass::Summarize {
            // (The corpus-level summary has no artifact yet, so it is the one
            // call a summarize run legitimately makes.)
            assert_eq!(llm.call_count(), before, "{name} made LLM calls");
        }
        let stats = &result.runs.iter().find(|r| r.pass == name).unwrap().stats;
        assert_eq!(stats.restaled, 0, "{name}");
    }
}

// ── history keeps the hash ───────────────────────────────────────────────────

fn seeded_backend(dir: &TempDir) -> (SqliteBackend, std::path::PathBuf) {
    let path = dir.path().join("fresh.db");
    let db = SqliteBackend::open(&path).unwrap();
    db.corpus_insert(&Corpus::new(
        GAME.into(),
        GAME.into(),
        "code".into(),
        "/tmp".into(),
    ))
    .unwrap();
    db.entity_upsert(&Entity::new(
        "game:fun_00001000".into(),
        GAME.into(),
        "FUN_00001000".into(),
        "function".into(),
    ))
    .unwrap();
    (db, path)
}

fn history_hashes(path: &Path, sql: &str) -> Vec<Option<String>> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| r.get::<_, Option<String>>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn superseding_a_purpose_copies_its_grounding_hash_into_history() {
    let dir = TempDir::new().unwrap();
    let (db, path) = seeded_backend(&dir);
    let purpose = |sha: &str, hash: &str| EntityPurpose {
        entity_id: "game:fun_00001000".into(),
        corpus_id: GAME.into(),
        purpose: format!("purpose at {sha}"),
        model: MODEL.into(),
        model_tier: "unknown".into(),
        generated_at: "2026-01-01T00:00:00Z".into(),
        provenance: Some(Provenance::concrete(sha)),
        grounding_hash: Some(hash.into()),
    };

    db.purpose_upsert(&purpose("sha-a", "hash-a")).unwrap();
    db.purpose_upsert(&purpose("sha-b", "hash-b")).unwrap();

    let head = db.purpose_get(GAME, "game:fun_00001000").unwrap().unwrap();
    assert_eq!(head.grounding_hash.as_deref(), Some("hash-b"));
    assert_eq!(
        history_hashes(
            &path,
            "SELECT grounding_hash FROM entity_purposes_history WHERE entity_id = 'game:fun_00001000'"
        ),
        vec![Some("hash-a".to_string())]
    );
}

#[test]
fn superseding_a_contract_copies_its_grounding_hash_into_history() {
    let dir = TempDir::new().unwrap();
    let (db, path) = seeded_backend(&dir);
    let contract = |sha: &str, hash: &str| EntityContract {
        entity_id: "game:fun_00001000".into(),
        corpus_id: GAME.into(),
        model: MODEL.into(),
        model_tier: "unknown".into(),
        generated_at: "2026-01-01T00:00:00Z".into(),
        provenance: Some(Provenance::concrete(sha)),
        grounding_hash: Some(hash.into()),
        ..EntityContract::default()
    };

    db.contract_upsert(&contract("sha-a", "hash-a")).unwrap();
    db.contract_upsert(&contract("sha-b", "hash-b")).unwrap();

    let head = db.contract_get(GAME, "game:fun_00001000").unwrap().unwrap();
    assert_eq!(head.grounding_hash.as_deref(), Some("hash-b"));
    assert_eq!(
        history_hashes(
            &path,
            "SELECT grounding_hash FROM entity_contracts_history WHERE entity_id = 'game:fun_00001000'"
        ),
        vec![Some("hash-a".to_string())]
    );
}

#[test]
fn superseding_a_summary_copies_its_grounding_hash_into_history() {
    let dir = TempDir::new().unwrap();
    let (db, path) = seeded_backend(&dir);
    let summary = |sha: &str, hash: &str| Summary {
        id: "sum-1".into(),
        corpus_id: GAME.into(),
        target_kind: SummaryTargetKind::Chunk,
        target_id: "chunk-1".into(),
        depth: "function".into(),
        text: format!("summary at {sha}"),
        model: MODEL.into(),
        model_tier: "unknown".into(),
        generated_at: "2026-01-01T00:00:00Z".into(),
        provenance: Some(Provenance::concrete(sha)),
        grounding_hash: Some(hash.into()),
    };

    db.summary_upsert(&summary("sha-a", "hash-a")).unwrap();
    db.summary_upsert(&summary("sha-b", "hash-b")).unwrap();

    let head = db
        .summary_get(GAME, &SummaryTargetKind::Chunk, "chunk-1")
        .unwrap()
        .unwrap();
    assert_eq!(head.grounding_hash.as_deref(), Some("hash-b"));
    assert_eq!(
        history_hashes(
            &path,
            "SELECT grounding_hash FROM summaries_history WHERE target_id = 'chunk-1'"
        ),
        vec![Some("hash-a".to_string())]
    );
}
