-- 定位与读取可以处在不同的 READ COMMITTED 快照，必须在读取事件时重新验证末端。
WITH boundary AS (
    SELECT r.parent_run_id,i.principal,r.parent_partition_day
    FROM interaction_observations i JOIN inference_run_observations r
      ON r.partition_day=$2 AND r.id=i.root_run_id AND r.interaction_id=i.id
    WHERE i.partition_day=$2 AND i.id=$1 AND i.tool_lineage_tip=$4
      AND ($5::text IS NULL OR i.principal=$5)
), requested AS (
    SELECT DISTINCT $1::text AS interaction_id,unnest($3::text[]) AS tool_id
),
