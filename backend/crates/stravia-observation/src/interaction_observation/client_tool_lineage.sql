-- 每次只走一个分区。最后一行返回跨日（或旧数据缺日期）的外部父节点。
WITH RECURSIVE lineage AS (
    SELECT r.id,r.parent_run_id,r.parent_partition_day,i.principal
    FROM inference_run_observations r JOIN interaction_observations i
      ON i.partition_day=$4 AND i.id=r.interaction_id
    WHERE r.partition_day=$4 AND r.id=$1
      AND ($2::text IS NULL OR r.interaction_id=$2)
      AND ($5::text IS NULL OR i.principal=$5)
    UNION
    SELECT r.id,r.parent_run_id,r.parent_partition_day,i.principal
    FROM lineage child JOIN inference_run_observations r
      ON r.partition_day=$4 AND r.id=child.parent_run_id
    JOIN interaction_observations i ON i.partition_day=$4 AND i.id=r.interaction_id
      AND i.principal=child.principal
    WHERE child.parent_partition_day=$4
), matched AS (
    SELECT item.*,e.kind,e.sequence,l.principal
    FROM lineage l CROSS JOIN LATERAL (
        SELECT kind,sequence,tool_id FROM observation_events
        WHERE partition_day=$4 AND run_id=l.id AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e CROSS JOIN LATERAL (
        -- 子项存在时，事件级 ID 不参与匹配，即使子项都不在本次请求里。
        WITH tools AS MATERIALIZED (
            SELECT tool_id,is_error,content_id,ordinal FROM observation_event_contents
            WHERE partition_day=$4 AND sequence=e.sequence AND tool_id IS NOT NULL
        )
        SELECT * FROM tools WHERE tool_id=ANY($3::text[])
        UNION ALL
        SELECT e.tool_id,NULL,NULL,NULL WHERE e.tool_id=ANY($3) AND NOT EXISTS(TABLE tools)
    ) item
), latest AS (
    SELECT DISTINCT ON (tool_id) *,bool_or(kind='client_tool_handoff') OVER (PARTITION BY tool_id) AS called
    FROM matched ORDER BY tool_id,sequence DESC,ordinal DESC
)
SELECT t.tool_id,t.kind,t.is_error,t.content_id,t.called,t.sequence,
       c.format,c.digest,c.raw_len,t.principal,NULL::date AS parent_day
FROM latest t
LEFT JOIN content_scopes s ON s.principal = 'api-key:' || t.principal
LEFT JOIN contents c ON c.scope_id=s.id AND c.id=t.content_id
UNION ALL
SELECT parent_run_id,NULL,NULL,NULL,false,0,NULL,NULL,NULL,principal,parent_partition_day
FROM lineage WHERE parent_run_id IS NOT NULL AND parent_partition_day IS DISTINCT FROM $4
