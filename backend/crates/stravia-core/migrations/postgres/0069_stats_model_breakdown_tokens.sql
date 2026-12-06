-- 为模型分布窄桶补齐输入、输出、缓存读取与缓存写入 Token 聚合列，
-- 支撑悬停或选中路由模型 / 底层调用模型时同步展示其 Token 构成占比。

-- 1. 窄桶表与检查点表新增 Token 汇总及已知计数列。
ALTER TABLE stats_model_breakdown_buckets
    ADD COLUMN input_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN input_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN output_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN output_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_read_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_read_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_write_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_write_tokens_known BIGINT NOT NULL DEFAULT 0;

ALTER TABLE stats_model_breakdown_checkpoints
    ADD COLUMN input_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN input_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN output_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN output_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_read_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_read_tokens_known BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_write_tokens_sum BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN cache_write_tokens_known BIGINT NOT NULL DEFAULT 0;

-- 2. 重建源视图：保留既有请求计数口径，同时与 stats_usage_attempt_source 对齐 Token 统计口径，
-- 并新增 api_key × route 的 attempt Token 支路（request_count=0，由 turn_source 维护请求数）。
DROP VIEW stats_model_breakdown_turn_source;
DROP VIEW stats_model_breakdown_attempt_source;

CREATE VIEW stats_model_breakdown_turn_source AS
SELECT
    'turn'::TEXT AS source_kind,
    t.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count,
    0::BIGINT AS input_tokens_sum,
    0::BIGINT AS input_tokens_known,
    0::BIGINT AS output_tokens_sum,
    0::BIGINT AS output_tokens_known,
    0::BIGINT AS cache_read_tokens_sum,
    0::BIGINT AS cache_read_tokens_known,
    0::BIGINT AS cache_write_tokens_sum,
    0::BIGINT AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> '';

CREATE VIEW stats_model_breakdown_attempt_source AS
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'provider'::TEXT AS filter_scope,
    a.provider_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'provider'::TEXT AS filter_scope,
    a.provider_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'upstream'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
UNION ALL
SELECT
    'attempt'::TEXT AS source_kind,
    a.id AS source_id,
    'api_key'::TEXT AS filter_scope,
    t.api_key_id AS filter_id,
    'route'::TEXT AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    ''::TEXT AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0::BIGINT AS request_count,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END)::BIGINT AS input_tokens_sum,
    (CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS input_tokens_known,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END)::BIGINT AS output_tokens_sum,
    (CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS output_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END)::BIGINT AS cache_read_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_read_tokens_known,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END)::BIGINT AS cache_write_tokens_sum,
    (CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END)::BIGINT AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> '';

