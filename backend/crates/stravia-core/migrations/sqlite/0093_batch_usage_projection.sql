-- 只有持写锁的观测事务才插入哨兵。0 永远不是合法 id，延迟自引用要求
-- 提交前删除哨兵并结清队列；失败时与原始观测和消费一起回滚。
CREATE TABLE stats_usage_batch (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    immediate INTEGER NOT NULL DEFAULT 0 CHECK (immediate IN (0, 1)),
    must_settle INTEGER NOT NULL DEFAULT 0 CHECK (must_settle = 0)
        REFERENCES stats_usage_batch(id) DEFERRABLE INITIALLY DEFERRED
);

-- 同一来源只保留最后一次有效修改的位置。桶标签由最后发生差额的来源决定，
-- 不能按来源类型分组回放，也不能按 started_at 或来源主键代替写入顺序。
CREATE TABLE stats_usage_batch_sources (
    seq INTEGER PRIMARY KEY,
    source_kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    must_settle INTEGER NOT NULL DEFAULT 0 CHECK (must_settle = 0)
        REFERENCES stats_usage_batch(id) DEFERRABLE INITIALLY DEFERRED,
    UNIQUE (source_kind, source_id)
);

-- SQLite 对带 GROUP BY 的 Run 视图不保证从联接下推来源键；逐键传入触发器，
-- 保留 source_id = 常量的点查计划。已有差额触发器仍是桶的唯一入账路径。
CREATE VIEW stats_usage_batch_apply AS
SELECT source_kind, source_id FROM stats_usage_batch_sources;

CREATE TRIGGER stats_usage_batch_settle AFTER DELETE ON stats_usage_batch
WHEN OLD.immediate = 0
BEGIN
    -- 新建但未结束的 Run 只有全局请求数，后端按首次尝试的位置单独入账。
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, label, request_count, last_used_at
    )
    SELECT 'run', r.id, 'global', '', (r.started_at / 900000) * 900000, '', 1, r.started_at
    FROM stats_usage_batch_sources q
    CROSS JOIN inference_run_observations r
    WHERE q.source_kind = 'open_run' AND r.id = q.source_id;

    INSERT INTO stats_usage_batch_apply (source_kind, source_id)
    SELECT source_kind, source_id FROM stats_usage_batch_sources
    WHERE source_kind <> 'open_run' ORDER BY seq;
    DELETE FROM stats_usage_batch_sources;
END;

-- 新 Run 的第一次尝试没有待去重的兄弟。即使尝试尚未产生用量，也要在此
-- 位置记录后端请求；Run 收尾再核对时相同检查点不会触发桶更新。
CREATE TRIGGER stats_usage_batch_apply_backend
INSTEAD OF INSERT ON stats_usage_batch_apply
WHEN NEW.source_kind = 'backend'
BEGIN
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count, last_used_at
    )
    SELECT 'run', r.id, a.backend_kind, COALESCE(a.provider_id, a.worker_id),
        (r.started_at / 900000) * 900000, NULLIF(COALESCE(a.provider_id, a.worker_id), ''),
        COALESCE(NULLIF(COALESCE(a.provider_name, a.worker_name), ''), a.provider_id, a.worker_id),
        1, r.started_at
    FROM target_attempt_observations a
    JOIN inference_run_observations r ON r.id = a.run_id
    WHERE a.id = NEW.source_id;
END;

CREATE TRIGGER stats_usage_batch_apply_run
INSTEAD OF INSERT ON stats_usage_batch_apply
WHEN NEW.source_kind = 'run'
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'run' AND source_id = NEW.source_id
      -- 全局和后端键只取决于时间桶和尝试归属。常规收尾不必为删除再算一次恢复证据。
      AND CASE
          WHEN bucket_start <> ((SELECT started_at FROM inference_run_observations WHERE id = NEW.source_id) / 900000) * 900000 THEN 1
          WHEN scope = 'global' THEN identity <> ''
          WHEN scope IN ('provider', 'worker') THEN (scope, identity) NOT IN (
              SELECT backend_kind, COALESCE(provider_id, worker_id)
              FROM target_attempt_observations WHERE run_id = NEW.source_id
          )
          ELSE (scope, identity, bucket_start) NOT IN (
              SELECT scope, identity, bucket_start FROM stats_usage_run_source WHERE source_id = NEW.source_id
          )
      END;
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count,
        recovery_known_request_count, last_used_at
    FROM stats_usage_run_source
    WHERE source_id = NEW.source_id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
            excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
        stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
        stats_usage_checkpoints.recovery_known_request_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.terminal_request_count,
        excluded.failed_request_count, excluded.recovered_request_count,
        excluded.recovery_known_request_count, excluded.last_used_at
    );
