-- 为模型分布窄桶补齐输入、输出、缓存读取与缓存写入 Token 聚合列，
-- 支撑悬停或选中路由模型 / 底层调用模型时同步展示其 Token 构成占比。

-- 1. 窄桶表与检查点表新增 Token 汇总及已知计数列。
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN input_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN input_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN output_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN output_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN cache_read_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN cache_read_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN cache_write_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_buckets ADD COLUMN cache_write_tokens_known INTEGER NOT NULL DEFAULT 0;

ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN input_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN input_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN output_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN output_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN cache_read_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN cache_read_tokens_known INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN cache_write_tokens_sum INTEGER NOT NULL DEFAULT 0;
ALTER TABLE stats_model_breakdown_checkpoints ADD COLUMN cache_write_tokens_known INTEGER NOT NULL DEFAULT 0;

-- 2. 重建源视图：保留既有请求计数口径，同时与 stats_usage_attempt_source 对齐 Token 统计口径，
-- 并新增 api_key × route 的 attempt Token 支路（request_count=0，由 turn_source 维护请求数）。
DROP VIEW stats_model_breakdown_turn_source;
DROP VIEW stats_model_breakdown_attempt_source;

CREATE VIEW stats_model_breakdown_turn_source AS
SELECT
    'turn' AS source_kind,
    t.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    0 AS input_tokens_sum,
    0 AS input_tokens_known,
    0 AS output_tokens_sum,
    0 AS output_tokens_known,
    0 AS cache_read_tokens_sum,
    0 AS cache_read_tokens_known,
    0 AS cache_write_tokens_sum,
    0 AS cache_write_tokens_known
FROM model_turn_observations t
WHERE t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> '';

CREATE VIEW stats_model_breakdown_attempt_source AS
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS filter_scope,
    a.provider_id AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'provider' AS filter_scope,
    a.provider_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND t.route_id <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'upstream' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    a.provider_id AS provider_id,
    a.upstream_model AS model_key,
    a.upstream_model AS label,
    1 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE (a.status = 'completed' OR (a.status = 'failed' AND a.error_source = 'upstream'))
  AND a.provider_id <> '' AND a.upstream_model <> ''
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
UNION ALL
SELECT
    'attempt' AS source_kind,
    a.id AS source_id,
    'api_key' AS filter_scope,
    t.api_key_id AS filter_id,
    'route' AS model_kind,
    (t.started_at / 900000) * 900000 AS bucket_start,
    '' AS provider_id,
    t.route_id AS model_key,
    COALESCE(NULLIF(t.model_display_name, ''), t.route_id) AS label,
    0 AS request_count,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN CASE WHEN a.input_tokens>a.cache_read_tokens THEN a.input_tokens-a.cache_read_tokens ELSE 0 END ELSE 0 END AS input_tokens_sum,
    CASE WHEN a.status='completed' AND a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS input_tokens_known,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN a.output_tokens ELSE 0 END AS output_tokens_sum,
    CASE WHEN a.status='completed' AND a.output_tokens IS NOT NULL THEN 1 ELSE 0 END AS output_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens ELSE 0 END AS cache_read_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_read_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_read_tokens_known,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN a.cache_write_tokens ELSE 0 END AS cache_write_tokens_sum,
    CASE WHEN a.status='completed' AND a.cache_write_tokens IS NOT NULL THEN 1 ELSE 0 END AS cache_write_tokens_known
FROM target_attempt_observations a
JOIN model_turn_observations t ON t.id = a.model_turn_id
WHERE a.status = 'completed'
  AND t.api_key_id IS NOT NULL AND t.api_key_id <> ''
  AND t.route_id <> '';

-- 3. 重建触发器，增量结转全部 Token 列并监听 attempt Token 字段变更。
DROP TRIGGER stats_model_breakdown_credit;
DROP TRIGGER stats_model_breakdown_delta;
DROP TRIGGER stats_model_breakdown_debit;
DROP TRIGGER stats_model_breakdown_turn_insert;
DROP TRIGGER stats_model_breakdown_turn_update;
DROP TRIGGER stats_model_breakdown_attempt_insert;
DROP TRIGGER stats_model_breakdown_attempt_update;

CREATE TRIGGER stats_model_breakdown_credit
AFTER INSERT ON stats_model_breakdown_checkpoints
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
        label = excluded.label,
        request_count = stats_model_breakdown_buckets.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_buckets.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_buckets.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_buckets.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_buckets.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_buckets.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_buckets.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_buckets.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_buckets.cache_write_tokens_known + excluded.cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_delta
AFTER UPDATE ON stats_model_breakdown_checkpoints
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
        label = excluded.label,
        request_count = stats_model_breakdown_buckets.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_buckets.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_buckets.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_buckets.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_buckets.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_buckets.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_buckets.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_buckets.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_buckets.cache_write_tokens_known + excluded.cache_write_tokens_known;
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
END;

CREATE TRIGGER stats_model_breakdown_debit
AFTER DELETE ON stats_model_breakdown_checkpoints
WHEN CASE OLD.source_kind
    WHEN 'attempt' THEN EXISTS (SELECT 1 FROM target_attempt_observations WHERE id = OLD.source_id)
    ELSE EXISTS (SELECT 1 FROM model_turn_observations WHERE id = OLD.source_id)
END
BEGIN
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
END;

CREATE TRIGGER stats_model_breakdown_turn_insert
AFTER INSERT ON model_turn_observations
WHEN NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '' AND NEW.route_id <> ''
BEGIN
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
        label = excluded.label,
        request_count = excluded.request_count
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count;
END;