-- 3. 更新触发器函数并重建 attempt_update 触发器，增量结转全部 Token 列。
CREATE OR REPLACE FUNCTION stats_model_breakdown_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO stats_model_breakdown_buckets (
        filter_scope, filter_id, model_kind, bucket_start,
        provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    ) VALUES (
        NEW.filter_scope, NEW.filter_id, NEW.model_kind, NEW.bucket_start,
        NEW.provider_id, NEW.model_key, NEW.label, NEW.request_count,
        NEW.input_tokens_sum, NEW.input_tokens_known,
        NEW.output_tokens_sum, NEW.output_tokens_known,
        NEW.cache_read_tokens_sum, NEW.cache_read_tokens_known,
        NEW.cache_write_tokens_sum, NEW.cache_write_tokens_known
    )
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = stats_model_breakdown_buckets.request_count + EXCLUDED.request_count,
        input_tokens_sum = stats_model_breakdown_buckets.input_tokens_sum + EXCLUDED.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_buckets.input_tokens_known + EXCLUDED.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_buckets.output_tokens_sum + EXCLUDED.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_buckets.output_tokens_known + EXCLUDED.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_buckets.cache_read_tokens_sum + EXCLUDED.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_buckets.cache_read_tokens_known + EXCLUDED.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_buckets.cache_write_tokens_sum + EXCLUDED.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_buckets.cache_write_tokens_known + EXCLUDED.cache_write_tokens_known;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_delta() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO stats_model_breakdown_buckets (
        filter_scope, filter_id, model_kind, bucket_start,
        provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    ) VALUES (
        NEW.filter_scope, NEW.filter_id, NEW.model_kind, NEW.bucket_start,
        NEW.provider_id, NEW.model_key, NEW.label, NEW.request_count - OLD.request_count,
        NEW.input_tokens_sum - OLD.input_tokens_sum, NEW.input_tokens_known - OLD.input_tokens_known,
        NEW.output_tokens_sum - OLD.output_tokens_sum, NEW.output_tokens_known - OLD.output_tokens_known,
        NEW.cache_read_tokens_sum - OLD.cache_read_tokens_sum, NEW.cache_read_tokens_known - OLD.cache_read_tokens_known,
        NEW.cache_write_tokens_sum - OLD.cache_write_tokens_sum, NEW.cache_write_tokens_known - OLD.cache_write_tokens_known
    )
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = stats_model_breakdown_buckets.request_count + EXCLUDED.request_count,
        input_tokens_sum = stats_model_breakdown_buckets.input_tokens_sum + EXCLUDED.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_buckets.input_tokens_known + EXCLUDED.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_buckets.output_tokens_sum + EXCLUDED.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_buckets.output_tokens_known + EXCLUDED.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_buckets.cache_read_tokens_sum + EXCLUDED.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_buckets.cache_read_tokens_known + EXCLUDED.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_buckets.cache_write_tokens_sum + EXCLUDED.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_buckets.cache_write_tokens_known + EXCLUDED.cache_write_tokens_known;
    DELETE FROM stats_model_breakdown_buckets
    WHERE filter_scope = NEW.filter_scope
      AND filter_id = NEW.filter_id
      AND model_kind = NEW.model_kind
      AND bucket_start = NEW.bucket_start
      AND provider_id = NEW.provider_id
      AND model_key = NEW.model_key
      AND request_count <= 0
      AND input_tokens_known <= 0
      AND output_tokens_known <= 0
      AND cache_read_tokens_known <= 0
      AND cache_write_tokens_known <= 0;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_debit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (OLD.source_kind = 'attempt' AND EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id))
       OR (OLD.source_kind <> 'attempt' AND EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id))
    THEN
        UPDATE stats_model_breakdown_buckets
        SET request_count = request_count - OLD.request_count,
            input_tokens_sum = input_tokens_sum - OLD.input_tokens_sum,
            input_tokens_known = input_tokens_known - OLD.input_tokens_known,
            output_tokens_sum = output_tokens_sum - OLD.output_tokens_sum,
            output_tokens_known = output_tokens_known - OLD.output_tokens_known,
            cache_read_tokens_sum = cache_read_tokens_sum - OLD.cache_read_tokens_sum,
            cache_read_tokens_known = cache_read_tokens_known - OLD.cache_read_tokens_known,
            cache_write_tokens_sum = cache_write_tokens_sum - OLD.cache_write_tokens_sum,
            cache_write_tokens_known = cache_write_tokens_known - OLD.cache_write_tokens_known
        WHERE filter_scope = OLD.filter_scope
          AND filter_id = OLD.filter_id
          AND model_kind = OLD.model_kind
          AND bucket_start = OLD.bucket_start
          AND provider_id = OLD.provider_id
          AND model_key = OLD.model_key;
        DELETE FROM stats_model_breakdown_buckets
        WHERE filter_scope = OLD.filter_scope
          AND filter_id = OLD.filter_id
          AND model_kind = OLD.model_kind
          AND bucket_start = OLD.bucket_start
          AND provider_id = OLD.provider_id
          AND model_key = OLD.model_key
          AND request_count <= 0
          AND input_tokens_known <= 0
          AND output_tokens_known <= 0
          AND cache_read_tokens_known <= 0
          AND cache_write_tokens_known <= 0;
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_turn_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_model_breakdown_checkpoints
        WHERE source_kind = 'turn' AND source_id = OLD.id
          AND NOT EXISTS (
              SELECT 1 FROM stats_model_breakdown_turn_source AS s
              WHERE s.source_id = NEW.id
                AND s.filter_scope = stats_model_breakdown_checkpoints.filter_scope
                AND s.filter_id = stats_model_breakdown_checkpoints.filter_id
                AND s.model_kind = stats_model_breakdown_checkpoints.model_kind
                AND s.bucket_start = stats_model_breakdown_checkpoints.bucket_start
                AND s.provider_id = stats_model_breakdown_checkpoints.provider_id
                AND s.model_key = stats_model_breakdown_checkpoints.model_key
          );
    END IF;
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = EXCLUDED.request_count
    WHERE (stats_model_breakdown_checkpoints.label, stats_model_breakdown_checkpoints.request_count)
          IS DISTINCT FROM (EXCLUDED.label, EXCLUDED.request_count);
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_attempt_refresh() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        DELETE FROM stats_model_breakdown_checkpoints
        WHERE source_kind = 'attempt' AND source_id = OLD.id
          AND NOT EXISTS (
              SELECT 1 FROM stats_model_breakdown_attempt_source AS s
              WHERE s.source_id = NEW.id
                AND s.filter_scope = stats_model_breakdown_checkpoints.filter_scope
                AND s.filter_id = stats_model_breakdown_checkpoints.filter_id
                AND s.model_kind = stats_model_breakdown_checkpoints.model_kind
                AND s.bucket_start = stats_model_breakdown_checkpoints.bucket_start
                AND s.provider_id = stats_model_breakdown_checkpoints.provider_id
                AND s.model_key = stats_model_breakdown_checkpoints.model_key
          );
    END IF;
    INSERT INTO stats_model_breakdown_checkpoints (
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT
        source_kind, source_id, filter_scope, filter_id, model_kind,
        bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source
    WHERE source_id = NEW.id
    ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = EXCLUDED.label,
        request_count = EXCLUDED.request_count,
        input_tokens_sum = EXCLUDED.input_tokens_sum,
        input_tokens_known = EXCLUDED.input_tokens_known,
        output_tokens_sum = EXCLUDED.output_tokens_sum,
        output_tokens_known = EXCLUDED.output_tokens_known,
        cache_read_tokens_sum = EXCLUDED.cache_read_tokens_sum,
        cache_read_tokens_known = EXCLUDED.cache_read_tokens_known,
        cache_write_tokens_sum = EXCLUDED.cache_write_tokens_sum,
        cache_write_tokens_known = EXCLUDED.cache_write_tokens_known
    WHERE (
        stats_model_breakdown_checkpoints.label,
        stats_model_breakdown_checkpoints.request_count,
        stats_model_breakdown_checkpoints.input_tokens_sum,
        stats_model_breakdown_checkpoints.input_tokens_known,
        stats_model_breakdown_checkpoints.output_tokens_sum,
        stats_model_breakdown_checkpoints.output_tokens_known,
        stats_model_breakdown_checkpoints.cache_read_tokens_sum,
        stats_model_breakdown_checkpoints.cache_read_tokens_known,
        stats_model_breakdown_checkpoints.cache_write_tokens_sum,
        stats_model_breakdown_checkpoints.cache_write_tokens_known
    ) IS DISTINCT FROM (
        EXCLUDED.label,
        EXCLUDED.request_count,
        EXCLUDED.input_tokens_sum,
        EXCLUDED.input_tokens_known,
        EXCLUDED.output_tokens_sum,
        EXCLUDED.output_tokens_known,
        EXCLUDED.cache_read_tokens_sum,
        EXCLUDED.cache_read_tokens_known,
        EXCLUDED.cache_write_tokens_sum,
        EXCLUDED.cache_write_tokens_known
    );
    RETURN NULL;
END;
$$;

DROP TRIGGER stats_model_breakdown_attempt_update ON target_attempt_observations;

CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, provider_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens ON target_attempt_observations
FOR EACH ROW
WHEN (OLD.id IS DISTINCT FROM NEW.id
   OR OLD.model_turn_id IS DISTINCT FROM NEW.model_turn_id
   OR OLD.provider_id IS DISTINCT FROM NEW.provider_id
   OR OLD.upstream_model IS DISTINCT FROM NEW.upstream_model
   OR OLD.status IS DISTINCT FROM NEW.status
   OR OLD.error_source IS DISTINCT FROM NEW.error_source
   OR OLD.input_tokens IS DISTINCT FROM NEW.input_tokens
   OR OLD.output_tokens IS DISTINCT FROM NEW.output_tokens
   OR OLD.cache_read_tokens IS DISTINCT FROM NEW.cache_read_tokens
   OR OLD.cache_write_tokens IS DISTINCT FROM NEW.cache_write_tokens)
EXECUTE FUNCTION stats_model_breakdown_attempt_refresh();

-- 4. 保留期内明细回填：既有 checkpoint 通过 delta 结转 Token 增量，新增的 api_key × route 支路通过 credit 补齐 Token 统计。
INSERT INTO stats_model_breakdown_checkpoints (
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count,
    input_tokens_sum, input_tokens_known,
    output_tokens_sum, output_tokens_known,
    cache_read_tokens_sum, cache_read_tokens_known,
    cache_write_tokens_sum, cache_write_tokens_known
)
SELECT
    source_kind, source_id, filter_scope, filter_id, model_kind,
    bucket_start, provider_id, model_key, label, request_count,
    input_tokens_sum, input_tokens_known,
    output_tokens_sum, output_tokens_known,
    cache_read_tokens_sum, cache_read_tokens_known,
    cache_write_tokens_sum, cache_write_tokens_known
FROM stats_model_breakdown_attempt_source
ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
    label = EXCLUDED.label,
    request_count = EXCLUDED.request_count,
    input_tokens_sum = EXCLUDED.input_tokens_sum,
    input_tokens_known = EXCLUDED.input_tokens_known,
    output_tokens_sum = EXCLUDED.output_tokens_sum,
    output_tokens_known = EXCLUDED.output_tokens_known,
    cache_read_tokens_sum = EXCLUDED.cache_read_tokens_sum,
    cache_read_tokens_known = EXCLUDED.cache_read_tokens_known,
    cache_write_tokens_sum = EXCLUDED.cache_write_tokens_sum,
    cache_write_tokens_known = EXCLUDED.cache_write_tokens_known
WHERE (
    stats_model_breakdown_checkpoints.label,
    stats_model_breakdown_checkpoints.request_count,
    stats_model_breakdown_checkpoints.input_tokens_sum,
    stats_model_breakdown_checkpoints.input_tokens_known,
    stats_model_breakdown_checkpoints.output_tokens_sum,
    stats_model_breakdown_checkpoints.output_tokens_known,
    stats_model_breakdown_checkpoints.cache_read_tokens_sum,
    stats_model_breakdown_checkpoints.cache_read_tokens_known,
    stats_model_breakdown_checkpoints.cache_write_tokens_sum,
    stats_model_breakdown_checkpoints.cache_write_tokens_known
) IS DISTINCT FROM (
    EXCLUDED.label,
    EXCLUDED.request_count,
    EXCLUDED.input_tokens_sum,
    EXCLUDED.input_tokens_known,
    EXCLUDED.output_tokens_sum,
    EXCLUDED.output_tokens_known,
    EXCLUDED.cache_read_tokens_sum,
    EXCLUDED.cache_read_tokens_known,
    EXCLUDED.cache_write_tokens_sum,
    EXCLUDED.cache_write_tokens_known
);
