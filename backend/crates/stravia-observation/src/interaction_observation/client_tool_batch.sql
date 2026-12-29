-- 批量回放时同名工具可遍布整日。只读本交互的事件，再按 sequence 展开工具子项。
-- 必须先展开再筛选：只要存在工具子项，即使未命中也不能回退到事件级 ID。
, matched AS (
    SELECT COALESCE(tr.tool_id,e.tool_id) AS tool_id,tr.is_error,tr.content_id,tr.ordinal,
           e.kind,e.sequence,b.principal
    FROM boundary b CROSS JOIN observation_events e
    LEFT JOIN LATERAL (
        SELECT tool_id,is_error,content_id,ordinal FROM observation_event_contents
        WHERE partition_day=$2 AND sequence=e.sequence AND tool_id IS NOT NULL
        OFFSET 0
    ) tr ON true
    WHERE e.partition_day=$2 AND e.interaction_id=$1 AND e.run_id IS NOT NULL
      AND e.kind IN ('client_tool_handoff','client_tool_result')
      AND COALESCE(tr.tool_id,e.tool_id)=ANY($3::text[])
)
