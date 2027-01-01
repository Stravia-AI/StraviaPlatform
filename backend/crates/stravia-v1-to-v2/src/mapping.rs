//! v1→v2 投影。导入和只读复核都从同一份 v1 快照投影，不读取目标业务行推断期望值。
use super::{Pg, source::Schema};
use anyhow::{Result, bail, ensure};

// 0014 的全局候选投影没有独立 v1 来源，待两种导入路径写完后统一构建。
// 0015 两张派生表由日叶触发器维护，不加入 SAME，也不另行插入。
// 0022 新增的 providers.rpm_limit 在 v1 无来源，按未限额导入。
pub const CE_TARGET_VERSION: i64 = 22;

pub const PROJECTION_BATCH: usize = 16;

// 只读目录，不打开叶表。仅接受实际边界为一天的分区，异常拓扑不得静默漏行。
pub async fn projection_days(db: &mut Pg, parent: &str) -> Result<Vec<chrono::NaiveDate>> {
    let rows: Vec<Option<chrono::NaiveDate>> = sqlx::query_scalar(
        "WITH leaves AS MATERIALIZED (
            SELECT pg_get_expr(c.relpartbound,c.oid) AS bounds, p.inhdetachpending AS pending
            FROM pg_inherits p JOIN pg_class c ON c.oid=p.inhrelid
            WHERE p.inhparent=to_regclass($1)
         ), dates AS (SELECT *,split_part(bounds,chr(39),2)::date AS day FROM leaves)
         SELECT CASE WHEN NOT pending AND bounds=format('FOR VALUES FROM (%L) TO (%L)',day,day+1)
                     THEN day END FROM dates ORDER BY day",
    )
    .bind(parent)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| anyhow::anyhow!("invalid {parent} partition bounds"))
}

