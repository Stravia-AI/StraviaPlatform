-- requested(interaction_id,tool_id) 必须去重。只从指定日 observation_events 的两个 tool 索引出发。
-- 事件有任一工具子项（tool_ids IS NOT NULL）时，事件级 tool_id 不再参与匹配。
probes AS (
    SELECT e.sequence, e.run_id, e.kind, e.tool_id, NULL::boolean AS is_error,
           NULL::bigint AS content_id, NULL::bigint AS ordinal
    FROM requested q CROSS JOIN LATERAL (
        SELECT sequence, run_id, kind, tool_id FROM observation_events
        WHERE partition_day=$2 AND tool_id=q.tool_id AND interaction_id=q.interaction_id
          AND run_id IS NOT NULL AND kind IN ('client_tool_handoff','client_tool_result')
          AND tool_ids IS NULL
        OFFSET 0
    ) e
    UNION ALL
    SELECT e.sequence, e.run_id, e.kind, tr.tool_id, tr.is_error, tr.content_id, tr.ordinal
    FROM requested q CROSS JOIN LATERAL (
        SELECT sequence, run_id, kind, tool_ids, tool_is_errors, content_ids
        FROM observation_events
        WHERE partition_day=$2 AND tool_ids IS NOT NULL AND tool_ids @> ARRAY[q.tool_id]
          AND interaction_id=q.interaction_id AND run_id IS NOT NULL
          AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e CROSS JOIN LATERAL (
        SELECT t.tool_id, t.is_error, t.content_id, (t.ord - 1)::bigint AS ordinal
        FROM unnest(e.tool_ids, e.tool_is_errors, e.content_ids) WITH ORDINALITY
             AS t(tool_id, is_error, content_id, ord)
        WHERE t.tool_id = q.tool_id
    ) tr
)
