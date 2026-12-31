WITH active AS (
    SELECT e.sequence, r.id AS run_id, COALESCE(tr.tool_id, e.tool_id) AS tool_id
    FROM inference_run_observations r CROSS JOIN LATERAL (
        SELECT sequence, tool_id, tool_ids FROM observation_events
        WHERE partition_day=$2 AND run_id=r.id AND interaction_id=$1 AND kind='client_tool_handoff'
        OFFSET 0
    ) e LEFT JOIN LATERAL (
        SELECT t.tool_id FROM unnest(e.tool_ids) AS t(tool_id) WHERE t.tool_id IS NOT NULL
    ) tr ON e.tool_ids IS NOT NULL
    WHERE r.partition_day=$2 AND r.interaction_id=$1 AND r.status='waiting_client'
), requested AS (
    SELECT DISTINCT $1::text AS interaction_id, tool_id FROM active WHERE tool_id IS NOT NULL
),
