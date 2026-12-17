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