pub async fn build_tail_index(db: &mut Pg) -> Result<()> {
    // 调用方在导入完成后使用自动提交连接，每批独立释放叶表与索引锁。
    for days in projection_days(db, "observation_tail_sources")
        .await?
        .chunks(PROJECTION_BATCH)
    {
        sqlx::query("INSERT INTO observation_tail_source_index
            (partition_day,run_id,interaction_id,principal,project_id,last_unit_hash,generation_node_id,expires_at)
            SELECT s.partition_day,s.run_id,s.interaction_id,s.principal,i.project_id,
                   s.last_unit_hash,s.generation_node_id,s.expires_at
            FROM observation_tail_sources s JOIN interaction_observations i
              ON i.partition_day=s.partition_day AND i.id=s.interaction_id
            WHERE s.partition_day=ANY($1::date[]) AND i.partition_day=ANY($1::date[])")
            .persistent(false).bind(days).execute(&mut *db).await?;
    }
    Ok(())
}

// 与基线外键方向一致。自引用表一次 INSERT SELECT，避免跨批次依赖。
pub const SAME:&str="settings instance_window_counts admin_identity admin_sessions projects api_keys cli_grants user_rpm_limits agent_definition_revisions
providers provider_oauth_credentials provider_models provider_model_fingerprints provider_model_cost_rules provider_model_sync_state provider_cost_plans provider_account_holds provider_allowance_samples provider_allowance_suspensions models project_models agent_definition_configs workers model_backends model_changes web_providers worker_credentials worker_enrollment_tokens worker_models worker_model_download_jobs worker_model_license_acceptances worker_engine_spec_caches worker_telemetry_buckets worker_telemetry_gpu_buckets
content_scopes contents vendor_plugins vendor_plugin_sources vendor_plugin_catalogs vendor_plugin_seen_digests vendor_private_state vendor_atomic_lineages vendor_atomic_provider_fences vendor_atomic_leases vendor_atomic_cells vendor_atomic_checkpoints vendor_atomic_checkpoint_cells vendor_atomic_journal_nodes vendor_atomic_journal_pins vendor_atomic_boundary_facts
turn_nodes history_markers history_marker_contents turn_node_markers public_tool_executions tool_child_deliveries native_compactions native_compaction_sources native_compaction_states turn_node_compactions prompt_admission_epoch prompt_admissions history_retention_watermarks artifacts artifact_download_grants worker_transfer_grants credential_custom_rules reversible_redaction_mappings turn_node_redaction_mappings
interaction_observations inference_run_observations model_turn_observations target_attempt_observations rejected_request_observations observation_events observation_tail_sources credential_mapping_reuses history_search_segments";
// personal_key_owners 同时覆盖已删除的个人 Key，stats_model_breakdown_buckets
// 即 v1 的 archive UNION ALL 未 folded facts 再按维度聚合，避免第二份统计口径。
pub const EXTRA: &str = "observation_event_contents provider_allowance_guards vendor_data_recovery worker_text_route_spaces model_change_items turn_node_contents turn_node_payloads turn_node_retention turn_node_atomic_checkpoints native_compaction_atomic_checkpoints provider_model_allowance_suspensions instance_window_clock media_derivatives audio_transcript_derivatives history_search_progress observation_delivered_markers observation_pending_tools api_key_spend project_spend user_spend stats_usage_buckets personal_key_owners stats_model_breakdown_buckets vendor_plugin_check_sequence content_gc history_marker_gc turn_node_gc native_compaction_gc redaction_mapping_gc";
pub const MERGED: &str = "instance_window_state artifact_derivatives observation_ephemeral_refs history_search_interactions spend_ledgers usage_rollups_15m model_rollups_15m";
// 退役：artifact_upload{s,_parts}、stats_usage_batch{,_sources}、
// stats_usage_checkpoints、instance_window_{requests,publications}；其余影子表由上面的视图或序列承接。

pub async fn timestamps(db: &mut Pg, staging: crate::Staging) -> Result<()> {
    // 时间戳从整秒和不足一秒的余数构造，禁止用浮点数转换整个 epoch 微秒值。
    staging.ddl(db,"CREATE FUNCTION pg_temp._stravia_v1_ms(text) RETURNS timestamptz LANGUAGE SQL IMMUTABLE STRICT AS $$
        SELECT to_timestamp($1::bigint / 1000) + ($1::bigint % 1000) * interval '1 millisecond'
    $$;
    CREATE FUNCTION pg_temp._stravia_v1_us(text) RETURNS timestamptz LANGUAGE SQL IMMUTABLE STRICT AS $$
        SELECT to_timestamp($1::bigint / 1000000) + ($1::bigint % 1000000) * interval '1 microsecond'
    $$;".into()).await
}

#[cfg(test)]
mod tests;

// 外层 EXISTS 会按首行成本选计划：无统计的临时表假定大量孤儿，实际全匹配
// 时会对每行重新扫父表。按全量成本规划，保留原来的 text 等值和 NULL 语义。
fn orphan_sql(child: &str, key: &str, parent: &str, pk: &str) -> String {
    format!(
        "SELECT count(*)<>0 FROM _stravia_v1_{child} c
             WHERE NOT EXISTS(SELECT FROM _stravia_v1_{parent} p WHERE p.{pk}=c.{key})"
    )
}

pub async fn prepare(
    db: &mut Pg,
    progress: &mut super::Progress<'_>,
    staging: crate::Staging,
) -> Result<()> {
    timestamps(db, staging).await?;
    staging
        .ddl(db, include_str!("projection.sql").into())
        .await?;
    let invalid: bool = sqlx::query_scalar(
        "SELECT count(*)<>0 FROM _stravia_v1_turn_refs r
         LEFT JOIN _stravia_v1_turn_nodes n USING(node_pk,scope_id)
         WHERE r.valid IS NOT TRUE OR n.node_pk IS NULL",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(
        !invalid,
        crate::MigrationError::dirty(
            "turn_node_contents: invalid node, scope, ordinal or duplicate content".into(),
            "turn_node_contents"
        )
    );
    let invalid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM _stravia_v1_event_refs WHERE valid IS NOT TRUE)",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(
        !invalid,
        crate::MigrationError::dirty(
            "observation_event_contents: invalid ordinal or tool result".into(),
            "observation_event_contents"
        )
    );
    for (child, key, parent, pk) in [
        (
            "observation_event_contents",
            "sequence",
            "observation_events",
            "sequence",
        ),
        (
            "provider_allowance_guards",
            "provider_id",
            "providers",
            "id",
        ),
        ("vendor_data_recovery", "provider_id", "providers", "id"),
        ("model_change_items", "record_id", "model_changes", "id"),
        ("worker_text_route_spaces", "route_id", "models", "id"),
        ("turn_node_payloads", "node_pk", "turn_nodes", "node_pk"),
        ("turn_node_retention", "node_pk", "turn_nodes", "node_pk"),
        (
            "turn_node_atomic_checkpoints",
            "node_pk",
            "turn_nodes",
            "node_pk",
        ),
        (
            "native_compaction_atomic_checkpoints",
            "record_id",
            "native_compactions",
            "id",
        ),
        (
            "history_search_progress",
            "interaction_id",
            "interaction_observations",
            "id",
        ),
    ] {
        progress.check()?;
        let orphan: bool =
            sqlx::query_scalar(sqlx::AssertSqlSafe(orphan_sql(child, key, parent, pk)))
                .fetch_one(&mut *db)
                .await?;
        ensure!(!orphan, "orphaned rows in {child}");
    }
    progress.check()?;
    let mismatched:bool=sqlx::query_scalar(
        "SELECT count(*)<>0 FROM _stravia_v1_native_compaction_atomic_checkpoints a
         JOIN _stravia_v1_native_compactions c ON c.id=a.record_id WHERE c.principal IS DISTINCT FROM a.principal")
        .fetch_one(&mut *db).await?;
    ensure!(
        !mismatched,
        "native_compaction_atomic_checkpoints: principal mismatch"
    );
    Ok(())
}

fn timestamp(table: &str, col: &str, value: &str) -> String {
    match (table, col) {
        // v1 storage/spend.rs 的 advance 与 pg18/spends.rs 的 to_timestamp 均以秒为单位。
        ("admin_sessions" | "cli_grants", _) | ("spend_ledgers", "next_reset_at") => {
            format!("to_timestamp({value}::bigint)")
        }
        (
            "settings"
            | "projects"
            | "api_keys"
            | "providers"
            | "provider_oauth_credentials"
            | "provider_models"
            | "models"
            | "model_backends"
            | "model_changes"
            | "web_providers",
            _,
        )
        | ("provider_cost_plans", "created_at")
        | ("provider_account_holds", "held_at" | "updated_at")
        | ("spend_ledgers", "reset_at" | "updated_at") => format!("{value}::timestamptz"),
        ("provider_account_holds", _) => format!("pg_temp._stravia_v1_us({value})"),
        _ => format!("pg_temp._stravia_v1_ms({value})"),
    }
}
fn join(table: &str) -> &'static str {
    match table {
        "providers" => {
            "LEFT JOIN _stravia_v1_guard_keys g ON g.provider_id=s.id LEFT JOIN _stravia_v1_recovery_keys r ON r.provider_id=s.id"
        }
        "models" => "LEFT JOIN _stravia_v1_worker_text_route_spaces w ON w.route_id=s.id",
        "model_changes" => "LEFT JOIN _stravia_v1_change_items c ON c.record_id=s.id",
        "contents" => "LEFT JOIN (SELECT DISTINCT content_id FROM _stravia_v1_content_gc) gc ON gc.content_id=s.id",
        "history_markers" => "LEFT JOIN (SELECT DISTINCT reference FROM _stravia_v1_history_marker_gc) gc ON gc.reference=s.reference",
        "reversible_redaction_mappings" => "LEFT JOIN (SELECT DISTINCT reference FROM _stravia_v1_redaction_mapping_gc) gc ON gc.reference=s.reference",
        "turn_nodes" => {
            "LEFT JOIN _stravia_v1_turn_node_payloads p USING(node_pk) LEFT JOIN _stravia_v1_turn_node_retention r USING(node_pk) LEFT JOIN _stravia_v1_turn_node_atomic_checkpoints a USING(node_pk)
             LEFT JOIN _stravia_v1_turn_refs refs ON refs.node_pk=s.node_pk AND refs.scope_id=s.scope_id
             LEFT JOIN (SELECT DISTINCT node_pk FROM _stravia_v1_turn_node_gc) gc ON gc.node_pk=s.node_pk"
        }
        "native_compactions" => {
            "LEFT JOIN _stravia_v1_native_compaction_atomic_checkpoints a ON a.record_id=s.id AND a.principal=s.principal
             LEFT JOIN (SELECT DISTINCT record_id FROM _stravia_v1_native_compaction_gc) gc ON gc.record_id=s.id"
        }
        "usage_rollups_15m" => {
            "LEFT JOIN _stravia_v1_personal_key_owners o ON s.scope='api_key' AND o.api_key_id=s.entity_id"
        }
        "observation_events" => {
            "LEFT JOIN _stravia_v1_event_days d USING(sequence)
             LEFT JOIN _stravia_v1_event_refs refs ON refs.sequence=s.sequence
             LEFT JOIN _stravia_v1_history_search_progress p ON p.interaction_id=s.interaction_id"
        }
        "inference_run_observations"
        | "model_turn_observations"
        | "target_attempt_observations"
        | "observation_ephemeral_refs"
        | "observation_tail_sources"
        | "credential_mapping_reuses"
        | "history_search_segments" => "LEFT JOIN _stravia_v1_interaction_days d ON d.id=s.interaction_id",
        _ => "",
    }
}
fn special(table: &str, col: &str) -> Option<&'static str> {
    Some(match (table, col) {
        ("interaction_observations", "tool_lineage_tip") => "NULL::text",
        ("inference_run_observations", "parent_partition_day") => "NULL::date",
        ("inference_run_observations", "stats_rolled_up") => "s.finished_at IS NOT NULL",
        ("observation_events", "content_ids") => "refs.content_ids",
        ("observation_events", "tool_ids") => "refs.tool_ids",
        ("observation_events", "tool_is_errors") => "refs.tool_is_errors",
        // FirstNormalTransactionId 只标记已索引的前缀；尾部必须保留实际提交事务。
        ("observation_events", "commit_xid") => {
            "CASE WHEN s.sequence::bigint<=p.last_event_sequence::bigint THEN '3'::xid8 ELSE pg_current_xact_id() END"
        }
        // 不用 SELECT 列中的 IN：集合超过 work_mem 后 SubPlan 会逐行重扫。
        ("contents", "legacy_digest") => "s.legacy_digest",
        ("contents", "gc_candidate_at") => "CASE WHEN gc.content_id IS NOT NULL THEN now() END",
        ("turn_nodes", "gc_candidate_at") => "CASE WHEN gc.node_pk IS NOT NULL THEN now() END",
        ("native_compactions", "gc_candidate_at") => {
            "CASE WHEN gc.record_id IS NOT NULL THEN now() END"
        }
        ("history_markers" | "reversible_redaction_mappings", "gc_candidate_at") => {
            "CASE WHEN gc.reference IS NOT NULL THEN now() END"
        }
        ("providers", "rpm_limit") => "NULL::integer",
        ("providers", "guarded_allowance_keys") => "coalesce(g.keys,'{}')",
        ("providers", "vendor_recovery_kinds") => "coalesce(r.keys,'{}')",
        ("models", "embedding_space_id") => "w.space_id",
        ("model_changes", "change_types") => {
            "ARRAY(SELECT DISTINCT k FROM unnest(coalesce(c.types,'{}') || CASE WHEN s.record_json::jsonb->>'error' IS NOT NULL THEN ARRAY['sync_failed'] ELSE '{}'::text[] END) k ORDER BY k)"
        }
        ("model_changes", "search_text") => "coalesce(c.search,'')",
        ("turn_nodes", "content_ids") => "coalesce(refs.content_ids,'{}'::bigint[])",
        // 与 0016 一致：只有根是自包含的，不能按深度截断 v1 的增量 payload。
        // v1 只有完整载荷，不存在增量检查点的段间引用。
        ("turn_nodes", "prev_checkpoint_pk") => "NULL::bigint",
        ("turn_nodes", "is_checkpoint") => "s.parent_pk IS NULL",
        ("turn_nodes", "prefix_fingerprint") => "stravia_prefix_bytes(s.prefix_fingerprint)",
        ("turn_nodes", "prefix_controls_fingerprint") => {
            "stravia_prefix_bytes(s.prefix_controls_fingerprint)"
        }
        ("turn_nodes", "prefix_context_fingerprint") => {
            "stravia_prefix_bytes(s.prefix_context_fingerprint)"
        }
        ("turn_nodes", "payload") => "p.payload::bytea",
        ("turn_nodes", "deleting") => "coalesce(r.deleting::boolean,false)",
        ("turn_nodes", "atomic_checkpoint_principal") => "a.principal",
        ("turn_nodes" | "native_compactions", "atomic_checkpoint_id") => "a.checkpoint_id",
        ("public_tool_executions", "owner_replica_id") => "s.process_id",
        ("provider_cost_plans", "effective_to") => {
            "pg_temp._stravia_v1_ms(lead(s.effective_from) OVER (PARTITION BY s.provider_id ORDER BY s.effective_from::bigint,s.id))"
        }
        ("instance_window_counts", "shard_id") => "0::smallint",
        ("instance_window_state", "last_clock_at") => "pg_temp._stravia_v1_ms(s.last_at_ms)",
        ("usage_rollups_15m", "owner_user_id") => "o.owner_user_id",
        ("interaction_observations", "api_key_owner_user_id") => {
            "(SELECT owner_user_id FROM _stravia_v1_personal_key_owners WHERE api_key_id=s.api_key_id)"
        }
        ("interaction_observations", "partition_day") => {
            "pg_temp._stravia_v1_ms(s.started_at)::date"
        }
        ("rejected_request_observations", "partition_day") => {
            "pg_temp._stravia_v1_ms(s.occurred_at)::date"
        }
        (_, "partition_day") => "d.partition_day",
        ("projects" | "usage_rollups_15m", "tenant_id") => "'default'::text",
        ("usage_rollups_15m", "end_user_id" | "billing_scope_id") => "NULL::text",
        ("usage_rollups_15m", "billing_scope_kind") => "NULL::smallint",
        _ => return None,
    })
}

