//! Knowledge-base storage: registered evidence runs and build snapshots.

use crate::error::{CalError, Result};
use crate::storage::db::Database;
use rusqlite::{OptionalExtension, params};

/// Snapshots kept per corpus.
pub const SNAPSHOTS_KEPT: i64 = 2;

/// A stored build snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbSnapshotRow {
    pub seq: i64,
    pub input_digest: String,
    pub body: String,
}

/// Register a run. Re-adding the same id with the same path is a no-op; the
/// same id with a different path is refused.
pub fn run_add(db: &Database, corpus_id: &str, run_id: &str, path: &str) -> Result<()> {
    let existing: Option<String> = db
        .conn()
        .query_row(
            "SELECT path FROM kb_runs WHERE corpus_id = ?1 AND run_id = ?2",
            params![corpus_id, run_id],
            |r| r.get(0),
        )
        .optional()?;
    match existing {
        Some(p) if p == path => Ok(()),
        Some(p) => Err(CalError::Other(format!(
            "run {run_id:?} is already registered for corpus {corpus_id:?} at {p}"
        ))),
        None => {
            db.conn().execute(
                "INSERT INTO kb_runs (corpus_id, run_id, path) VALUES (?1, ?2, ?3)",
                params![corpus_id, run_id, path],
            )?;
            Ok(())
        }
    }
}