END;

CREATE TRIGGER stats_usage_batch_apply_turn
INSTEAD OF INSERT ON stats_usage_batch_apply
WHEN NEW.source_kind = 'turn'
BEGIN
    INSERT INTO stats_usage_checkpoints (
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    )
    SELECT
        source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
        duration_ms_sum, duration_ms_count, last_used_at
    FROM stats_usage_turn_source
    WHERE source_id = NEW.source_id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (
            entity_id, label, request_count, duration_ms_sum, duration_ms_count, last_used_at
        ) = (
            excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
            excluded.duration_ms_count, excluded.last_used_at
        )
    WHERE (
        stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
        stats_usage_checkpoints.request_count, stats_usage_checkpoints.duration_ms_sum,
        stats_usage_checkpoints.duration_ms_count, stats_usage_checkpoints.last_used_at
    ) IS NOT (
        excluded.entity_id, excluded.label, excluded.request_count, excluded.duration_ms_sum,
        excluded.duration_ms_count, excluded.last_used_at
    );
END;

CREATE TRIGGER stats_usage_batch_apply_attempt
INSTEAD OF INSERT ON stats_usage_batch_apply
WHEN NEW.source_kind = 'attempt'
BEGIN
    INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, identity, bucket_start, entity_id,
            label, request_count, terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
            input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
            cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at,
            cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
            payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count,
            payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
            billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
    SELECT source_kind, source_id, scope, identity, bucket_start, entity_id, label, request_count,
            terminal_request_count, failed_request_count, recovered_request_count,
            recovery_known_request_count, upstream_request_count, upstream_error_count, input_tokens_sum,
            input_tokens_known, output_tokens_sum, output_tokens_known, cache_read_tokens_sum,
            cache_read_tokens_known, cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum,
            reasoning_tokens_known, duration_ms_sum, duration_ms_count, first_token_ms_sum,
            first_token_ms_count, successful_attempt_count, successful_output_known_count,
            successful_duration_known_count, successful_output_sum, successful_duration_sum, last_used_at,
            cost_custom_nanos, cost_usd_unconverted_nanos, cost_known_count, cost_unknown_count,
            payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos, payg_cost_known_count,
            payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
            billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
            audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count
    FROM stats_usage_attempt_source
    WHERE source_id = NEW.source_id
    ON CONFLICT (source_kind, source_id, scope, identity, bucket_start) DO UPDATE SET
        (entity_id, label, request_count, terminal_request_count, failed_request_count,
            recovered_request_count, recovery_known_request_count, upstream_request_count,
            upstream_error_count, input_tokens_sum, input_tokens_known, output_tokens_sum,
            output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known, cache_write_tokens_sum,
            cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known, duration_ms_sum,
            duration_ms_count, first_token_ms_sum, first_token_ms_count, successful_attempt_count,
            successful_output_known_count, successful_duration_known_count, successful_output_sum,
            successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
            cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
            payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos,
            billing_usd_unconverted_nanos, billing_charged_count, billing_unknown_count, image_count_sum,
            input_characters_sum, audio_duration_ms_sum, audio_duration_known_count,
            tps_excluded_attempt_count) = (excluded.entity_id, excluded.label, excluded.request_count,
            excluded.terminal_request_count, excluded.failed_request_count, excluded.recovered_request_count,
            excluded.recovery_known_request_count, excluded.upstream_request_count,
            excluded.upstream_error_count, excluded.input_tokens_sum, excluded.input_tokens_known,
            excluded.output_tokens_sum, excluded.output_tokens_known, excluded.cache_read_tokens_sum,
            excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count)
    WHERE (stats_usage_checkpoints.entity_id, stats_usage_checkpoints.label,
            stats_usage_checkpoints.request_count, stats_usage_checkpoints.terminal_request_count,
            stats_usage_checkpoints.failed_request_count, stats_usage_checkpoints.recovered_request_count,
            stats_usage_checkpoints.recovery_known_request_count,
            stats_usage_checkpoints.upstream_request_count, stats_usage_checkpoints.upstream_error_count,
            stats_usage_checkpoints.input_tokens_sum, stats_usage_checkpoints.input_tokens_known,
            stats_usage_checkpoints.output_tokens_sum, stats_usage_checkpoints.output_tokens_known,
            stats_usage_checkpoints.cache_read_tokens_sum, stats_usage_checkpoints.cache_read_tokens_known,
            stats_usage_checkpoints.cache_write_tokens_sum, stats_usage_checkpoints.cache_write_tokens_known,
            stats_usage_checkpoints.reasoning_tokens_sum, stats_usage_checkpoints.reasoning_tokens_known,
            stats_usage_checkpoints.duration_ms_sum, stats_usage_checkpoints.duration_ms_count,
            stats_usage_checkpoints.first_token_ms_sum, stats_usage_checkpoints.first_token_ms_count,
            stats_usage_checkpoints.successful_attempt_count,
            stats_usage_checkpoints.successful_output_known_count,
            stats_usage_checkpoints.successful_duration_known_count,
            stats_usage_checkpoints.successful_output_sum, stats_usage_checkpoints.successful_duration_sum,
            stats_usage_checkpoints.last_used_at, stats_usage_checkpoints.cost_custom_nanos,
            stats_usage_checkpoints.cost_usd_unconverted_nanos, stats_usage_checkpoints.cost_known_count,
            stats_usage_checkpoints.cost_unknown_count, stats_usage_checkpoints.payg_cost_custom_nanos,
            stats_usage_checkpoints.payg_cost_usd_unconverted_nanos,
            stats_usage_checkpoints.payg_cost_known_count, stats_usage_checkpoints.payg_cost_unknown_count,
            stats_usage_checkpoints.billing_custom_nanos,
            stats_usage_checkpoints.billing_usd_unconverted_nanos,
            stats_usage_checkpoints.billing_charged_count, stats_usage_checkpoints.billing_unknown_count,
            stats_usage_checkpoints.image_count_sum, stats_usage_checkpoints.input_characters_sum,
            stats_usage_checkpoints.audio_duration_ms_sum, stats_usage_checkpoints.audio_duration_known_count,
            stats_usage_checkpoints.tps_excluded_attempt_count) IS NOT (excluded.entity_id, excluded.label,
            excluded.request_count, excluded.terminal_request_count, excluded.failed_request_count,
            excluded.recovered_request_count, excluded.recovery_known_request_count,
            excluded.upstream_request_count, excluded.upstream_error_count, excluded.input_tokens_sum,
            excluded.input_tokens_known, excluded.output_tokens_sum, excluded.output_tokens_known,
            excluded.cache_read_tokens_sum, excluded.cache_read_tokens_known, excluded.cache_write_tokens_sum,
            excluded.cache_write_tokens_known, excluded.reasoning_tokens_sum, excluded.reasoning_tokens_known,
            excluded.duration_ms_sum, excluded.duration_ms_count, excluded.first_token_ms_sum,
            excluded.first_token_ms_count, excluded.successful_attempt_count,
            excluded.successful_output_known_count, excluded.successful_duration_known_count,
            excluded.successful_output_sum, excluded.successful_duration_sum, excluded.last_used_at,
            excluded.cost_custom_nanos, excluded.cost_usd_unconverted_nanos, excluded.cost_known_count,
            excluded.cost_unknown_count, excluded.payg_cost_custom_nanos,
            excluded.payg_cost_usd_unconverted_nanos, excluded.payg_cost_known_count,
            excluded.payg_cost_unknown_count, excluded.billing_custom_nanos,
            excluded.billing_usd_unconverted_nanos, excluded.billing_charged_count,
            excluded.billing_unknown_count, excluded.image_count_sum, excluded.input_characters_sum,
            excluded.audio_duration_ms_sum, excluded.audio_duration_known_count,
            excluded.tps_excluded_attempt_count);
