-- 临时表没有自动统计。只采样大表关联键，不读取宽 payload 的统计值。
ANALYZE _stravia_v1_interaction_observations(id), _stravia_v1_history_search_progress(interaction_id),
        _stravia_v1_rejected_request_observations(id);
-- 保留标量子查询对重复 owner 的报错，同时避免逐交互全表查找。
CREATE INDEX ON _stravia_v1_personal_key_owners(api_key_id);
ANALYZE _stravia_v1_personal_key_owners(api_key_id);

-- 两种来源共用同一份有序投影。原始暂存列是 text，排序与唯一性检查必须按数值进行。
ANALYZE _stravia_v1_turn_nodes(node_pk), _stravia_v1_turn_node_payloads(node_pk),
        _stravia_v1_turn_node_retention(node_pk), _stravia_v1_turn_node_atomic_checkpoints(node_pk);
CREATE TEMP TABLE _stravia_v1_turn_refs AS
 SELECT node_pk, scope_id, array_agg(content_id::bigint ORDER BY ordinal::bigint) content_ids,
        min(ordinal::bigint) = 0 AND max(ordinal::bigint) = count(*) - 1
        AND count(DISTINCT ordinal::bigint) = count(*)
        AND count(DISTINCT content_id::bigint) = count(*) AS valid
 FROM _stravia_v1_turn_node_contents GROUP BY node_pk, scope_id;
ANALYZE _stravia_v1_turn_refs(node_pk,scope_id);

CREATE TEMP VIEW _stravia_v1_guard_keys AS
 SELECT provider_id,array_agg(allowance_key ORDER BY allowance_key) keys FROM _stravia_v1_provider_allowance_guards GROUP BY provider_id;
CREATE TEMP VIEW _stravia_v1_recovery_keys AS
 SELECT provider_id,array_agg(data_kind ORDER BY data_kind) keys FROM _stravia_v1_vendor_data_recovery GROUP BY provider_id;
CREATE TEMP VIEW _stravia_v1_change_items AS
 SELECT record_id,array_agg(DISTINCT change_type ORDER BY change_type) types,
        string_agg(DISTINCT name_key||E'\n'||model_id_key,E'\n' ORDER BY name_key||E'\n'||model_id_key) search
 FROM _stravia_v1_model_change_items GROUP BY record_id;
CREATE TEMP VIEW _stravia_v1_fold_provider_allowance_suspensions AS
 SELECT provider_id, NULL::text model_id, suspended::boolean, suspended_at::timestamptz,
        ARRAY(SELECT jsonb_array_elements_text(triggered_keys::jsonb)) triggered_keys,
        pg_temp._stravia_v1_ms(earliest_reset_at) earliest_reset_at, NULL::timestamptz until_at,
        pg_temp._stravia_v1_us(evidence_completed_at) evidence_at,
        CASE WHEN suspended::boolean THEN tstzrange(coalesce(suspended_at::timestamptz,pg_temp._stravia_v1_us(evidence_completed_at)),NULL,'[)') END effective_range
 FROM _stravia_v1_provider_allowance_suspensions
 UNION ALL
 SELECT provider_id,model_id,true,NULL,'{}',NULL,pg_temp._stravia_v1_ms(until_ms),pg_temp._stravia_v1_us(observed_at_micros),
        tstzrange(least(pg_temp._stravia_v1_us(observed_at_micros),pg_temp._stravia_v1_ms(until_ms)-interval '1 microsecond'),pg_temp._stravia_v1_ms(until_ms),'[)')
 FROM _stravia_v1_provider_model_allowance_suspensions;
CREATE TEMP VIEW _stravia_v1_fold_artifact_derivatives AS
 SELECT source_artifact_id,'media' derivative_kind,principal scope_principal,profile_key derivative_key,
        derivative_artifact_id,NULL::text stt_route_id,NULL::text params_hash,NULL::text audio_duration_ms,created_at
 FROM _stravia_v1_media_derivatives
 UNION ALL
 SELECT source_artifact_id,'audio_transcript',principal,'['||to_json(stt_route_id)::text||','||to_json(params_hash)::text||']',
        derivative_artifact_id,stt_route_id,params_hash,audio_duration_ms,created_at FROM _stravia_v1_audio_transcript_derivatives;
