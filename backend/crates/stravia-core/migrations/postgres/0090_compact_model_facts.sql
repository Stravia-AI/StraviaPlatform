-- 模型分解不参与准入。已保留来源只写一次数值事实，读取时展开筛选维度；
-- 后台按原有粒度合并，回收前补齐。用量、价格快照和已消费仍走原事务。
CREATE TABLE stats_model_facts (
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    model_kind TEXT NOT NULL,
    bucket_start BIGINT NOT NULL,
    provider_id TEXT NOT NULL,
    model_key TEXT NOT NULL,
    label TEXT NOT NULL,
    backend_kind TEXT,
    backend_id TEXT,
    api_key_id TEXT,
    project_id TEXT,
    backend_requests BIGINT,
    subject_requests BIGINT,
    input_tokens_sum BIGINT NOT NULL, input_tokens_known BIGINT NOT NULL,
    output_tokens_sum BIGINT NOT NULL, output_tokens_known BIGINT NOT NULL,
    cache_read_tokens_sum BIGINT NOT NULL, cache_read_tokens_known BIGINT NOT NULL,
    cache_write_tokens_sum BIGINT NOT NULL,
    cache_write_tokens_known BIGINT NOT NULL,
    folded BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (source_kind, source_id, model_kind),
    CHECK (backend_id IS NOT NULL OR api_key_id IS NOT NULL OR project_id IS NOT NULL)
);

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
    CAST(SUM(request_count) AS BIGINT) AS request_count,
    CAST(SUM(input_tokens_sum) AS BIGINT) AS input_tokens_sum,
    CAST(SUM(input_tokens_known) AS BIGINT) AS input_tokens_known,
    CAST(SUM(output_tokens_sum) AS BIGINT) AS output_tokens_sum,
    CAST(SUM(output_tokens_known) AS BIGINT) AS output_tokens_known,
    CAST(SUM(cache_read_tokens_sum) AS BIGINT) AS cache_read_tokens_sum,
    CAST(SUM(cache_read_tokens_known) AS BIGINT) AS cache_read_tokens_known,
    CAST(SUM(cache_write_tokens_sum) AS BIGINT) AS cache_write_tokens_sum,
    CAST(SUM(cache_write_tokens_known) AS BIGINT) AS cache_write_tokens_known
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

DROP TABLE stats_model_breakdown_checkpoints;
DROP FUNCTION stats_model_breakdown_credit(), stats_model_breakdown_delta(), stats_model_breakdown_debit();

-- 修订、清理可能已经持有其他来源的桶锁。读写事实前与后台批量合并互斥，
-- 防止前台持桶等事实、后台持事实等桶。新来源只插入，不需要参与此锁。
CREATE OR REPLACE FUNCTION stats_model_breakdown_turn_refresh() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
        PERFORM pg_advisory_xact_lock_shared(hashtext(current_schema()),hashtext('stats_model_facts'));
        UPDATE stats_model_breakdown_archive AS b SET
            request_count = b.request_count - r.request_count,
            input_tokens_sum = b.input_tokens_sum - r.input_tokens_sum,
            input_tokens_known = b.input_tokens_known - r.input_tokens_known,
            output_tokens_sum = b.output_tokens_sum - r.output_tokens_sum,
            output_tokens_known = b.output_tokens_known - r.output_tokens_known,
            cache_read_tokens_sum = b.cache_read_tokens_sum - r.cache_read_tokens_sum,
            cache_read_tokens_known = b.cache_read_tokens_known - r.cache_read_tokens_known,
            cache_write_tokens_sum = b.cache_write_tokens_sum - r.cache_write_tokens_sum,
            cache_write_tokens_known = b.cache_write_tokens_known - r.cache_write_tokens_known
        FROM stats_model_live AS r
        WHERE r.folded AND r.source_kind = 'turn' AND r.source_id = OLD.id
            AND (b.filter_scope, b.filter_id, b.model_kind, b.bucket_start, b.provider_id, b.model_key)
              = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
        DELETE FROM stats_model_breakdown_archive
        WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
          AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
          AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
              SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
              FROM stats_model_live WHERE folded AND source_kind = 'turn' AND source_id = OLD.id
          );
        DELETE FROM stats_model_facts WHERE source_kind = 'turn' AND source_id = OLD.id;
    END IF;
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
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_turn_reclaim() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock_shared(hashtext(current_schema()),hashtext('stats_model_facts'));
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
        label = GREATEST(stats_model_breakdown_archive.label, excluded.label),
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
    RETURN OLD;
END $$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_attempt_refresh() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND (OLD.status = 'completed' OR (OLD.status = 'failed' AND OLD.error_source = 'upstream')) THEN
        -- 修订只冲回已经合并的旧贡献；新事实由后台或回收路径合并。
        PERFORM pg_advisory_xact_lock_shared(hashtext(current_schema()),hashtext('stats_model_facts'));
        UPDATE stats_model_breakdown_archive AS b SET
            request_count = b.request_count - r.request_count,
            input_tokens_sum = b.input_tokens_sum - r.input_tokens_sum,
            input_tokens_known = b.input_tokens_known - r.input_tokens_known,
            output_tokens_sum = b.output_tokens_sum - r.output_tokens_sum,
            output_tokens_known = b.output_tokens_known - r.output_tokens_known,
            cache_read_tokens_sum = b.cache_read_tokens_sum - r.cache_read_tokens_sum,
            cache_read_tokens_known = b.cache_read_tokens_known - r.cache_read_tokens_known,
            cache_write_tokens_sum = b.cache_write_tokens_sum - r.cache_write_tokens_sum,
            cache_write_tokens_known = b.cache_write_tokens_known - r.cache_write_tokens_known
        FROM stats_model_live AS r
        WHERE r.folded AND r.source_kind = 'attempt' AND r.source_id = OLD.id
            AND (b.filter_scope, b.filter_id, b.model_kind, b.bucket_start, b.provider_id, b.model_key)
              = (r.filter_scope, r.filter_id, r.model_kind, r.bucket_start, r.provider_id, r.model_key);
        DELETE FROM stats_model_breakdown_archive
        WHERE request_count = 0 AND input_tokens_known = 0 AND output_tokens_known = 0
          AND cache_read_tokens_known = 0 AND cache_write_tokens_known = 0
          AND (filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key) IN (
              SELECT filter_scope, filter_id, model_kind, bucket_start, provider_id, model_key
              FROM stats_model_live WHERE folded AND source_kind = 'attempt' AND source_id = OLD.id
          );
        DELETE FROM stats_model_facts WHERE source_kind = 'attempt' AND source_id = OLD.id;
    END IF;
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
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION stats_model_breakdown_attempt_reclaim() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock_shared(hashtext(current_schema()),hashtext('stats_model_facts'));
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
        label = GREATEST(stats_model_breakdown_archive.label, excluded.label),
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
    RETURN OLD;
END $$;
