-- Migration 022: the last cost estimate per (corpus, pass, selection).
--
-- `calli index --estimate` stores what it predicted so `calli inspect runs`
-- can show the estimate next to what the real run then used. `selection` is a
-- digest of the entity filter and grounding flags, so only a run of the same
-- selection is compared with it.

CREATE TABLE IF NOT EXISTS estimate_log (
    corpus_id       TEXT    NOT NULL,
    pass            TEXT    NOT NULL,
    selection       TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    model           TEXT    NOT NULL,
    calls           INTEGER NOT NULL,
    input_tokens    INTEGER NOT NULL,
    output_tokens   INTEGER NOT NULL,
    calibrated_from INTEGER,
    PRIMARY KEY (corpus_id, pass, selection),
    FOREIGN KEY (corpus_id) REFERENCES corpora(id) ON DELETE CASCADE
);
