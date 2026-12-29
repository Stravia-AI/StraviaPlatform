-- SQLite 直接在源快照上按主键关联；只有 PG 源需要在暂存区投影这些关系。
ANALYZE _stravia_v1_turn_nodes(node_pk), _stravia_v1_turn_node_payloads(node_pk), _stravia_v1_turn_node_retention(node_pk),
        _stravia_v1_turn_node_atomic_checkpoints(node_pk), _stravia_v1_observation_events(sequence,interaction_id,rejection_id),
        _stravia_v1_observation_event_contents(sequence);
CREATE TEMP TABLE _stravia_v1_event_days AS
 SELECT e.sequence,coalesce(i.partition_day,pg_temp._stravia_v1_ms(r.occurred_at)::date,pg_temp._stravia_v1_ms(e.occurred_at)::date) partition_day
 FROM _stravia_v1_observation_events e LEFT JOIN _stravia_v1_interaction_days i ON i.id=e.interaction_id
 LEFT JOIN _stravia_v1_rejected_request_observations r ON r.id=e.rejection_id;
CREATE UNIQUE INDEX ON _stravia_v1_event_days(sequence);
ANALYZE _stravia_v1_event_days;
