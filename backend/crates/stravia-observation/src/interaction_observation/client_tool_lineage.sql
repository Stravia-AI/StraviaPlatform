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
    SELECT item.*, e.kind, e.sequence, l.principal
    FROM lineage l CROSS JOIN LATERAL (
        SELECT kind, sequence, tool_id, tool_ids, tool_is_errors, content_ids
        FROM observation_events
        WHERE partition_day=$2 AND run_id=l.id
          AND kind IN ('client_tool_handoff','client_tool_result')
        OFFSET 0
    ) e CROSS JOIN LATERAL (
        SELECT t.tool_id, t.is_error, t.content_id, (t.ord - 1)::bigint AS ordinal
        FROM unnest(e.tool_ids, e.tool_is_errors, e.content_ids) WITH ORDINALITY
             AS t(tool_id, is_error, content_id, ord)
        WHERE e.tool_ids IS NOT NULL AND t.tool_id = ANY($3::text[])
        UNION ALL
        SELECT e.tool_id, NULL::boolean, NULL::bigint, NULL::bigint
        WHERE e.tool_ids IS NULL AND e.tool_id = ANY($3::text[])
    ) item
), boundary AS (
    SELECT l.parent_run_id,l.principal,l.parent_partition_day FROM lineage l
    WHERE l.parent_run_id IS NOT NULL AND l.parent_partition_day IS DISTINCT FROM $2
      AND (l.parent_partition_day IS NOT NULL OR NOT EXISTS (
          SELECT FROM inference_run_observations p WHERE p.partition_day=$2 AND p.id=l.parent_run_id
      ))
)