END;

-- 重试、多后端、已结束 Run 的迟到修订和归属变化会影响其他来源或撤销维度。
-- 在修改之前先结清队列，余下事务走原即时路径，避免用修改后的事实还原旧名称。
-- 缺口会改变 Run 的恢复证据。先投影已有终态，再由原缺口路径刷新覆盖率。
CREATE TRIGGER stats_usage_batch_gap
BEFORE UPDATE OF observation_gap ON interaction_observations
WHEN OLD.observation_gap IS NOT NEW.observation_gap
  AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_run_revision
BEFORE UPDATE OF id, started_at, status, finished_at, failure_json, terminal_reason, rejected_before_target ON inference_run_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND (OLD.finished_at IS NOT NULL OR OLD.started_at IS NOT NEW.started_at OR OLD.id IS NOT NEW.id)
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_turn_revision
BEFORE UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND ((OLD.id, OLD.route_id, OLD.route_purpose, OLD.model_display_name, OLD.api_key_id,
        OLD.api_key_name, OLD.project_id, OLD.project_name, OLD.started_at)
      IS NOT (NEW.id, NEW.route_id, NEW.route_purpose, NEW.model_display_name, NEW.api_key_id,
        NEW.api_key_name, NEW.project_id, NEW.project_name, NEW.started_at)
      OR (OLD.finished_at IS NOT NULL AND NEW.finished_at IS NOT OLD.finished_at))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_retry
