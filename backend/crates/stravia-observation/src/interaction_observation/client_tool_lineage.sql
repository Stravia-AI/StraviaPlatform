-- 非末端、旧交互或分叉交互，没有整段证明，逐个核验祖先。
WITH RECURSIVE lineage AS (
    SELECT r.id,r.parent_run_id,r.parent_partition_day,i.principal
    FROM inference_run_observations r JOIN interaction_observations i
      ON i.partition_day=$2 AND i.id=r.interaction_id
    WHERE r.partition_day=$2 AND r.id=$4 AND r.interaction_id=$1
      AND ($5::text IS NULL OR i.principal=$5)
    UNION
    SELECT r.id,r.parent_run_id,r.parent_partition_day,i.principal
    FROM lineage child JOIN inference_run_observations r
      ON r.partition_day=$2 AND r.id=child.parent_run_id
    JOIN interaction_observations i ON i.partition_day=$2 AND i.id=r.interaction_id
      AND i.principal=child.principal
    WHERE child.parent_partition_day=$2 OR child.parent_partition_day IS NULL
), matched AS (
    SELECT item.*,e.kind,e.sequence,l.principal
    FROM lineage l CROSS JOIN LATERAL (
        SELECT kind,sequence,tool_id FROM observation_events
        WHERE partition_day=$2 AND run_id=l.id AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e CROSS JOIN LATERAL (
        WITH tools AS MATERIALIZED (
            SELECT tool_id,is_error,content_id,ordinal FROM observation_event_contents
            WHERE partition_day=$2 AND sequence=e.sequence AND tool_id IS NOT NULL
        )
        SELECT * FROM tools WHERE tool_id=ANY($3::text[])
        UNION ALL
        SELECT e.tool_id,NULL,NULL,NULL WHERE e.tool_id=ANY($3) AND NOT EXISTS(TABLE tools)
    ) item
), boundary AS (
    SELECT l.parent_run_id,l.principal,l.parent_partition_day FROM lineage l
    WHERE l.parent_run_id IS NOT NULL AND l.parent_partition_day IS DISTINCT FROM $2
      AND (l.parent_partition_day IS NOT NULL OR NOT EXISTS (
          SELECT FROM inference_run_observations p WHERE p.partition_day=$2 AND p.id=l.parent_run_id
      ))
)
