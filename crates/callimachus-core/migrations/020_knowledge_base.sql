-- Migration 020: knowledge-base evidence runs and build snapshots.
--
-- kb_runs registers evidence-run folders per corpus (the folders stay where
-- they are; only the absolute path and the run id are stored).
-- kb_snapshots keeps the latest build results per corpus (the store prunes
-- to the latest two), so a build can report what changed since the last one.

CREATE TABLE IF NOT EXISTS kb_runs (
    corpus_id TEXT NOT NULL,
    run_id    TEXT NOT NULL,
    path      TEXT NOT NULL,
    PRIMARY KEY (corpus_id, run_id),
    FOREIGN KEY (corpus_id) REFERENCES corpora(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS kb_snapshots (
    corpus_id    TEXT    NOT NULL,
    seq          INTEGER NOT NULL,
    input_digest TEXT    NOT NULL,
    body         TEXT    NOT NULL,
    PRIMARY KEY (corpus_id, seq),
    FOREIGN KEY (corpus_id) REFERENCES corpora(id) ON DELETE CASCADE
);