BEFORE INSERT ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND (EXISTS (SELECT 1 FROM target_attempt_observations WHERE run_id = NEW.run_id)
    -- 先中断再首试：待刷新的 Run 会从最终视图看到后端，不能同时登记首次后端贡献。
    OR EXISTS (SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'run' AND source_id = NEW.run_id)
    OR (NOT EXISTS (
          SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'open_run' AND source_id = NEW.run_id
        ) AND NOT EXISTS (
          -- 准入可在更早的写批提交。首个上游尝试仍只有全局请求数需要继承。
          SELECT 1 FROM stats_usage_checkpoints c JOIN inference_run_observations r ON r.id = c.source_id
          WHERE c.source_kind = 'run' AND c.source_id = NEW.run_id AND r.finished_at IS NULL
          GROUP BY c.source_id HAVING COUNT(*) = 1 AND SUM(c.scope = 'global') = 1
        )))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

CREATE TRIGGER stats_usage_batch_attempt_revision
BEFORE UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
  AND ((OLD.id, OLD.model_turn_id, OLD.run_id, OLD.project_id, OLD.backend_kind,
        OLD.provider_id, OLD.provider_name, OLD.worker_id, OLD.worker_name, OLD.route_purpose)
      IS NOT (NEW.id, NEW.model_turn_id, NEW.run_id, NEW.project_id, NEW.backend_kind,
        NEW.provider_id, NEW.provider_name, NEW.worker_id, NEW.worker_name, NEW.route_purpose)
      OR EXISTS (SELECT 1 FROM inference_run_observations WHERE id = NEW.run_id AND finished_at IS NOT NULL)
      OR (NOT EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'open_run' AND source_id = NEW.run_id
          ) AND NOT EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'backend' AND source_id = NEW.id
          ) AND NOT EXISTS (
            SELECT 1 FROM stats_usage_checkpoints
            WHERE source_kind = 'run' AND source_id = NEW.run_id
            GROUP BY source_id
            HAVING COUNT(*) = 2 AND SUM(scope = 'global') = 1
               AND SUM((scope, identity, label) IS (NEW.backend_kind, COALESCE(NEW.provider_id, NEW.worker_id),
                   COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), NEW.provider_id, NEW.worker_id))) = 1
          ))
      OR ((OLD.status <> 'running' OR OLD.duration_ms IS NOT NULL
        OR OLD.cost_usd_nanos IS NOT NULL OR OLD.cost_custom_nanos IS NOT NULL
        OR OLD.billing_state IN ('charged', 'unknown')) AND NEW.status = 'running')
      -- 重复修订可能改回已结算值。即使净差额为零，仍须保留中间的标签写入顺序。
      OR EXISTS (
            SELECT 1 FROM stats_usage_batch_sources WHERE source_kind = 'attempt' AND source_id = NEW.id
          ))
