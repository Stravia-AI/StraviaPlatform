-- Like parent_interaction_id, run lineage can cross UTC midnight. A same-day
-- FK rejects valid continuations; a cross-partition FK would block O(1)
-- DETACH PARTITION CONCURRENTLY. Keep parent_run_id and idx_inference_runs_parent
-- for lineage lookups and explicit SET NULL during row-level retention.
ALTER TABLE inference_run_observations
    DROP CONSTRAINT IF EXISTS inference_run_observations_partition_day_parent_run_id_fkey;
