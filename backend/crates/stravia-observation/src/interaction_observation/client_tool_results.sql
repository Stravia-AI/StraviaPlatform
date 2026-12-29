, latest AS (
    SELECT DISTINCT ON (tool_id) *,bool_or(kind='client_tool_handoff') OVER (PARTITION BY tool_id) AS called
    FROM matched ORDER BY tool_id,sequence DESC,ordinal DESC
)
SELECT t.tool_id,t.kind,t.is_error,t.content_id,t.called,t.sequence,
       c.format,c.digest,c.raw_len,t.principal,NULL::date AS parent_day
FROM latest t
LEFT JOIN content_scopes s ON s.principal='api-key:' || t.principal
LEFT JOIN contents c ON c.scope_id=s.id AND c.id=t.content_id
UNION ALL
-- 快路径即使没有父 Run 和工具事件也返回证明行；零行表示末端复核失败。
SELECT parent_run_id,NULL,NULL,NULL,false,0,NULL,NULL,NULL,principal,parent_partition_day
FROM boundary