BEGIN
    DELETE FROM stats_usage_batch WHERE id = 1;
    INSERT INTO stats_usage_batch (id, immediate) VALUES (1, 1);
END;

DROP TRIGGER stats_usage_run_insert;
CREATE TRIGGER stats_usage_run_insert
AFTER INSERT ON inference_run_observations
WHEN NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('run', NEW.id);
END;

CREATE TRIGGER stats_usage_batch_run_insert
AFTER INSERT ON inference_run_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    VALUES (CASE WHEN NEW.finished_at IS NULL THEN 'open_run' ELSE 'run' END, NEW.id);
END;

DROP TRIGGER stats_usage_run_update;
CREATE TRIGGER stats_usage_run_update
AFTER UPDATE OF id, started_at, status, finished_at, failure_json, terminal_reason, rejected_before_target ON inference_run_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.status IS NOT NEW.status
    OR OLD.finished_at IS NOT NEW.finished_at
    OR OLD.failure_json IS NOT NEW.failure_json
    OR OLD.terminal_reason IS NOT NEW.terminal_reason
    OR OLD.rejected_before_target IS NOT NEW.rejected_before_target
) AND NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('run', NEW.id);
END;

CREATE TRIGGER stats_usage_batch_run_update
AFTER UPDATE OF id, started_at, status, finished_at, failure_json, terminal_reason, rejected_before_target ON inference_run_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.status IS NOT NEW.status
    OR OLD.finished_at IS NOT NEW.finished_at
    OR OLD.failure_json IS NOT NEW.failure_json
    OR OLD.terminal_reason IS NOT NEW.terminal_reason
    OR OLD.rejected_before_target IS NOT NEW.rejected_before_target
) AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch_sources
    WHERE source_kind IN ('open_run', 'run') AND source_id = NEW.id AND NEW.finished_at IS NOT NULL;
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    SELECT 'run', NEW.id WHERE NOT EXISTS (
        SELECT 1 FROM stats_usage_batch_sources
        WHERE source_kind IN ('open_run', 'run') AND source_id = NEW.id
    );
END;

DROP TRIGGER stats_usage_turn_insert;
CREATE TRIGGER stats_usage_turn_insert
AFTER INSERT ON model_turn_observations
WHEN NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('turn', NEW.id);
END;

CREATE TRIGGER stats_usage_batch_turn_insert
AFTER INSERT ON model_turn_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('turn', NEW.id);
END;

DROP TRIGGER stats_usage_turn_update;
CREATE TRIGGER stats_usage_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.project_name IS NOT NEW.project_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
) AND NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'turn' AND source_id = NEW.id
      AND (OLD.id, OLD.route_id, OLD.api_key_id, OLD.project_id, OLD.started_at)
          IS NOT (NEW.id, NEW.route_id, NEW.api_key_id, NEW.project_id, NEW.started_at)
      AND (scope, identity, bucket_start) NOT IN (
          SELECT scope, identity, bucket_start FROM stats_usage_turn_source WHERE source_id = NEW.id
      );
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('turn', NEW.id);
    INSERT INTO stats_usage_batch_apply (source_kind, source_id)
    SELECT 'attempt', id FROM target_attempt_observations
    WHERE model_turn_id = NEW.id AND (OLD.route_id IS NOT NEW.route_id OR OLD.route_purpose IS NOT NEW.route_purpose);
