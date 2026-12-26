CREATE FUNCTION pg_temp.ms(text) RETURNS timestamptz LANGUAGE SQL IMMUTABLE STRICT AS $$
    SELECT to_timestamp($1::bigint / 1000) + ($1::bigint % 1000) * interval '1 millisecond'
$$;
CREATE FUNCTION pg_temp.us(text) RETURNS timestamptz LANGUAGE SQL IMMUTABLE STRICT AS $$
    SELECT to_timestamp($1::bigint / 1000000) + ($1::bigint % 1000000) * interval '1 microsecond'
$$;
CREATE TEMP VIEW guard_keys AS
 SELECT provider_id,array_agg(allowance_key ORDER BY allowance_key) keys FROM v1_provider_allowance_guards GROUP BY provider_id;
CREATE TEMP VIEW recovery_keys AS
 SELECT provider_id,array_agg(data_kind ORDER BY data_kind) keys FROM v1_vendor_data_recovery GROUP BY provider_id;
CREATE TEMP VIEW change_items AS
 SELECT record_id,array_agg(DISTINCT change_type ORDER BY change_type) types,
        string_agg(DISTINCT name_key||E'\n'||model_id_key,E'\n' ORDER BY name_key||E'\n'||model_id_key) search
 FROM v1_model_change_items GROUP BY record_id;
CREATE TEMP VIEW fold_provider_allowance_suspensions AS
 SELECT provider_id, NULL::text model_id, suspended::boolean, suspended_at::timestamptz,
        ARRAY(SELECT jsonb_array_elements_text(triggered_keys::jsonb)) triggered_keys,
        pg_temp.ms(earliest_reset_at) earliest_reset_at, NULL::timestamptz until_at,
        pg_temp.us(evidence_completed_at) evidence_at,
        CASE WHEN suspended::boolean THEN tstzrange(coalesce(suspended_at::timestamptz,pg_temp.us(evidence_completed_at)),NULL,'[)') END effective_range
 FROM v1_provider_allowance_suspensions
 UNION ALL
 SELECT provider_id,model_id,true,NULL,'{}',NULL,pg_temp.ms(until_ms),pg_temp.us(observed_at_micros),
        tstzrange(least(pg_temp.us(observed_at_micros),pg_temp.ms(until_ms)-interval '1 microsecond'),pg_temp.ms(until_ms),'[)')
 FROM v1_provider_model_allowance_suspensions;
CREATE TEMP VIEW fold_artifact_derivatives AS
 SELECT source_artifact_id,'media' derivative_kind,principal scope_principal,profile_key derivative_key,
        derivative_artifact_id,NULL::text stt_route_id,NULL::text params_hash,NULL::text audio_duration_ms,created_at
 FROM v1_media_derivatives
 UNION ALL
 SELECT source_artifact_id,'audio_transcript',principal,'['||to_json(stt_route_id)::text||','||to_json(params_hash)::text||']',
        derivative_artifact_id,stt_route_id,params_hash,audio_duration_ms,created_at FROM v1_audio_transcript_derivatives;
CREATE TEMP VIEW fold_spend_ledgers AS
 SELECT '1'::text owner_kind,api_key_id owner_id,NULL::text spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,updated_at FROM v1_api_key_spend
 UNION ALL SELECT '2',project_id,NULL,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,updated_at FROM v1_project_spend
 UNION ALL SELECT '3',user_id,spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,coalesce(reset_at,'epoch') FROM v1_user_spend;

-- 所有子事件跟随交互根（拒绝请求跟随拒绝发生日），而不是自身发生日。
CREATE TEMP TABLE interaction_days ON COMMIT DROP AS SELECT id,pg_temp.ms(started_at)::date partition_day FROM v1_interaction_observations;
CREATE UNIQUE INDEX ON interaction_days(id);
CREATE TEMP TABLE event_days ON COMMIT DROP AS
 SELECT e.sequence,coalesce(i.partition_day,pg_temp.ms(r.occurred_at)::date,pg_temp.ms(e.occurred_at)::date) partition_day
 FROM v1_observation_events e LEFT JOIN interaction_days i ON i.id=e.interaction_id
 LEFT JOIN v1_rejected_request_observations r ON r.id=e.rejection_id;
CREATE UNIQUE INDEX ON event_days(sequence);
CREATE TEMP VIEW fold_observation_ephemeral_refs AS
 SELECT principal,'1'::text ref_kind,marker_reference ref_key,run_id,interaction_id,expires_at FROM v1_observation_delivered_markers
 UNION ALL SELECT principal,'2',tool_id,run_id,interaction_id,expires_at FROM v1_observation_pending_tools;
CREATE TEMP VIEW fold_history_search_interactions AS
 SELECT pg_temp.ms(i.started_at)::date partition_day,p.interaction_id,i.principal,i.root_id,pg_temp.ms(i.started_at) occurred_at,
        p.last_event_sequence::bigint,p.indexed_terminal::boolean,coalesce(s.n,0)::int segment_count,coalesce(s.tokens,''::tsvector) merged_tokens
 FROM v1_history_search_progress p JOIN v1_interaction_observations i ON p.interaction_id=i.id
 LEFT JOIN (SELECT interaction_id,count(DISTINCT id) n,array_to_tsvector(array_agg(DISTINCT word) FILTER (WHERE word IS NOT NULL)) tokens
            FROM v1_history_search_segments LEFT JOIN LATERAL unnest(tsvector_to_array(tokens::tsvector)) word ON true GROUP BY interaction_id) s USING(interaction_id);