/// Registered runs `(run id, path)`, sorted by run id.
pub fn run_list(db: &Database, corpus_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = db
        .conn()
        .prepare("SELECT run_id, path FROM kb_runs WHERE corpus_id = ?1 ORDER BY run_id")?;
    let rows = stmt
        .query_map(params![corpus_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn run_remove(db: &Database, corpus_id: &str, run_id: &str) -> Result<bool> {
    // Re-adding the run starts from a full read of its files.
    db.conn().execute(
        "DELETE FROM kb_run_cache WHERE corpus_id = ?1 AND run_id = ?2",
        params![corpus_id, run_id],
    )?;
    let n = db.conn().execute(
        "DELETE FROM kb_runs WHERE corpus_id = ?1 AND run_id = ?2",
        params![corpus_id, run_id],
    )?;
    Ok(n > 0)
}

/// Store a snapshot as the newest, keeping the latest [`SNAPSHOTS_KEPT`].
pub fn snapshot_put(db: &Database, corpus_id: &str, digest: &str, body: &str) -> Result<i64> {
    let seq: i64 = db.conn().query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM kb_snapshots WHERE corpus_id = ?1",
        params![corpus_id],
        |r| r.get(0),
    )?;
    db.conn().execute(
        "INSERT INTO kb_snapshots (corpus_id, seq, input_digest, body) VALUES (?1, ?2, ?3, ?4)",
        params![corpus_id, seq, digest, body],
    )?;
    db.conn().execute(
        "DELETE FROM kb_snapshots WHERE corpus_id = ?1 AND seq <= ?2",
        params![corpus_id, seq - SNAPSHOTS_KEPT],
    )?;
    Ok(seq)
}

/// Stored snapshots, newest first (at most `limit`).
pub fn snapshot_latest(db: &Database, corpus_id: &str, limit: usize) -> Result<Vec<KbSnapshotRow>> {
    let mut stmt = db.conn().prepare(
        "SELECT seq, input_digest, body FROM kb_snapshots WHERE corpus_id = ?1
         ORDER BY seq DESC LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![corpus_id, limit as i64], |r| {
            Ok(KbSnapshotRow {
                seq: r.get(0)?,
                input_digest: r.get(1)?,
                body: r.get(2)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The newest snapshot's `(seq, input digest)`, without its body.
pub fn snapshot_head(db: &Database, corpus_id: &str) -> Result<Option<(i64, String)>> {
    Ok(db
        .conn()
        .query_row(
            "SELECT seq, input_digest FROM kb_snapshots WHERE corpus_id = ?1
             ORDER BY seq DESC LIMIT 1",
            params![corpus_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// A run's parse-cache row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbRunCacheRow {
    pub data_key: String,
    /// JSON of the per-file stats.
    pub stats: String,
    pub body: Vec<u8>,
}

/// The cache row of a run, if any.
pub fn run_cache_get(
    db: &Database,
    corpus_id: &str,
    run_id: &str,
) -> Result<Option<KbRunCacheRow>> {
    Ok(db
        .conn()
        .query_row(
            "SELECT data_key, stats, body FROM kb_run_cache WHERE corpus_id = ?1 AND run_id = ?2",
            params![corpus_id, run_id],
            |r| {
                Ok(KbRunCacheRow {
                    data_key: r.get(0)?,
                    stats: r.get(1)?,
                    body: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Store a run's cache row (replacing the previous one).
pub fn run_cache_put(
    db: &Database,
    corpus_id: &str,
    run_id: &str,
    row: &KbRunCacheRow,
) -> Result<()> {
    db.conn().execute(
        "INSERT OR REPLACE INTO kb_run_cache (corpus_id, run_id, data_key, stats, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![corpus_id, run_id, row.data_key, row.stats, row.body],
    )?;
    Ok(())
}

/// Drop cache rows of runs not in `keep`. Returns the rows removed.
pub fn run_cache_retain(db: &Database, corpus_id: &str, keep: &[String]) -> Result<usize> {
    let mut stmt = db
        .conn()
        .prepare("SELECT run_id FROM kb_run_cache WHERE corpus_id = ?1")?;
    let ids: Vec<String> = stmt
        .query_map(params![corpus_id], |r| r.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut removed = 0;
    for id in ids.iter().filter(|k| !keep.contains(k)) {
        removed += db.conn().execute(
            "DELETE FROM kb_run_cache WHERE corpus_id = ?1 AND run_id = ?2",
            params![corpus_id, id],
        )?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Database {
        let db = Database::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO corpora (id, name, kind, source, config, status, created_at)
                 VALUES ('c', 'C', 'binary-export', '/x', '{}', 'pending', 'now')",
                [],
            )
            .unwrap();
        db
    }

    #[test]
    fn runs_register_list_remove() {
        let db = db();
        run_add(&db, "c", "b", "/runs/b").unwrap();
        run_add(&db, "c", "a", "/runs/a").unwrap();
        run_add(&db, "c", "a", "/runs/a").unwrap();
        assert!(run_add(&db, "c", "a", "/elsewhere/a").is_err());
        assert_eq!(
            run_list(&db, "c").unwrap(),
            vec![
                ("a".into(), "/runs/a".into()),
                ("b".into(), "/runs/b".into())
            ]
        );
        assert!(run_remove(&db, "c", "a").unwrap());
        assert!(!run_remove(&db, "c", "a").unwrap());
    }

    #[test]
    fn run_cache_put_get_retain() {
        let db = db();
        let row = |k: &str| KbRunCacheRow {
            data_key: k.into(),
            stats: "{}".into(),
            body: k.as_bytes().to_vec(),
        };
        run_cache_put(&db, "c", "a", &row("one")).unwrap();
        run_cache_put(&db, "c", "b", &row("two")).unwrap();
        run_cache_put(&db, "c", "a", &row("uno")).unwrap();
        assert_eq!(run_cache_get(&db, "c", "a").unwrap(), Some(row("uno")));
        assert_eq!(run_cache_retain(&db, "c", &["b".into()]).unwrap(), 1);
        assert_eq!(run_cache_get(&db, "c", "a").unwrap(), None);
        assert_eq!(run_cache_get(&db, "c", "b").unwrap(), Some(row("two")));
    }

    #[test]
    fn snapshots_keep_the_latest_two() {
        let db = db();
        for i in 1..=3 {
            snapshot_put(&db, "c", &format!("d{i}"), &format!("{{\"n\":{i}}}")).unwrap();
        }
        let rows = snapshot_latest(&db, "c", 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].input_digest, "d3");
        assert_eq!(rows[1].input_digest, "d2");
        assert_eq!(snapshot_head(&db, "c").unwrap(), Some((3, "d3".into())));
    }
}
