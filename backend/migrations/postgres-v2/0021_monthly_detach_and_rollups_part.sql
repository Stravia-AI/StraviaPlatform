-- 采样和遥测允许按月独立卸载。写端先锁定所属实体；删除触发器在同一事务
-- 内清理已提交的采样和遥测，覆盖管理端及直接 SQL。
ALTER TABLE provider_allowance_samples DROP CONSTRAINT provider_allowance_samples_provider_id_fkey;
ALTER TABLE provider_allowance_samples_v2 DROP CONSTRAINT provider_allowance_samples_v2_provider_id_fkey;
ALTER TABLE worker_telemetry_buckets DROP CONSTRAINT worker_telemetry_buckets_worker_id_fkey;
ALTER TABLE worker_telemetry_gpu_buckets DROP CONSTRAINT worker_telemetry_gpu_buckets_worker_id_bucket_start_fkey;

-- v1 导入失败回滚只清理本次创建的表；与 0015/0019 一样允许原库重建函数。
CREATE OR REPLACE FUNCTION delete_provider_samples() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM provider_allowance_samples WHERE provider_id = OLD.id;
    DELETE FROM provider_allowance_samples_v2 WHERE provider_id = OLD.id;
    RETURN OLD;
END $$;
CREATE TRIGGER delete_provider_samples AFTER DELETE ON providers
    FOR EACH ROW EXECUTE FUNCTION delete_provider_samples();

CREATE OR REPLACE FUNCTION delete_worker_telemetry() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- 同月 GPU 叶子由复合外键级联。
    DELETE FROM worker_telemetry_buckets WHERE worker_id = OLD.id;
    RETURN OLD;
END $$;
CREATE TRIGGER delete_worker_telemetry AFTER DELETE ON workers
    FOR EACH ROW EXECUTE FUNCTION delete_worker_telemetry();

DO $$
DECLARE leaf text;
BEGIN
    FOR leaf IN SELECT relname FROM pg_class JOIN pg_inherits ON oid = inhrelid
                WHERE inhparent = 'worker_telemetry_gpu_buckets'::regclass
    LOOP
        IF leaf !~ '^worker_telemetry_gpu_buckets_p[0-9]{6}$' THEN
            RAISE EXCEPTION 'unexpected telemetry partition %', leaf;
        END IF;
        EXECUTE format('ALTER TABLE %I ADD CONSTRAINT fk_telemetry_bucket FOREIGN KEY (worker_id, bucket_start)
                        REFERENCES %I(worker_id, bucket_start) ON DELETE CASCADE',
                       leaf, 'worker_telemetry_buckets_p' || right(leaf, 6));
    END LOOP;
END $$;

-- 保留虚拟生成列、约束及默认值。原表在整个复制与校验期间禁止并发写入；
-- 预建存量月份、尚未折叠的 outbox 月份及当前至未来两个月，均使用 UTC 边界。
LOCK TABLE usage_rollups_15m, model_rollups_15m IN ACCESS EXCLUSIVE MODE;
ALTER TABLE usage_rollups_15m RENAME TO usage_rollups_15m_old;
ALTER TABLE model_rollups_15m RENAME TO model_rollups_15m_old;
CREATE TABLE usage_rollups_15m (LIKE usage_rollups_15m_old INCLUDING ALL EXCLUDING INDEXES)
    PARTITION BY RANGE (bucket_start);
CREATE TABLE model_rollups_15m (LIKE model_rollups_15m_old INCLUDING ALL EXCLUDING INDEXES)
    PARTITION BY RANGE (bucket_start);
ALTER TABLE usage_rollups_15m ALTER COLUMN tenant_id SET STATISTICS 1000;
ALTER TABLE usage_rollups_15m ALTER COLUMN owner_user_id SET STATISTICS 1000;

DO $$
DECLARE
    parent text;
    month_start timestamp;
    cols text;
    differs boolean;
