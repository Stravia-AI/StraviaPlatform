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
ALTER TABLE observation_events ADD CONSTRAINT observation_event_block CHECK (
        (item_ordinal IS NULL AND complete IS NULL AND model_turn_id IS NULL
         AND attempt_id IS NULL AND envelope IS NULL)
        OR (item_ordinal IS NOT NULL AND item_ordinal >= 0 AND complete IS NOT NULL
            AND interaction_id IS NOT NULL AND run_id IS NOT NULL
            AND kind IN ('model_thinking', 'client_visible_content'))
);
ALTER TABLE observation_event_contents ADD CONSTRAINT observation_reference_pair
    CHECK ((tool_id IS NULL) = (is_error IS NULL));

-- The immutable parent kind determines the reference family, even when two
-- writers append different ordinals concurrently.
CREATE FUNCTION check_observation_reference() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM observation_events
        WHERE sequence = NEW.sequence AND (kind = 'client_tool_result') = (NEW.tool_id IS NOT NULL)) THEN
        RAISE EXCEPTION 'observation reference does not match event kind';
    END IF;
    RETURN NEW;
END;
$$;
-- 可写 CTE 可先执行引用 INSERT。必须等整条语句的父事件全部可见再检查。
CREATE TRIGGER observation_reference_insert AFTER INSERT ON observation_event_contents
    FOR EACH ROW EXECUTE FUNCTION check_observation_reference();

CREATE FUNCTION reject_observation_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'observation facts are immutable';
END;
$$;
CREATE TRIGGER observation_event_update BEFORE UPDATE ON observation_events
    FOR EACH ROW EXECUTE FUNCTION reject_observation_update();
CREATE TRIGGER observation_reference_update BEFORE UPDATE ON observation_event_contents
    FOR EACH ROW EXECUTE FUNCTION reject_observation_update();