END;

CREATE TRIGGER stats_usage_batch_turn_update
AFTER UPDATE OF id, route_id, route_purpose, model_display_name, api_key_id, api_key_name, project_id, project_name, started_at, finished_at ON model_turn_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.route_id IS NOT NEW.route_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.model_display_name IS NOT NEW.model_display_name
    OR OLD.api_key_id IS NOT NEW.api_key_id
    OR OLD.api_key_name IS NOT NEW.api_key_name
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.project_name IS NOT NEW.project_name
    OR OLD.started_at IS NOT NEW.started_at
    OR OLD.finished_at IS NOT NEW.finished_at
) AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch_sources WHERE source_kind = 'turn' AND source_id = NEW.id;
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('turn', NEW.id);
END;

DROP TRIGGER stats_usage_attempt_insert;
CREATE TRIGGER stats_usage_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('attempt', NEW.id);
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('run', NEW.run_id);
END;

CREATE TRIGGER stats_usage_batch_attempt_insert
AFTER INSERT ON target_attempt_observations
WHEN EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    SELECT 'attempt', NEW.id WHERE (NEW.status <> 'running' OR NEW.duration_ms IS NOT NULL
        OR NEW.cost_usd_nanos IS NOT NULL OR NEW.cost_custom_nanos IS NOT NULL
        OR NEW.billing_state IN ('charged', 'unknown'));
    INSERT INTO stats_usage_batch_sources (source_kind, source_id) VALUES ('backend', NEW.id);
END;

DROP TRIGGER stats_usage_attempt_update;
CREATE TRIGGER stats_usage_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.model_turn_id IS NOT NEW.model_turn_id
    OR OLD.run_id IS NOT NEW.run_id
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.backend_kind IS NOT NEW.backend_kind
    OR OLD.provider_id IS NOT NEW.provider_id
    OR OLD.provider_name IS NOT NEW.provider_name
    OR OLD.worker_id IS NOT NEW.worker_id
    OR OLD.worker_name IS NOT NEW.worker_name
    OR OLD.engine_id IS NOT NEW.engine_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.status IS NOT NEW.status
    OR OLD.error_source IS NOT NEW.error_source
    OR OLD.input_tokens IS NOT NEW.input_tokens
    OR OLD.output_tokens IS NOT NEW.output_tokens
    OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
    OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
    OR OLD.reasoning_tokens IS NOT NEW.reasoning_tokens
    OR OLD.first_token_ms IS NOT NEW.first_token_ms
    OR OLD.duration_ms IS NOT NEW.duration_ms
    OR OLD.image_count IS NOT NEW.image_count
    OR OLD.input_characters IS NOT NEW.input_characters
    OR OLD.audio_duration_ms IS NOT NEW.audio_duration_ms
    OR OLD.cost_basis IS NOT NEW.cost_basis
    OR OLD.cost_usd_nanos IS NOT NEW.cost_usd_nanos
    OR OLD.cost_custom_nanos IS NOT NEW.cost_custom_nanos
    OR OLD.billing_state IS NOT NEW.billing_state
    OR OLD.billing_usd_nanos IS NOT NEW.billing_usd_nanos
    OR OLD.billing_custom_nanos IS NOT NEW.billing_custom_nanos
) AND NOT EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_checkpoints
    WHERE source_kind = 'attempt' AND source_id = NEW.id
      AND (scope, identity, bucket_start) NOT IN (
        SELECT s.scope, s.identity, s.bucket_start FROM stats_usage_attempt_source AS s WHERE s.source_id = NEW.id
      );
    INSERT INTO stats_usage_batch_apply (source_kind, source_id) VALUES ('attempt', NEW.id);
    -- 未收尾且后端未变时，只要全局和此后端两条 Run 贡献完整，就没有待核对的
    -- 恢复证据、去重或名称。多后端、已清理的兄弟尝试、迟到修订仍按 Run 核对。
    INSERT INTO stats_usage_batch_apply (source_kind, source_id)
    SELECT 'run', NEW.run_id WHERE
        (OLD.run_id, OLD.backend_kind, OLD.provider_id, OLD.provider_name, OLD.worker_id, OLD.worker_name)
            IS NOT (NEW.run_id, NEW.backend_kind, NEW.provider_id, NEW.provider_name, NEW.worker_id, NEW.worker_name)
        OR EXISTS (SELECT 1 FROM inference_run_observations WHERE id = NEW.run_id AND finished_at IS NOT NULL)
        OR NOT EXISTS (
            SELECT 1 FROM stats_usage_checkpoints
            WHERE source_kind = 'run' AND source_id = NEW.run_id
            GROUP BY source_id
            HAVING COUNT(*) = 2 AND SUM(scope = 'global') = 1
               AND SUM((scope, identity, label) IS (NEW.backend_kind, COALESCE(NEW.provider_id, NEW.worker_id),
                   COALESCE(NULLIF(COALESCE(NEW.provider_name, NEW.worker_name), ''), NEW.provider_id, NEW.worker_id))) = 1
        );
