use crate::error::Result;
use rusqlite::Connection;
use rusqlite_migration::{M, Migrations};
use std::path::Path;

/// The schema version a store has after every migration is applied.
pub fn latest_schema_version() -> u32 {
    migration_list().len() as u32
}

fn migrations() -> Migrations<'static> {
    Migrations::new(migration_list())
}

fn migration_list() -> Vec<M<'static>> {
    vec![
        M::up(include_str!("../../migrations/001_initial.sql")),
        M::up(include_str!("../../migrations/002_fts.sql")),
        M::up(include_str!("../../migrations/003_embeddings.sql")),
        M::up(include_str!("../../migrations/004_libraries.sql")),
        M::up(include_str!("../../migrations/005_collections.sql")),
        M::up(include_str!("../../migrations/006_contracts_themes.sql")),
        M::up(include_str!("../../migrations/007_pipeline_version.sql")),
        M::up(include_str!("../../migrations/008_kind_taxonomy.sql")),
        M::up(include_str!("../../migrations/009_change_manifest.sql")),
        M::up(include_str!(
            "../../migrations/010_multi_model_artifacts.sql"
        )),
        M::up(include_str!("../../migrations/011_scholia.sql")),
        M::up(include_str!(
            "../../migrations/012_provenance_and_history.sql"
        )),
        M::up(include_str!("../../migrations/013_honest_provenance.sql")),
        M::up(include_str!("../../migrations/014_backfill_cursor.sql")),
        M::up(include_str!(
            "../../migrations/015_edge_occurrence_count.sql"
        )),
        M::up(include_str!("../../migrations/016_edge_origin_scope.sql")),
        M::up(include_str!("../../migrations/017_line_spans.sql")),
        M::up(include_str!(
            "../../migrations/018_drop_legacy_version_columns.sql"
        )),
        M::up(include_str!("../../migrations/019_chunk_language.sql")),
        M::up(include_str!("../../migrations/020_grounding_hash.sql")),
        M::up(include_str!("../../migrations/021_knowledge_base.sql")),
        M::up(include_str!("../../migrations/022_kb_run_cache.sql")),
        M::up(include_str!("../../migrations/023_estimate_log.sql")),
    ]
}

/// Owned database handle. Wraps a `rusqlite::Connection` and ensures
/// all schema migrations have been applied on open.
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open (or create) a database at the given path, running any pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let mut conn = Connection::open(path)?;
        Self::configure(&conn)?;
        migrations().to_latest(&mut conn)?;
        Ok(Self { conn })
    }

    /// Open an existing database without changing it: the connection is
    /// read-only and no migration runs. A store older than this binary's
    /// schema is refused with a message naming `calli migrate`; the file is
    /// never upgraded as a side effect of reading it.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let found = Self::schema_version_of(&conn)?;
        let latest = latest_schema_version();
        if found < latest {
            return Err(crate::error::CalError::Other(format!(
                "store is at schema {found}; run `calli migrate` (or any write command) to upgrade"
            )));
        }
        conn.pragma_update(None, "foreign_keys", "on")?;
        Ok(Self { conn })
    }

    /// The schema version of the store at `path` (0 when it has no schema),
    /// read without changing it. `None` when there is no file.
    pub fn schema_version_at(path: &Path) -> Result<Option<u32>> {
        use rusqlite::OpenFlags;
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::schema_version_of(&conn).map(Some)
    }

    fn schema_version_of(conn: &Connection) -> Result<u32> {
        let v: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        Ok(v.max(0) as u32)
    }

    /// Open an in-memory database. Useful for tests.
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        Self::configure(&conn)?;
        migrations().to_latest(&mut conn)?;
        Ok(Self { conn })
    }

    fn configure(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "journal_mode", "wal")?;
        conn.pragma_update(None, "foreign_keys", "on")?;
        conn.pragma_update(None, "synchronous", "normal")?;
        Ok(())
    }

    /// Access the underlying connection for store operations.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Mutable access for transactions.
    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_in_memory() {
        let db = Database::open_in_memory().unwrap();
        // Verify schema exists
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM corpora", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn schema_19_store_upgrades_through_020_and_021() {
        // Migrations are forward-only: there are no down steps.
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 19).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM kb_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn schema_21_store_upgrades_through_022() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 21).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM kb_run_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    // ── read-only opens never migrate ────────────────────────────────────────

    /// A file store frozen at `version`, with its bytes and mtime.
    fn store_at(dir: &Path, version: usize) -> std::path::PathBuf {
        let path = dir.join("old.pinakes");
        let mut conn = Connection::open(&path).unwrap();
        migrations().to_version(&mut conn, version).unwrap();
        drop(conn);
        path
    }

    fn fingerprint(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).unwrap().modified().unwrap(),
        )
    }

    fn dir_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn open_read_only_refuses_an_older_store_and_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_at(dir.path(), 19);
        let files = dir_files(dir.path());
        let before = fingerprint(&path);

        let err = Database::open_read_only(&path).err().expect("must refuse");
        assert!(
            err.to_string()
                .contains("store is at schema 19; run `calli migrate`"),
            "{err}"
        );
        let err = crate::storage::SqliteBackend::open_read_only(&path)
            .err()
            .expect("must refuse");
        assert!(
            err.to_string()
                .contains("store is at schema 19; run `calli migrate`"),
            "{err}"
        );

        assert_eq!(fingerprint(&path), before, "bytes and mtime unchanged");
        assert_eq!(dir_files(dir.path()), files, "no side files appear");
        let conn = Connection::open(&path).unwrap();
        let v: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 19, "still schema 19");
    }

    #[test]
    fn open_read_only_reads_a_store_at_the_latest_schema_and_cannot_write_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.pinakes");
        drop(Database::open(&path).unwrap());

        let db = Database::open_read_only(&path).unwrap();
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM corpora", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        assert!(
            db.conn()
                .execute("CREATE TABLE scribble (x INTEGER)", [])
                .is_err(),
            "a read-only handle cannot write"
        );
    }

    #[test]
    fn open_still_migrates_an_older_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_at(dir.path(), 19);
        drop(Database::open(&path).unwrap());
        assert_eq!(
            Database::schema_version_at(&path).unwrap(),
            Some(latest_schema_version())
        );
        Database::open_read_only(&path).expect("now current, so readable");
    }

    #[test]
    fn schema_version_at_reports_the_version_without_changing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_at(dir.path(), 19);
        let before = fingerprint(&path);
        assert_eq!(Database::schema_version_at(&path).unwrap(), Some(19));
        assert_eq!(fingerprint(&path), before);
        assert_eq!(
            Database::schema_version_at(&dir.path().join("absent")).unwrap(),
            None
        );
    }
}