BEGIN
    FOR month_start IN
        SELECT date_trunc('month', bucket_start AT TIME ZONE 'UTC') FROM usage_rollups_15m_old
        UNION SELECT date_trunc('month', bucket_start AT TIME ZONE 'UTC') FROM model_rollups_15m_old
        UNION SELECT date_trunc('month', bucket_start AT TIME ZONE 'UTC') FROM stats_rollup_outbox
        UNION SELECT date_trunc('month', now() AT TIME ZONE 'UTC') + make_interval(months => n)
              FROM generate_series(0, 2) n
    LOOP
        FOREACH parent IN ARRAY ARRAY['usage_rollups_15m', 'model_rollups_15m'] LOOP
            EXECUTE format('CREATE TABLE %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L)
                            WITH (fillfactor=75, autovacuum_vacuum_scale_factor=0.02, autovacuum_vacuum_threshold=50)',
                           parent || '_p' || to_char(month_start, 'YYYYMM'), parent,
                           month_start AT TIME ZONE 'UTC', (month_start + interval '1 month') AT TIME ZONE 'UTC');
            -- PG18 的叶子不继承父表列级统计目标，与维护器和历史导入的建叶策略一致。
            IF parent = 'usage_rollups_15m' THEN
                EXECUTE format('ALTER TABLE %I ALTER COLUMN tenant_id SET STATISTICS 1000,
                                ALTER COLUMN owner_user_id SET STATISTICS 1000',
                               parent || '_p' || to_char(month_start, 'YYYYMM'));
            END IF;
        END LOOP;
    END LOOP;
    FOREACH parent IN ARRAY ARRAY['usage_rollups_15m', 'model_rollups_15m'] LOOP
        SELECT string_agg(quote_ident(attname), ', ' ORDER BY attnum) INTO cols FROM pg_attribute
        WHERE attrelid = parent::regclass AND attnum > 0 AND NOT attisdropped AND attgenerated = '';
        EXECUTE format('INSERT INTO %I (%s) SELECT %s FROM %I', parent, cols, cols, parent || '_old');
        -- record_send 保留整行二进制表示（含纳单位金额与 NULL）；EXCEPT ALL 保留重复次数。
        EXECUTE format('SELECT EXISTS (
            (SELECT record_send(a) FROM %1$I a EXCEPT ALL SELECT record_send(b) FROM %2$I b)
            UNION ALL
            (SELECT record_send(b) FROM %2$I b EXCEPT ALL SELECT record_send(a) FROM %1$I a))',
            parent || '_old', parent) INTO differs;
        IF differs THEN RAISE EXCEPTION 'rollup migration mismatch: %', parent; END IF;
    END LOOP;
END $$;
DROP TABLE usage_rollups_15m_old, model_rollups_15m_old;
ALTER TABLE usage_rollups_15m ADD PRIMARY KEY (scope, identity, bucket_start);
CREATE INDEX idx_usage_rollups_15m_window ON usage_rollups_15m (scope, bucket_start);
CREATE INDEX idx_usage_rollups_15m_owner_user ON usage_rollups_15m (owner_user_id, bucket_start)
    WHERE owner_user_id IS NOT NULL;
CREATE INDEX idx_usage_rollups_15m_end_user ON usage_rollups_15m (tenant_id, end_user_id, bucket_start)
    WHERE end_user_id IS NOT NULL;
ALTER TABLE model_rollups_15m ADD PRIMARY KEY (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key);
CREATE INDEX idx_model_rollups_15m_window ON model_rollups_15m (filter_scope, model_kind, bucket_start);

-- 旧微秒行（NULL）按原时刻计数，自然过期；新桶只存秒内偏移，精确裁剪 (t-60s,t] 两端。
ALTER TABLE rpm_window_counters ADD COLUMN offsets_us integer[];
CREATE OR REPLACE FUNCTION rpm_window_hits(s smallint, subject text, as_of timestamptz)
RETURNS TABLE (started timestamptz, hits integer, offsets_us integer[])
LANGUAGE sql STABLE AS $$
    SELECT window_start, coalesce(cardinality(active), request_count), active
    FROM (
        SELECT window_start, request_count,
            CASE WHEN c.offsets_us IS NOT NULL AND
                      (window_start <= as_of - interval '60 seconds' OR window_start + interval '1 second' > as_of)
                 THEN ARRAY(SELECT us FROM unnest(c.offsets_us) us
                            WHERE window_start + us * interval '1 microsecond' > as_of - interval '60 seconds'
                              AND window_start + us * interval '1 microsecond' <= as_of)
                 ELSE c.offsets_us END AS active
        FROM rpm_window_counters c
        WHERE scope = s AND subject_id = subject
          AND window_start >= date_trunc('second', as_of) - interval '60 seconds' AND window_start <= as_of
          AND (c.offsets_us IS NOT NULL OR window_start > as_of - interval '60 seconds')
    ) buckets
$$;
