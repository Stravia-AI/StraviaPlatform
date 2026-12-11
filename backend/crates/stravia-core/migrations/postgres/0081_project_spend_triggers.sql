-- Credit `project_spend` atomically alongside `api_key_spend` whenever a
-- target attempt transitions into `billing_state = 'charged'`. Resolves the
-- API key's current `project_id` at charge time so reassigning a key preserves
-- historical project spend on the old project and attributes new spend to the
-- new project.

CREATE OR REPLACE FUNCTION project_spend_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.billing_state = 'charged'
        AND (TG_OP = 'INSERT' OR OLD.billing_state IS DISTINCT FROM 'charged') THEN
        INSERT INTO project_spend (
            project_id,
            spent_custom_nanos,
            spent_usd_unconverted_nanos,
            reset_at,
            updated_at
        )
        SELECT
            k.project_id,
            CASE WHEN NEW.billing_custom_nanos IS NOT NULL THEN NEW.billing_custom_nanos ELSE 0 END,
            CASE WHEN NEW.billing_custom_nanos IS NULL THEN COALESCE(NEW.billing_usd_nanos, 0) ELSE 0 END,
            NULL,
            to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
        FROM model_turn_observations t
        JOIN api_keys k ON k.id = t.api_key_id
        WHERE t.id = NEW.model_turn_id
          AND t.api_key_id IS NOT NULL
          AND EXISTS (SELECT 1 FROM projects p WHERE p.id = k.project_id)
        ON CONFLICT(project_id) DO UPDATE SET
            spent_custom_nanos = project_spend.spent_custom_nanos + excluded.spent_custom_nanos,
            spent_usd_unconverted_nanos = project_spend.spent_usd_unconverted_nanos + excluded.spent_usd_unconverted_nanos,
            updated_at = excluded.updated_at;
    END IF;
    RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS project_spend_credit ON target_attempt_observations;
CREATE TRIGGER project_spend_credit AFTER INSERT OR UPDATE OF billing_state ON target_attempt_observations
FOR EACH ROW EXECUTE FUNCTION project_spend_credit();
