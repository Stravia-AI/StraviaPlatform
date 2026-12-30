-- 仅由准入事务沿同一 Interaction 的连续父子关系推进。NULL 表示旧数据或已分叉。
ALTER TABLE interaction_observations ADD COLUMN tool_lineage_tip TEXT;

CREATE INDEX idx_inference_runs_waiting_tools
    ON inference_run_observations (interaction_id, id) WHERE status='waiting_client';
