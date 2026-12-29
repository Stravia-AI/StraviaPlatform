-- 与 Run 终态同事务快照恢复证据。清理观测后仍须能折叠，不能在消费端回查源表。
WITH run AS (
    SELECT r.*, i.api_key_id, i.api_key_name, i.project_id, i.project_name, i.cli_user_id,
           i.observation_gap, i.api_key_owner_user_id AS owner_user_id,
           r.status IN ('completed','failed','waiting_client','superseded')
           AND (r.failure_json IS NOT NULL OR coalesce(r.terminal_reason,'') NOT IN
                ('cancelled','client_disconnected','websocket_delivery_dropped','request_aborted'))
           AND NOT r.rejected_before_target AS terminal
    FROM inference_run_observations r
    JOIN interaction_observations i ON (i.partition_day,i.id)=(r.partition_day,r.interaction_id)
    WHERE r.id=$1 AND r.partition_day=$2 AND r.finished_at IS NOT NULL
), attempts AS MATERIALIZED (
    SELECT a.* FROM target_attempt_observations a JOIN run r
      ON (a.partition_day,a.run_id)=(r.partition_day,r.id) WHERE a.partition_day=$2
), evidence AS (
    SELECT r.*, EXISTS (
        SELECT FROM attempts f JOIN attempts s ON f.model_turn_id=s.model_turn_id
        WHERE f.status='failed' AND s.status='completed' AND s.started_at>=f.finished_at
          AND s.finished_at<=r.finished_at
    ) AS retried,
    NOT r.observation_gap AND EXISTS (SELECT FROM attempts WHERE started_at<=r.finished_at)
        AND NOT EXISTS (SELECT FROM attempts WHERE started_at<=r.finished_at AND status IN ('running','interrupted')) AS complete
    FROM run r
)
INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload)
SELECT 1,id,date_bin('15 minutes',started_at,timestamptz 'epoch'),
       jsonb_build_object('charged_at',started_at,'terminal',terminal,'failed',terminal AND status='failed',
           'recovered',terminal AND status<>'failed' AND retried,
           'known',terminal AND (status='failed' OR retried OR complete),
           'api_key_id',api_key_id,'api_key_name',api_key_name,'owner_user_id',owner_user_id,
           'project_id',project_id,'project_name',project_name,'cli_user_id',cli_user_id)
FROM evidence WHERE terminal
UNION ALL
SELECT 1,r.id,date_bin('15 minutes',r.started_at,timestamptz 'epoch'),
       jsonb_build_object('charged_at',r.started_at,'backend_kind',a.backend_kind,
           'provider_id',a.provider_id,'worker_id',a.worker_id,'backend_name',max(coalesce(a.provider_name,a.worker_name)))
FROM run r CROSS JOIN attempts a GROUP BY r.id,r.started_at,a.backend_kind,a.provider_id,a.worker_id
UNION ALL
-- 轮次开始时已计请求。时长按轮次而非重试次数计入全局与业务维度。
SELECT 2,t.id,date_bin('15 minutes',t.started_at,timestamptz 'epoch'),
       jsonb_build_object('charged_at',t.started_at,'route_id',t.route_id,
           'duration_ms',(extract(epoch FROM t.finished_at-t.started_at)*1000)::bigint,
           'api_key_id',CASE WHEN r.cli_user_id IS NULL THEN t.api_key_id END,
           'project_id',CASE WHEN r.cli_user_id IS NULL THEN t.project_id END)
FROM run r JOIN model_turn_observations t ON (t.partition_day,t.run_id)=(r.partition_day,r.id)
WHERE t.partition_day=$2 AND t.finished_at IS NOT NULL
