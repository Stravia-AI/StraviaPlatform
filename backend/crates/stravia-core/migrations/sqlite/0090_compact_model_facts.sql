-- 模型分解不参与准入。已保留来源只写一次数值事实，读取时展开筛选维度；
-- 后台按原有粒度合并，回收前补齐。用量、价格快照和已消费仍走原事务。
CREATE TABLE stats_model_facts (
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    model_kind TEXT NOT NULL,
    bucket_start INTEGER NOT NULL,
    provider_id TEXT NOT NULL,
    model_key TEXT NOT NULL,
    label TEXT NOT NULL,
    backend_kind TEXT,
    backend_id TEXT,
    api_key_id TEXT,
    project_id TEXT,
    backend_requests INTEGER,
    subject_requests INTEGER,
    input_tokens_sum INTEGER NOT NULL, input_tokens_known INTEGER NOT NULL,
    output_tokens_sum INTEGER NOT NULL, output_tokens_known INTEGER NOT NULL,
    cache_read_tokens_sum INTEGER NOT NULL,
    cache_read_tokens_known INTEGER NOT NULL,
    cache_write_tokens_sum INTEGER NOT NULL,
    cache_write_tokens_known INTEGER NOT NULL,
    folded BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (source_kind, source_id, model_kind),
    CHECK (backend_id IS NOT NULL OR api_key_id IS NOT NULL OR project_id IS NOT NULL)
) WITHOUT ROWID;

-- 从最后已入账的投影转换，不按当前配置猜测历史归属。路由上的请求数不能
-- 跨作用域共用：Key/项目按轮次计，Provider/Worker 按实际尝试计。
INSERT INTO stats_model_facts (
    folded, source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
    backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
)
SELECT TRUE, source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
    MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
    MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
    MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
    MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
    MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
    MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
FROM stats_model_breakdown_checkpoints
GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;

-- 旧桶已经包含旧事实。升级不拆桶，不重算已清理历史；只索引仍需合并的增量。
CREATE INDEX stats_model_pending_idx ON stats_model_facts (source_kind, source_id, model_kind)
    WHERE NOT folded;
ALTER TABLE stats_model_breakdown_buckets RENAME TO stats_model_breakdown_archive;

CREATE VIEW stats_model_live AS
SELECT folded, source_kind, source_id, backend_kind AS filter_scope, backend_id AS filter_id,
    model_kind, bucket_start, provider_id, model_key, label, backend_requests AS request_count,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
FROM stats_model_facts WHERE backend_id IS NOT NULL
UNION ALL
SELECT folded, source_kind, source_id, 'api_key' AS filter_scope, api_key_id AS filter_id,
    model_kind, bucket_start, provider_id, model_key, label, subject_requests AS request_count,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
FROM stats_model_facts WHERE api_key_id IS NOT NULL
UNION ALL
SELECT folded, source_kind, source_id, 'project' AS filter_scope, project_id AS filter_id,
    model_kind, bucket_start, provider_id, model_key, label, subject_requests AS request_count,
    input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
    cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
FROM stats_model_facts WHERE project_id IS NOT NULL;

-- 合并事务原子推进 folded 与长期桶。积压或进程重启时，查询仍直接包含尚未合并的贡献。
CREATE VIEW stats_model_breakdown_buckets AS
SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, MAX(label) AS label,
    SUM(request_count) AS request_count, SUM(input_tokens_sum) AS input_tokens_sum,
    SUM(input_tokens_known) AS input_tokens_known,
    SUM(output_tokens_sum) AS output_tokens_sum,
    SUM(output_tokens_known) AS output_tokens_known,
    SUM(cache_read_tokens_sum) AS cache_read_tokens_sum,
    SUM(cache_read_tokens_known) AS cache_read_tokens_known,
    SUM(cache_write_tokens_sum) AS cache_write_tokens_sum,
    SUM(cache_write_tokens_known) AS cache_write_tokens_known
FROM (
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_archive
    UNION ALL
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known,
        cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_live WHERE NOT folded
) AS facts
GROUP BY filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
HAVING SUM(request_count) > 0 OR SUM(input_tokens_known) > 0 OR SUM(output_tokens_known) > 0
    OR SUM(cache_read_tokens_known) > 0 OR SUM(cache_write_tokens_known) > 0;

DROP TRIGGER stats_model_breakdown_turn_insert;
DROP TRIGGER stats_model_breakdown_turn_update;
DROP TRIGGER stats_model_breakdown_turn_reclaim;
DROP TRIGGER stats_model_breakdown_attempt_insert;
DROP TRIGGER stats_model_breakdown_attempt_update;
DROP TRIGGER stats_model_breakdown_attempt_reclaim;
DROP TABLE stats_model_breakdown_checkpoints;

CREATE TRIGGER stats_model_breakdown_turn_insert
AFTER INSERT ON model_turn_observations
WHEN ((NEW.api_key_id IS NOT NULL AND NEW.api_key_id <> '') OR (NEW.project_id IS NOT NULL AND NEW.project_id <> '')) AND NEW.route_id <> ''
BEGIN
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_turn_update
AFTER UPDATE OF id, route_id, model_display_name, api_key_id, project_id, started_at ON model_turn_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.route_id IS NOT NEW.route_id
  OR OLD.model_display_name IS NOT NEW.model_display_name
  OR OLD.api_key_id IS NOT NEW.api_key_id
  OR OLD.project_id IS NOT NEW.project_id
  OR OLD.started_at IS NOT NEW.started_at