CREATE TEMP VIEW _stravia_v1_fold_spend_ledgers AS
 SELECT '1'::text owner_kind,api_key_id owner_id,NULL::text spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,updated_at FROM _stravia_v1_api_key_spend
 UNION ALL SELECT '2',project_id,NULL,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,updated_at FROM _stravia_v1_project_spend
 UNION ALL SELECT '3',user_id,spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,reset_at,reset_policy,next_reset_at,coalesce(reset_at,'epoch') FROM _stravia_v1_user_spend;

-- 所有子事件跟随交互根（拒绝请求跟随拒绝发生日），而不是自身发生日。
CREATE TEMP TABLE _stravia_v1_interaction_days AS SELECT id,pg_temp._stravia_v1_ms(started_at)::date partition_day FROM _stravia_v1_interaction_observations;
CREATE UNIQUE INDEX ON _stravia_v1_interaction_days(id);
ANALYZE _stravia_v1_interaction_days;

ANALYZE _stravia_v1_observation_events(sequence,interaction_id,rejection_id),
        _stravia_v1_observation_event_contents(sequence);
CREATE TEMP TABLE _stravia_v1_event_days AS
 SELECT e.sequence,coalesce(i.partition_day,pg_temp._stravia_v1_ms(r.occurred_at)::date,pg_temp._stravia_v1_ms(e.occurred_at)::date) partition_day
 FROM _stravia_v1_observation_events e LEFT JOIN _stravia_v1_interaction_days i ON i.id=e.interaction_id
 LEFT JOIN _stravia_v1_rejected_request_observations r ON r.id=e.rejection_id;
CREATE UNIQUE INDEX ON _stravia_v1_event_days(sequence);
ANALYZE _stravia_v1_event_days;

CREATE TEMP TABLE _stravia_v1_event_refs AS
 SELECT sequence, array_agg(content_id::bigint ORDER BY ordinal::bigint) content_ids,
        CASE WHEN bool_or(tool_id IS NOT NULL) THEN array_agg(tool_id ORDER BY ordinal::bigint) END tool_ids,
        CASE WHEN bool_or(tool_id IS NOT NULL) THEN array_agg(is_error::boolean ORDER BY ordinal::bigint) END tool_is_errors,
        min(ordinal::bigint)=0 AND max(ordinal::bigint)=count(*)-1 AND count(DISTINCT ordinal::bigint)=count(*)
        AND bool_and((tool_id IS NULL)=(is_error IS NULL) AND content_id IS NOT NULL) AS valid
 FROM _stravia_v1_observation_event_contents GROUP BY sequence;
CREATE UNIQUE INDEX ON _stravia_v1_event_refs(sequence);
ANALYZE _stravia_v1_event_refs(sequence);
CREATE TEMP VIEW _stravia_v1_fold_observation_ephemeral_refs AS
 SELECT principal,'1'::text ref_kind,marker_reference ref_key,run_id,interaction_id,expires_at FROM _stravia_v1_observation_delivered_markers
 UNION ALL SELECT principal,'2',tool_id,run_id,interaction_id,expires_at FROM _stravia_v1_observation_pending_tools;
CREATE TEMP VIEW _stravia_v1_fold_history_search_interactions AS
 SELECT pg_temp._stravia_v1_ms(i.started_at)::date partition_day,p.interaction_id,i.principal,i.root_id,pg_temp._stravia_v1_ms(i.started_at) occurred_at,
        p.last_event_sequence::bigint,'3'::xid8 AS last_commit_xid,p.indexed_terminal::boolean,coalesce(s.n,0)::int segment_count,coalesce(s.merged,''::tsvector) merged_tokens
 FROM _stravia_v1_history_search_progress p JOIN _stravia_v1_interaction_observations i ON p.interaction_id=i.id
 LEFT JOIN _stravia_v1_search_words s USING(interaction_id);
