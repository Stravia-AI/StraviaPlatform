-- Keep the source bounded even when the planner chooses to materialize the insert.
WITH keys AS (
    SELECT * FROM stats_usage_checkpoints
    WHERE source_kind IN ('turn', 'attempt') AND scope = 'api_key'
      AND (source_kind, source_id, scope, identity, bucket_start) > ($1, $2, 'api_key', $3, $4)
    ORDER BY source_kind, source_id, scope, identity, bucket_start
    LIMIT $5
)
INSERT INTO stats_usage_checkpoints (source_kind, source_id, scope, bucket_start, identity, entity_id, label, request_count,
        terminal_request_count, failed_request_count, recovered_request_count, recovery_known_request_count,
        upstream_request_count, upstream_error_count, input_tokens_sum, input_tokens_known,
        output_tokens_sum, output_tokens_known, cache_read_tokens_sum, cache_read_tokens_known,
        cache_write_tokens_sum, cache_write_tokens_known, reasoning_tokens_sum, reasoning_tokens_known,
        duration_ms_sum, duration_ms_count, first_token_ms_sum, first_token_ms_count,
        successful_attempt_count, successful_output_known_count, successful_duration_known_count, successful_output_sum,
        successful_duration_sum, last_used_at, cost_custom_nanos, cost_usd_unconverted_nanos,
        cost_known_count, cost_unknown_count, payg_cost_custom_nanos, payg_cost_usd_unconverted_nanos,
        payg_cost_known_count, payg_cost_unknown_count, billing_custom_nanos, billing_usd_unconverted_nanos,
        billing_charged_count, billing_unknown_count, image_count_sum, input_characters_sum,
        audio_duration_ms_sum, audio_duration_known_count, tps_excluded_attempt_count)
SELECT k.source_kind, k.source_id, 'project_api_key:' || p.identity, k.bucket_start, k.identity, k.entity_id, k.label, k.request_count,
        k.terminal_request_count, k.failed_request_count, k.recovered_request_count, k.recovery_known_request_count,
        k.upstream_request_count, k.upstream_error_count, k.input_tokens_sum, k.input_tokens_known,
        k.output_tokens_sum, k.output_tokens_known, k.cache_read_tokens_sum, k.cache_read_tokens_known,
        k.cache_write_tokens_sum, k.cache_write_tokens_known, k.reasoning_tokens_sum, k.reasoning_tokens_known,
        k.duration_ms_sum, k.duration_ms_count, k.first_token_ms_sum, k.first_token_ms_count,
        k.successful_attempt_count, k.successful_output_known_count, k.successful_duration_known_count, k.successful_output_sum,
        k.successful_duration_sum, k.last_used_at, k.cost_custom_nanos, k.cost_usd_unconverted_nanos,
        k.cost_known_count, k.cost_unknown_count, k.payg_cost_custom_nanos, k.payg_cost_usd_unconverted_nanos,
        k.payg_cost_known_count, k.payg_cost_unknown_count, k.billing_custom_nanos, k.billing_usd_unconverted_nanos,
        k.billing_charged_count, k.billing_unknown_count, k.image_count_sum, k.input_characters_sum,
        k.audio_duration_ms_sum, k.audio_duration_known_count, k.tps_excluded_attempt_count
FROM keys k
JOIN stats_usage_checkpoints p ON p.source_kind = k.source_kind AND p.source_id = k.source_id
    AND p.bucket_start = k.bucket_start AND p.scope = 'project';