BEGIN
    -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
    UPDATE stats_model_breakdown_archive SET
        request_count = stats_model_breakdown_archive.request_count - r.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum - r.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known - r.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum - r.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known - r.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum - r.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known - r.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum - r.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known - r.cache_write_tokens_known
    FROM stats_model_live AS r
    WHERE r.folded AND r.source_kind = 'turn' AND r.source_id = OLD.id
        AND (stats_model_breakdown_archive.filter_scope, stats_model_breakdown_archive.filter_id, stats_model_breakdown_archive.model_kind, stats_model_breakdown_archive.bucket_start, stats_model_breakdown_archive.provider_id, stats_model_breakdown_archive.model_key)
          = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
    DELETE FROM stats_model_breakdown_archive
    WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
      AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
      AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
          SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
          FROM stats_model_live WHERE folded AND source_kind = 'turn' AND source_id = OLD.id
      );
    DELETE FROM stats_model_facts WHERE source_kind = 'turn' AND source_id = OLD.id;
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_turn_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_turn_reclaim
AFTER DELETE ON model_turn_observations
BEGIN
    INSERT INTO stats_model_breakdown_archive (
        filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_live WHERE NOT folded AND source_kind = 'turn' AND source_id = OLD.id
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = MAX(stats_model_breakdown_archive.label, excluded.label),
        request_count = stats_model_breakdown_archive.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known + excluded.cache_write_tokens_known;
    DELETE FROM stats_model_facts WHERE source_kind = 'turn' AND source_id = OLD.id;
END;

CREATE TRIGGER stats_model_breakdown_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NEW.status = 'completed' OR (NEW.status = 'failed' AND NEW.error_source = 'upstream')
BEGIN
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_attempt_update
AFTER UPDATE OF id, model_turn_id, project_id, backend_kind, provider_id, worker_id, upstream_model, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens ON target_attempt_observations
WHEN OLD.id IS NOT NEW.id
  OR OLD.model_turn_id IS NOT NEW.model_turn_id
  OR OLD.project_id IS NOT NEW.project_id
  OR OLD.backend_kind IS NOT NEW.backend_kind
  OR OLD.provider_id IS NOT NEW.provider_id
  OR OLD.worker_id IS NOT NEW.worker_id
  OR OLD.upstream_model IS NOT NEW.upstream_model
  OR OLD.status IS NOT NEW.status
  OR OLD.error_source IS NOT NEW.error_source
  OR OLD.input_tokens IS NOT NEW.input_tokens
  OR OLD.output_tokens IS NOT NEW.output_tokens
  OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
  OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
BEGIN
    -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
    UPDATE stats_model_breakdown_archive SET
        request_count = stats_model_breakdown_archive.request_count - r.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum - r.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known - r.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum - r.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known - r.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum - r.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known - r.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum - r.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known - r.cache_write_tokens_known
    FROM stats_model_live AS r
    WHERE r.folded AND r.source_kind = 'attempt' AND r.source_id = OLD.id
        AND (stats_model_breakdown_archive.filter_scope, stats_model_breakdown_archive.filter_id, stats_model_breakdown_archive.model_kind, stats_model_breakdown_archive.bucket_start, stats_model_breakdown_archive.provider_id, stats_model_breakdown_archive.model_key)
          = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
    DELETE FROM stats_model_breakdown_archive
    WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
      AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
      AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
          SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
          FROM stats_model_live WHERE folded AND source_kind = 'attempt' AND source_id = OLD.id
      );
    DELETE FROM stats_model_facts WHERE source_kind = 'attempt' AND source_id = OLD.id;
    INSERT INTO stats_model_facts (
        source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        backend_kind, backend_id, api_key_id, project_id, backend_requests, subject_requests,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_scope END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'api_key' THEN filter_id END),
        MAX(CASE WHEN filter_scope = 'project' THEN filter_id END),
        MAX(CASE WHEN filter_scope IN ('provider','worker') THEN request_count END),
        MAX(CASE WHEN filter_scope IN ('api_key','project') THEN request_count END),
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_breakdown_attempt_source WHERE source_id = NEW.id
    GROUP BY source_kind, source_id, model_kind, bucket_start, provider_id, model_key, label,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known;
END;

CREATE TRIGGER stats_model_breakdown_attempt_reclaim
AFTER DELETE ON target_attempt_observations
BEGIN
    INSERT INTO stats_model_breakdown_archive (
        filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    )
    SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key, label, request_count,
        input_tokens_sum, input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
        cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known
    FROM stats_model_live WHERE NOT folded AND source_kind = 'attempt' AND source_id = OLD.id
    ON CONFLICT (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) DO UPDATE SET
        label = MAX(stats_model_breakdown_archive.label, excluded.label),
        request_count = stats_model_breakdown_archive.request_count + excluded.request_count,
        input_tokens_sum = stats_model_breakdown_archive.input_tokens_sum + excluded.input_tokens_sum,
        input_tokens_known = stats_model_breakdown_archive.input_tokens_known + excluded.input_tokens_known,
        output_tokens_sum = stats_model_breakdown_archive.output_tokens_sum + excluded.output_tokens_sum,
        output_tokens_known = stats_model_breakdown_archive.output_tokens_known + excluded.output_tokens_known,
        cache_read_tokens_sum = stats_model_breakdown_archive.cache_read_tokens_sum + excluded.cache_read_tokens_sum,
        cache_read_tokens_known = stats_model_breakdown_archive.cache_read_tokens_known + excluded.cache_read_tokens_known,
        cache_write_tokens_sum = stats_model_breakdown_archive.cache_write_tokens_sum + excluded.cache_write_tokens_sum,
        cache_write_tokens_known = stats_model_breakdown_archive.cache_write_tokens_known + excluded.cache_write_tokens_known;
    DELETE FROM stats_model_facts WHERE source_kind = 'attempt' AND source_id = OLD.id;
END;
