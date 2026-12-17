-- Migration 022: parsed evidence-run data, one cache row per registered run.
--
-- A knowledge-base build verifies every run's files on each build. The row
-- holds the run's compact parsed data (`body`), the key of its data files'
-- hashes, and per listed file the size, mtime and sha256 recorded when it was
-- last hashed (`stats`, JSON): a file whose size and mtime still match is not
-- read again. Rows of runs that are no longer registered are pruned after
-- each build; a run that is registered but temporarily unresolved keeps its
-- row.

-- The table is only a cache: drop any earlier development shape of it.
DROP TABLE IF EXISTS kb_run_cache;

CREATE TABLE IF NOT EXISTS kb_run_cache (
    corpus_id TEXT NOT NULL,
    run_id    TEXT NOT NULL,
    data_key  TEXT NOT NULL,
    stats     TEXT NOT NULL,
    body      BLOB NOT NULL,
    PRIMARY KEY (corpus_id, run_id),
    FOREIGN KEY (corpus_id) REFERENCES corpora(id) ON DELETE CASCADE
);
