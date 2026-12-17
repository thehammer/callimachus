-- Migration 022: parsed evidence-run data, cached by the runs' file hashes.
--
-- A knowledge-base build verifies every run's files by sha256 on each build,
-- but parses a run's data files only when no parsed copy with the same file
-- hashes is stored here, so adding one run parses only that run. Rows whose
-- key no registered run has any more are pruned after each build.

CREATE TABLE IF NOT EXISTS kb_run_cache (
    corpus_id TEXT NOT NULL,
    data_key  TEXT NOT NULL,
    body      TEXT NOT NULL,
    PRIMARY KEY (corpus_id, data_key),
    FOREIGN KEY (corpus_id) REFERENCES corpora(id) ON DELETE CASCADE
);
