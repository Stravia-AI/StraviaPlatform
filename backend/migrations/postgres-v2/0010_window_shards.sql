-- 旧时钟只供 v1 导入与首次初始化；历史前缀完整保留在 0 号分片。
-- 切换前必须停掉所有旧写者，旧版不认识分片前缀。
CREATE TABLE instance_window_shard_state (
    instance_id TEXT NOT NULL CHECK (length(btrim(instance_id)) > 0),
    shard_id SMALLINT NOT NULL CHECK (shard_id BETWEEN 0 AND 31),
    last_clock_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (instance_id, shard_id)
) WITH (fillfactor=75, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);

ALTER TABLE instance_window_counts
    ADD COLUMN shard_id SMALLINT NOT NULL DEFAULT 0 CHECK (shard_id BETWEEN 0 AND 31),
    DROP CONSTRAINT instance_window_counts_pkey,
    DROP CONSTRAINT instance_window_counts_instance_id_cumulative_key,
    ADD PRIMARY KEY (instance_id, shard_id, started_at),
    ADD UNIQUE (instance_id, shard_id, cumulative);
ALTER TABLE instance_window_counts SET (fillfactor=80, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50);
ALTER TABLE instance_window_minute_buckets
    DROP CONSTRAINT instance_window_minute_buckets_shard_check,
    ADD CHECK (shard BETWEEN 0 AND 31);
