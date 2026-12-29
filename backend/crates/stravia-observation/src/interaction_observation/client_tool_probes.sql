-- requested(interaction_id,tool_id) 必须去重。只从指定日的两个 tool 索引出发。
-- 事件有任一工具子项时，事件级 ID 不再参与匹配。
probes AS (
    SELECT e.sequence,e.run_id,e.kind,e.tool_id,NULL::boolean AS is_error,
           NULL::bigint AS content_id,NULL::bigint AS ordinal
    FROM requested q CROSS JOIN LATERAL (
        SELECT sequence,run_id,kind,tool_id FROM observation_events
        WHERE partition_day=$2 AND tool_id=q.tool_id AND interaction_id=q.interaction_id
          AND run_id IS NOT NULL AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e
    WHERE NOT EXISTS (SELECT FROM observation_event_contents tr
                      WHERE tr.partition_day=$2 AND tr.sequence=e.sequence AND tr.tool_id IS NOT NULL)
    UNION ALL
    SELECT e.sequence,e.run_id,e.kind,tr.tool_id,tr.is_error,tr.content_id,tr.ordinal
    FROM requested q CROSS JOIN LATERAL (
        SELECT sequence,tool_id,is_error,content_id,ordinal FROM observation_event_contents
        WHERE partition_day=$2 AND tool_id=q.tool_id OFFSET 0
    ) tr CROSS JOIN LATERAL (
        SELECT sequence,run_id,kind FROM observation_events
        WHERE partition_day=$2 AND sequence=tr.sequence AND interaction_id=q.interaction_id
          AND run_id IS NOT NULL AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e
)