END;

CREATE TRIGGER stats_usage_batch_attempt_update
AFTER UPDATE OF id, model_turn_id, run_id, project_id, backend_kind, provider_id, provider_name, worker_id, worker_name, engine_id, route_purpose, status, error_source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, first_token_ms, duration_ms, image_count, input_characters, audio_duration_ms, cost_basis, cost_usd_nanos, cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos ON target_attempt_observations
WHEN (OLD.id IS NOT NEW.id
    OR OLD.model_turn_id IS NOT NEW.model_turn_id
    OR OLD.run_id IS NOT NEW.run_id
    OR OLD.project_id IS NOT NEW.project_id
    OR OLD.backend_kind IS NOT NEW.backend_kind
    OR OLD.provider_id IS NOT NEW.provider_id
    OR OLD.provider_name IS NOT NEW.provider_name
    OR OLD.worker_id IS NOT NEW.worker_id
    OR OLD.worker_name IS NOT NEW.worker_name
    OR OLD.engine_id IS NOT NEW.engine_id
    OR OLD.route_purpose IS NOT NEW.route_purpose
    OR OLD.status IS NOT NEW.status
    OR OLD.error_source IS NOT NEW.error_source
    OR OLD.input_tokens IS NOT NEW.input_tokens
    OR OLD.output_tokens IS NOT NEW.output_tokens
    OR OLD.cache_read_tokens IS NOT NEW.cache_read_tokens
    OR OLD.cache_write_tokens IS NOT NEW.cache_write_tokens
    OR OLD.reasoning_tokens IS NOT NEW.reasoning_tokens
    OR OLD.first_token_ms IS NOT NEW.first_token_ms
    OR OLD.duration_ms IS NOT NEW.duration_ms
    OR OLD.image_count IS NOT NEW.image_count
    OR OLD.input_characters IS NOT NEW.input_characters
    OR OLD.audio_duration_ms IS NOT NEW.audio_duration_ms
    OR OLD.cost_basis IS NOT NEW.cost_basis
    OR OLD.cost_usd_nanos IS NOT NEW.cost_usd_nanos
    OR OLD.cost_custom_nanos IS NOT NEW.cost_custom_nanos
    OR OLD.billing_state IS NOT NEW.billing_state
    OR OLD.billing_usd_nanos IS NOT NEW.billing_usd_nanos
    OR OLD.billing_custom_nanos IS NOT NEW.billing_custom_nanos
) AND EXISTS (SELECT 1 FROM stats_usage_batch WHERE immediate = 0)
BEGIN
    DELETE FROM stats_usage_batch_sources WHERE source_kind = 'attempt' AND source_id = NEW.id;
    INSERT INTO stats_usage_batch_sources (source_kind, source_id)
    SELECT 'attempt', NEW.id WHERE (NEW.status <> 'running' OR NEW.duration_ms IS NOT NULL
        OR NEW.cost_usd_nanos IS NOT NULL OR NEW.cost_custom_nanos IS NOT NULL
        OR NEW.billing_state IN ('charged', 'unknown'));
END;
