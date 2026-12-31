, matched AS (
    SELECT COALESCE(tr.tool_id, e.tool_id) AS tool_id, tr.is_error, tr.content_id, tr.ordinal,
           e.kind, e.sequence, b.principal
    FROM boundary b CROSS JOIN observation_events e
    LEFT JOIN LATERAL (
        SELECT t.tool_id, t.is_error, t.content_id, (t.ord - 1)::bigint AS ordinal
        FROM unnest(e.tool_ids, e.tool_is_errors, e.content_ids) WITH ORDINALITY
             AS t(tool_id, is_error, content_id, ord)
        WHERE t.tool_id IS NOT NULL
    ) tr ON e.tool_ids IS NOT NULL
    WHERE e.partition_day=$2 AND e.interaction_id=$1 AND e.run_id IS NOT NULL
      AND e.kind IN ('client_tool_handoff','client_tool_result')
      AND (
          (e.tool_ids IS NOT NULL AND e.tool_ids && $3::text[] AND tr.tool_id = ANY($3::text[]))
          OR (e.tool_ids IS NULL AND e.tool_id = ANY($3::text[]))
      )
)