CREATE TRIGGER stats_model_breakdown_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, started_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.route_id IS NOT NEW.route_id
  OR OLD.model_display_name IS NOT NEW.model_display_name
  OR OLD.api_key_id IS NOT NEW.api_key_id
  OR OLD.started_at IS NOT NEW.started_at
BEGIN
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
        label = excluded.label,
        request_count = excluded.request_count
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count;
END;

CREATE TRIGGER stats_model_breakdown_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NEW.status = 'completed' OR (NEW.status = 'failed' AND NEW.error_source = 'upstream')
BEGIN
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
        label = excluded.label,
        request_count = excluded.request_count,
        input_tokens_sum = excluded.input_tokens_sum,
        input_tokens_known = excluded.input_tokens_known,
        output_tokens_sum = excluded.output_tokens_sum,
        output_tokens_known = excluded.output_tokens_known,
        cache_read_tokens_sum = excluded.cache_read_tokens_sum,
        cache_read_tokens_known = excluded.cache_read_tokens_known,
        cache_write_tokens_sum = excluded.cache_write_tokens_sum,
        cache_write_tokens_known = excluded.cache_write_tokens_known
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count
       OR stats_model_breakdown_checkpoints.input_tokens_sum IS NOT excluded.input_tokens_sum
       OR stats_model_breakdown_checkpoints.input_tokens_known IS NOT excluded.input_tokens_known
       OR stats_model_breakdown_checkpoints.output_tokens_sum IS NOT excluded.output_tokens_sum
       OR stats_model_breakdown_checkpoints.output_tokens_known IS NOT excluded.output_tokens_known
       OR stats_model_breakdown_checkpoints.cache_read_tokens_sum IS NOT excluded.cache_read_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_read_tokens_known IS NOT excluded.cache_read_tokens_known
       OR stats_model_breakdown_checkpoints.cache_write_tokens_sum IS NOT excluded.cache_write_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_write_tokens_known IS NOT excluded.cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, provider_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.model_turn_id IS NOT NEW.model_turn_id
  OR OLD.provider_id IS NOT NEW.provider_id
  OR OLD.upstream_model IS NOT NEW.upstream_model
  OR OLD.status IS NOT NEW.status
  OR OLD.error_source IS NOT NEW.error_source
  OR OLD.input_tokens IS NOT NEW.input_tokens
  OR OLD.output_tokens IS NOT NEW.output_tokens
  OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
  OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
BEGIN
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
        label = excluded.label,
        request_count = excluded.request_count,
        input_tokens_sum = excluded.input_tokens_sum,
        input_tokens_known = excluded.input_tokens_known,
        output_tokens_sum = excluded.output_tokens_sum,
        output_tokens_known = excluded.output_tokens_known,
        cache_read_tokens_sum = excluded.cache_read_tokens_sum,
        cache_read_tokens_known = excluded.cache_read_tokens_known,
        cache_write_tokens_sum = excluded.cache_write_tokens_sum,
        cache_write_tokens_known = excluded.cache_write_tokens_known
    WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
       OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count
       OR stats_model_breakdown_checkpoints.input_tokens_sum IS NOT excluded.input_tokens_sum
       OR stats_model_breakdown_checkpoints.input_tokens_known IS NOT excluded.input_tokens_known
       OR stats_model_breakdown_checkpoints.output_tokens_sum IS NOT excluded.output_tokens_sum
       OR stats_model_breakdown_checkpoints.output_tokens_known IS NOT excluded.output_tokens_known
       OR stats_model_breakdown_checkpoints.cache_read_tokens_sum IS NOT excluded.cache_read_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_read_tokens_known IS NOT excluded.cache_read_tokens_known
       OR stats_model_breakdown_checkpoints.cache_write_tokens_sum IS NOT excluded.cache_write_tokens_sum
       OR stats_model_breakdown_checkpoints.cache_write_tokens_known IS NOT excluded.cache_write_tokens_known;
END;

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
WHERE 1
ON CONFLICT (source_kind, source_id, filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
    label = excluded.label,
    request_count = excluded.request_count,
    input_tokens_sum = excluded.input_tokens_sum,
    input_tokens_known = excluded.input_tokens_known,
    output_tokens_sum = excluded.output_tokens_sum,
    output_tokens_known = excluded.output_tokens_known,
    cache_read_tokens_sum = excluded.cache_read_tokens_sum,
    cache_read_tokens_known = excluded.cache_read_tokens_known,
    cache_write_tokens_sum = excluded.cache_write_tokens_sum,
    cache_write_tokens_known = excluded.cache_write_tokens_known
WHERE stats_model_breakdown_checkpoints.label IS NOT excluded.label
   OR stats_model_breakdown_checkpoints.request_count IS NOT excluded.request_count
   OR stats_model_breakdown_checkpoints.input_tokens_sum IS NOT excluded.input_tokens_sum
   OR stats_model_breakdown_checkpoints.input_tokens_known IS NOT excluded.input_tokens_known
   OR stats_model_breakdown_checkpoints.output_tokens_sum IS NOT excluded.output_tokens_sum
   OR stats_model_breakdown_checkpoints.output_tokens_known IS NOT excluded.output_tokens_known
   OR stats_model_breakdown_checkpoints.cache_read_tokens_sum IS NOT excluded.cache_read_tokens_sum
   OR stats_model_breakdown_checkpoints.cache_read_tokens_known IS NOT excluded.cache_read_tokens_known
   OR stats_model_breakdown_checkpoints.cache_write_tokens_sum IS NOT excluded.cache_write_tokens_sum
   OR stats_model_breakdown_checkpoints.cache_write_tokens_known IS NOT excluded.cache_write_tokens_known;
