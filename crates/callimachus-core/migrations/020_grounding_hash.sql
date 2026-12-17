-- Migration 020: grounding hash on LLM-derived artifacts.
--
-- Records, on each summary, purpose and contract, the hash of the grounding
-- (verified-context block + annotated source + mode; see
-- `indexing::grounding`) the artifact was derived with. A pass skips an entity
-- only when its artifact exists AND this hash equals the entity's current
-- grounding hash, so a changed fact re-derives exactly the entities whose
-- grounding changed.
--
-- No backfill: NULL means "made before grounding hashes were recorded" and is
-- treated as equal to the hash of an empty grounding, so corpora without facts
-- are not re-derived after upgrading.
--
-- The history tables mirror the head tables.
--
-- FORWARD-ONLY (project convention). rusqlite_migration wraps this in a
-- single transaction.

ALTER TABLE summaries                ADD COLUMN grounding_hash TEXT;
ALTER TABLE summaries_history        ADD COLUMN grounding_hash TEXT;
ALTER TABLE entity_purposes          ADD COLUMN grounding_hash TEXT;
ALTER TABLE entity_purposes_history  ADD COLUMN grounding_hash TEXT;
ALTER TABLE entity_contracts         ADD COLUMN grounding_hash TEXT;
ALTER TABLE entity_contracts_history ADD COLUMN grounding_hash TEXT;
