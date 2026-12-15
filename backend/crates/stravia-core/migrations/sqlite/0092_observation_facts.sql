-- Direct SQLx initialization is safe for empty sources only. Never discard a
-- source when an upgrade hook was skipped or interrupted.
CREATE TEMP TABLE observation_fact_cutover (
    ready INTEGER NOT NULL CHECK (ready = 3)
);
INSERT INTO observation_fact_cutover
    SELECT COUNT(*) FROM observation_fact_cursor
    WHERE completed = total
      AND (source <> 1 OR total = (SELECT COUNT(*) FROM observation_blocks))
      AND (source <> 2 OR total = (SELECT COUNT(*) FROM observation_tool_results));
DROP TABLE observation_fact_cutover;
DROP TABLE observation_fact_cursor;
DROP TABLE observation_blocks;
DROP TABLE observation_tool_results;

-- Admission and supersession metadata now belongs to the event that recorded it.
ALTER TABLE inference_run_observations DROP COLUMN inferred_retry;
ALTER TABLE inference_run_observations DROP COLUMN diagnostic_source_run_id;
ALTER TABLE inference_run_observations DROP COLUMN has_new_user;
ALTER TABLE inference_run_observations DROP COLUMN superseded_by;

CREATE INDEX observation_events_visible_idx ON observation_events(interaction_id, sequence)
    WHERE kind = 'client_visible_content' AND item_ordinal IS NOT NULL;
CREATE INDEX observation_event_contents_tool_idx ON observation_event_contents(tool_id, sequence)
    WHERE tool_id IS NOT NULL;

-- A missing block is distinct from a partial block. Only the latter is invalid.
CREATE TRIGGER observation_block_insert BEFORE INSERT ON observation_events
WHEN NOT (
        (NEW.item_ordinal IS NULL AND NEW.complete IS NULL AND NEW.model_turn_id IS NULL
         AND NEW.attempt_id IS NULL AND NEW.envelope IS NULL)
        OR (NEW.item_ordinal IS NOT NULL AND NEW.item_ordinal >= 0 AND NEW.complete IS NOT NULL
            AND typeof(NEW.item_ordinal) = 'integer' AND NEW.complete IN (0, 1)
            AND NEW.interaction_id IS NOT NULL AND NEW.run_id IS NOT NULL
            AND NEW.kind IN ('model_thinking', 'client_visible_content'))
)
BEGIN SELECT RAISE(ABORT, 'invalid observation block'); END;

CREATE TRIGGER observation_reference_insert BEFORE INSERT ON observation_event_contents
WHEN (NEW.tool_id IS NULL) <> (NEW.is_error IS NULL)
    OR NEW.is_error NOT IN (0, 1)
    OR NOT EXISTS (SELECT 1 FROM observation_events
        WHERE sequence = NEW.sequence AND (kind = 'client_tool_result') = (NEW.tool_id IS NOT NULL))
BEGIN SELECT RAISE(ABORT, 'invalid observation reference'); END;

CREATE TRIGGER observation_event_update BEFORE UPDATE ON observation_events
BEGIN SELECT RAISE(ABORT, 'observation facts are immutable'); END;
CREATE TRIGGER observation_reference_update BEFORE UPDATE ON observation_event_contents
BEGIN SELECT RAISE(ABORT, 'observation facts are immutable'); END;
