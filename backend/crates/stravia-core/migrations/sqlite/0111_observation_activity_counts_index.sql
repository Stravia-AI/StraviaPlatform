-- 观测摘要批量统计逻辑工具调用与思考块计数；与 observation_events_visible_idx 分离，
-- 使两类事件查询各自命中对应部分索引，避免 OR 条件退化为按交互全量事件扫描。
CREATE INDEX observation_events_activity_counts_idx
    ON observation_events(interaction_id, sequence)
    WHERE kind IN ('client_tool_handoff', 'platform_tool_started', 'model_thinking');
