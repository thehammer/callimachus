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

/// Percent-encode a path for a SQLite `file:` URI (keeps `/` and unreserved bytes).
fn uri_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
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
        Self::open_read_only_with(path, false)
    }

    /// Like [`Database::open_read_only`], for a long-lived process (the MCP
    /// and HTTP servers) over a store that may be rebuilt while it runs. It
    /// never opens `immutable`, so each query sees the newest committed
    /// snapshot; SQLite may create a `-shm` file next to the store.
    pub fn open_read_only_live(path: &Path) -> Result<Self> {
        Self::open_read_only_with(path, true)
    }

    fn open_read_only_with(path: &Path, live: bool) -> Result<Self> {
        let conn = Self::connect_read_only(path, live)?;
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
        if !path.exists() {
            return Ok(None);
        }
        let conn = Self::connect_read_only(path, false)?;
        Self::schema_version_of(&conn).map(Some)
    }

    /// A read-only connection. A one-shot read (`live` false) of a store with
    /// no `-wal` file at all opens `immutable`, so SQLite creates no side
    /// files. Any `-wal` file, even an empty one, may belong to a writer, and
    /// a long-lived (`live`) reader must see later commits: both open plain
    /// read-only, where SQLite may create a `-shm` file.
    fn connect_read_only(path: &Path, live: bool) -> Result<Connection> {
        use rusqlite::OpenFlags;
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let has_wal = std::path::Path::new(&wal).exists();
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if live || has_wal {
            return Ok(Connection::open_with_flags(path, flags)?);
        }
        let uri = format!("file:{}?immutable=1", uri_encode(&path.to_string_lossy()));
        Ok(Connection::open_with_flags(
            uri,
            flags | OpenFlags::SQLITE_OPEN_URI,
        )?)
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
    // ── read-only opens leave no side files ──────────────────────────────────

    /// Header bytes 18 and 19 of a SQLite file are 2 in WAL mode, 1 otherwise.
    fn is_wal_file(path: &Path) -> bool {
        let head = std::fs::read(path).unwrap();
        head[18] == 2 && head[19] == 2
    }

    /// A current-schema store with one corpus row, closed cleanly, in `dir`.
    fn closed_store(dir: &Path, wal: bool) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("current.pinakes");
        let db = Database::open(&path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO corpora (id, name, kind, source, created_at)
                 VALUES ('toy', 'Toy', 'code', '/x', 't')",
                [],
            )
            .unwrap();
        if !wal {
            db.conn()
                .pragma_update(None, "journal_mode", "delete")
                .unwrap();
        }
        drop(db);
        assert_eq!(is_wal_file(&path), wal, "fixture is in the intended mode");
        path
    }

    fn corpus_count(db: &Database) -> i64 {
        db.conn()
            .query_row("SELECT COUNT(*) FROM corpora", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_read_only_open_of_a_wal_store_creates_no_wal_or_shm_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = closed_store(&dir.path().join("plain"), true);
        let parent = path.parent().unwrap();
        let files = dir_files(parent);
        let before = fingerprint(&path);
        assert_eq!(files, vec!["current.pinakes".to_string()]);

        let db = Database::open_read_only(&path).unwrap();
        assert_eq!(corpus_count(&db), 1, "the data is readable");
        assert_eq!(
            dir_files(parent),
            files,
            "no -wal/-shm while the handle is open"
        );
        drop(db);
        assert_eq!(dir_files(parent), files, "none left behind either");
        assert_eq!(fingerprint(&path), before, "bytes and mtime unchanged");
    }

    #[test]
    fn a_read_only_open_of_a_rollback_journal_store_creates_no_side_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = closed_store(&dir.path().join("plain"), false);
        let parent = path.parent().unwrap();
        let files = dir_files(parent);
        let before = fingerprint(&path);

        let db = Database::open_read_only(&path).unwrap();
        assert_eq!(corpus_count(&db), 1);
        assert_eq!(dir_files(parent), files);
        drop(db);
        assert_eq!(dir_files(parent), files);
        assert_eq!(fingerprint(&path), before);
    }

    #[test]
    fn read_only_opens_leave_no_side_files_for_paths_with_spaces_and_uri_characters() {
        for name in ["my store", "a#b", "what?", "100%", "x y#z%20?q"] {
            for wal in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let path = closed_store(&dir.path().join(name), wal);
                let parent = path.parent().unwrap();
                let files = dir_files(parent);
                let before = fingerprint(&path);

                let db = Database::open_read_only(&path)
                    .unwrap_or_else(|e| panic!("{name} (wal={wal}): {e}"));
                assert_eq!(corpus_count(&db), 1, "{name} (wal={wal})");
                drop(db);
                assert_eq!(dir_files(parent), files, "{name} (wal={wal})");
                assert_eq!(fingerprint(&path), before, "{name} (wal={wal})");
            }
        }
    }

    #[test]
    fn a_read_only_open_sees_commits_still_sitting_in_a_live_writers_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.pinakes");
        let writer = Database::open(&path).unwrap();
        writer
            .conn()
            .execute(
                "INSERT INTO corpora (id, name, kind, source, created_at)
                 VALUES ('toy', 'Toy', 'code', '/x', 't')",
                [],
            )
            .unwrap();

        let reader = Database::open_read_only(&path).unwrap();
        assert_eq!(corpus_count(&reader), 1, "the unmerged commit is visible");
        assert!(
            reader.conn().execute("DELETE FROM corpora", []).is_err(),
            "still read-only"
        );
        drop(reader);
        assert_eq!(corpus_count(&writer), 1, "the writer is unharmed");
    }

    #[test]
    fn a_live_read_only_handle_sees_a_snapshot_written_after_it_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = closed_store(&dir.path().join("live"), true);
        let server = Database::open_read_only_live(&path).unwrap();
        assert_eq!(corpus_count(&server), 1);

        // A rebuild through a separate connection while the server is up.
        let writer = Database::open(&path).unwrap();
        writer
            .conn()
            .execute(
                "INSERT INTO corpora (id, name, kind, source, created_at)
                 VALUES ('new', 'New', 'code', '/y', 't')",
                [],
            )
            .unwrap();
        assert_eq!(corpus_count(&server), 2, "next query sees the new head");

        writer
            .conn()
            .execute("DELETE FROM corpora WHERE id = 'new'", [])
            .unwrap();
        writer
            .conn()
            .pragma_update(None, "wal_checkpoint", "TRUNCATE")
            .ok();
        assert_eq!(corpus_count(&server), 1, "and again after a checkpoint");
    }

    #[test]
    fn an_empty_wal_file_is_treated_as_a_possible_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = closed_store(&dir.path().join("emptywal"), true);
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        std::fs::write(&wal, b"").unwrap();
        // Not opened immutable: a later commit by a writer is visible.
        let reader = Database::open_read_only(&path).unwrap();
        let writer = Database::open(&path).unwrap();
        writer
            .conn()
            .execute(
                "INSERT INTO corpora (id, name, kind, source, created_at)
                 VALUES ('n2', 'N', 'code', '/z', 't')",
                [],
            )
            .unwrap();
        assert_eq!(corpus_count(&reader), 2);
    }

    #[test]
    fn schema_version_at_leaves_no_side_files_on_a_wal_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = closed_store(&dir.path().join("my store"), true);
        let parent = path.parent().unwrap();
        let files = dir_files(parent);
        assert_eq!(
            Database::schema_version_at(&path).unwrap(),
            Some(latest_schema_version())
        );
        assert_eq!(dir_files(parent), files);
    }
}