pub fn source_column<'a>(source: &'a [String], column: &str) -> Option<&'a String> {
    [
        column.to_owned(),
        format!("{column}_ms"),
        format!("{column}_micros"),
        format!("{column}_unix_ms"),
    ]
    .into_iter()
    .find_map(|n| source.iter().find(|col| **col == n))
}

pub async fn project(
    db: &mut Pg,
    schema: &Schema,
    table: &str,
    staging: crate::Staging,
) -> Result<String> {
    let source = match table {
        "instance_window_state" => "instance_window_clock",
        "usage_rollups_15m" => "stats_usage_buckets",
        "model_rollups_15m" => "stats_model_breakdown_buckets",
        _ => table,
    };
    let raw = match table {
        "provider_allowance_suspensions"
        | "history_search_interactions"
        | "spend_ledgers"
        | "artifact_derivatives"
        | "observation_ephemeral_refs" => format!("_stravia_v1_fold_{table}"),
        _ => format!("_stravia_v1_{source}"),
    };
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT attname::text,format_type(atttypid,atttypmod) FROM pg_attribute
         WHERE attrelid=to_regclass($1) AND attnum>0 AND NOT attisdropped
            AND attgenerated='' ORDER BY attnum",
    )
    .bind(table)
    .fetch_all(&mut *db)
    .await?;
    let source_cols = if raw.starts_with("_stravia_v1_fold_") {
        sqlx::query_scalar(
            "SELECT attname::text FROM pg_attribute WHERE attrelid=to_regclass($1) AND attnum>0",
        )
        .bind(&raw)
        .fetch_all(&mut *db)
        .await?
    } else {
        schema[source].clone()
    };
    let mut json_columns = Vec::new();
    let mut select = Vec::new();
    let mut names = Vec::new();
    for (c, ty) in columns {
        ensure!(
            c.bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()),
            "unexpected target column in {table}"
        );
        let expr = if matches!(
            table,
            "provider_allowance_suspensions" | "history_search_interactions"
        ) && source_cols.contains(&c)
        {
            format!("s.\"{c}\"")
        } else if let Some(value) = special(table, &c) {
            value.to_string()
        } else if let Some(name) = source_column(&source_cols, &c) {
            if ty == "jsonb" && !raw.starts_with("_stravia_v1_fold_") {
                json_columns.push(name.as_str());
            }
            let value = format!("s.\"{name}\"");
            match ty.as_str() {
                "timestamp with time zone" => timestamp(table, &c, &value),
                "text" | "bigint" | "smallint" | "integer" | "numeric" | "boolean" | "bytea"
                | "double precision" | "tsvector" | "jsonb" => format!("{value}::{ty}"),
                _ => bail!("unsupported target type for {table}.{c}"),
            }
        } else if matches!(
            c.as_str(),
            "storage_kind"
                | "external_key"
                | "created_xid"
                | "gc_mark_xid"
                | "staging_expires_at"
                | "owner_replica_id"
                | "updated_at"
                | "truncated"
        ) || (table == "provider_allowance_suspensions" && c == "id")
        {
            continue;
        } else {
            bail!("missing mapping: {table}.{c}")
        };
        select.push(format!("{expr} AS \"{c}\""));
        names.push(format!("\"{c}\""));
    }
    super::preflight::json_columns(db, source, &json_columns).await?;
    ensure!(!select.is_empty(), "missing target {table}");
    staging
        .ddl(
            db,
            format!(
                "CREATE TEMP VIEW _stravia_v1_expected_{table} AS SELECT {} FROM {raw} s {}",
                select.join(","),
                join(table)
            ),
        )
        .await?;
    Ok(names.join(","))
}
