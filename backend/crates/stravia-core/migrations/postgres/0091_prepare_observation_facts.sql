-- Leave old sources intact until the locked conversion has committed every batch.
ALTER TABLE observation_events ADD COLUMN model_turn_id TEXT;
ALTER TABLE observation_events ADD COLUMN attempt_id TEXT;
ALTER TABLE observation_events ADD COLUMN item_ordinal BIGINT;
ALTER TABLE observation_events ADD COLUMN complete BOOLEAN;
ALTER TABLE observation_events ADD COLUMN envelope BYTEA;
ALTER TABLE observation_event_contents ADD COLUMN tool_id TEXT;
ALTER TABLE observation_event_contents ADD COLUMN is_error BOOLEAN;

-- The initial key sorts before even (INT64_MIN, 0). Event-only sources use ordinal 0.
CREATE TABLE observation_fact_cursor (
    source INTEGER PRIMARY KEY CHECK (source BETWEEN 0 AND 2),
    last_sequence BIGINT NOT NULL DEFAULT (-9223372036854775808),
    last_ordinal BIGINT NOT NULL DEFAULT -1,
    completed BIGINT NOT NULL DEFAULT 0 CHECK (completed BETWEEN 0 AND total),
    total BIGINT NOT NULL
);
INSERT INTO observation_fact_cursor(source, total)
    SELECT 0, COUNT(*) FROM observation_events
    WHERE kind IN ('run_admitted','run_state_changed','request_failed')
    UNION ALL SELECT 1, COUNT(*) FROM observation_blocks
    UNION ALL SELECT 2, COUNT(*) FROM observation_tool_results;
