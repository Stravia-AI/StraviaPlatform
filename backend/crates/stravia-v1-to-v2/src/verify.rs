use super::{MigrationError, Pg, copy::Fingerprint};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use sqlx::AssertSqlSafe as Safe;

// 各计数从原始 v1 数据独立求和，不走 _stravia_v1_expected_* 投影；十进制字符串避免 JSON 丢精度。
async fn metrics(db: &mut Pg, from: &str, agg: &str) -> Result<Value> {
    Ok(sqlx::query_scalar(Safe(format!(
        "SELECT jsonb_object_agg(key,value) FROM (SELECT count(*) AS rows{agg} FROM {from}) m,
          LATERAL jsonb_each_text(to_jsonb(m))"
    )))
    .fetch_one(&mut *db)
    .await?)
}

pub fn failure(table: &str, error: anyhow::Error) -> MigrationError {
    match MigrationError::sanitize(error) {
        MigrationError::Cancelled => MigrationError::Cancelled,
        error => MigrationError::VerifyFailed {
            table: table.into(),
            message: error.to_string(),
        },
    }
}

pub async fn compare(
    db: &mut Pg,
    snapshot: &str,
    table: &str,
    columns: &str,
    expected: &Fingerprint,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let mut tx = sqlx::Connection::begin(db).await?;
    let setup = format!(
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
        SET TRANSACTION SNAPSHOT {snapshot}; SET LOCAL timezone='UTC'"
    );
    crate::exec(&mut tx, setup).await?;
    let actual = crate::copy::fingerprint(&mut tx, table, columns, stop).await?;
    tx.commit().await?;
    ensure!(
        *expected == actual,
        "{table}: row count, aggregate or SHA-256 mismatch: expected={} rows {}, actual={} rows {}",
        expected.rows,
        expected.hex(),
        actual.rows,
        actual.hex()
    );
    Ok(())
}

pub async fn summary(
    db: &mut Pg,
    table: &str,
    columns: &str,
    fp: &Fingerprint,
    stop: &std::sync::atomic::AtomicBool,
    mut sqlite: Option<&mut sqlx::SqliteConnection<'_>>,
) -> Result<Value> {
    let sums = match table {
        "spend_ledgers" => {
            ",sum(spent_custom_nanos::bigint) custom,sum(spent_usd_unconverted_nanos::bigint) usd,sum(coalesce(spend_limit_nanos::bigint,0)) limits"
        }
        "usage_rollups_15m" => {
            ",sum(request_count::bigint) requests,sum(input_tokens_sum::bigint) inputs,sum(output_tokens_sum::bigint) outputs,sum(cost_custom_nanos::bigint) costs,sum(billing_custom_nanos::bigint) billed"
        }
        "model_rollups_15m" => {
            ",sum(request_count::bigint) requests,sum(input_tokens_sum::bigint) inputs,sum(output_tokens_sum::bigint) outputs,
            sum(input_tokens_known::bigint) ik,sum(output_tokens_known::bigint) ok,sum(cache_read_tokens_sum::bigint) cr,
            sum(cache_write_tokens_sum::bigint) cw,sum(cache_read_tokens_known::bigint) rk,sum(cache_write_tokens_known::bigint) wk"
        }
        "instance_window_counts" => {
            ",max(cumulative) cumulative,(extract(epoch FROM min(started_at))*1000)::bigint first,(extract(epoch FROM max(started_at))*1000)::bigint last"
        }
        _ => return Ok(json!([{"filter":"","summary":{"sha256":fp.hex(),"metrics":{"rows":fp.rows.to_string()}}}])),
    };
    let mut report = Vec::new();
    let groups: &[(&str, &str)] = match table {
        "spend_ledgers" => &[
            (
                " WHERE owner_kind=1",
                "(SELECT *,0 AS spend_limit_nanos FROM _stravia_v1_api_key_spend) k",
            ),
            (
                " WHERE owner_kind=2",
                "(SELECT *,0 AS spend_limit_nanos FROM _stravia_v1_project_spend) p",
            ),
            (" WHERE owner_kind=3", "_stravia_v1_user_spend"),
            (" WHERE owner_kind NOT IN(1,2,3)", ""),
        ],
        "usage_rollups_15m" => &[("", "_stravia_v1_stats_usage_buckets")],
        "model_rollups_15m" => &[("", "_stravia_v1_stats_model_breakdown_buckets")],
        "instance_window_counts" => &[("", "_stravia_v1_instance_window_counts")],
        _ => &[("", "")],
    };
    for &(filter, source) in groups {
        let projection = format!("_stravia_v1_expected_{table}{filter}");
        let target = format!("{table}{filter}");
        let raw = if source.is_empty() {
            &projection
        } else {
            source
        };
        let raw_sums = if table == "instance_window_counts" {
            ",max(cumulative::bigint) cumulative,min(started_at_ms::bigint) first,max(started_at_ms::bigint) last"
        } else {
            sums
        };
        let before = if table == "instance_window_counts"
            && let Some(src) = sqlite.as_deref_mut()
        {
            let (rows,cumulative,first,last):(i64,Option<i64>,Option<i64>,Option<i64>)=sqlx::query_as("SELECT count(*),max(cumulative),min(started_at_ms),max(started_at_ms) FROM instance_window_counts").fetch_one(src).await?;
            json!({"rows":rows.to_string(),"cumulative":cumulative.map(|n|n.to_string()),"first":first.map(|n|n.to_string()),"last":last.map(|n|n.to_string())})
        } else {
            metrics(db, raw, raw_sums).await?
        };
        let after = metrics(db, &target, sums).await?;
        ensure!(before == after, "{table}{filter}: aggregate mismatch");
        let mut summary = json!({"metrics":before,"sha256":fp.hex()});
        if !filter.is_empty() {
            let expected = crate::copy::fingerprint(db, &projection, columns, stop).await?;
            let actual = crate::copy::fingerprint(db, &target, columns, stop).await?;
            ensure!(expected == actual, "{table}{filter}: SHA-256 mismatch");
            summary["sha256"] = json!(expected.hex());
        }
        report.push(json!({"filter":filter,"summary":summary}));
    }
    Ok(report.into())
}

// 调用方持有 REPEATABLE READ 快照。每批回滚到保存点以释放本批关系锁。
async fn observation_indexes(db: &mut Pg) -> Result<()> {
    for (source, index, keys, difference) in [
        (
            "observation_events",
            "observation_event_keys",
            "partition_day,sequence",
            "false",
        ),
        (
            "interaction_observations",
            "observation_member_index",
            "partition_day,id",
            "(s.root_id,s.project_id,s.principal,s.last_active_at) IS DISTINCT FROM
          (t.root_id,t.project_id,t.principal,t.last_active_at)",
        ),
    ] {
        let days = crate::mapping::projection_days(db, source).await?;
        let orphan: bool = sqlx::query_scalar(Safe(format!(
            "SELECT EXISTS (SELECT FROM {index} WHERE NOT (partition_day=ANY($1::date[])))"
        )))
        .bind(&days)
        .fetch_one(&mut *db)
        .await?;
        ensure!(!orphan, "{index}: orphan partition day");
        for batch in days.chunks(crate::mapping::PROJECTION_BATCH) {
            let mut check = sqlx::Connection::begin(&mut *db).await?;
            let mismatch: bool = sqlx::query_scalar(Safe(format!("SELECT EXISTS (
                SELECT FROM (SELECT * FROM {source} WHERE partition_day=ANY($1::date[])) s
                FULL JOIN (SELECT * FROM {index} WHERE partition_day=ANY($1::date[])) t USING ({keys})
                WHERE s.partition_day IS NULL OR t.partition_day IS NULL OR {difference})")))
                .persistent(false).bind(batch).fetch_one(&mut *check).await?;
            check.rollback().await?;
            ensure!(!mismatch, "{index}: inconsistent observation projection");
        }
    }
    Ok(())
}

async fn tail_index(db: &mut Pg) -> Result<()> {
    let days = crate::mapping::projection_days(db, "observation_tail_sources").await?;
    let orphan: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM observation_tail_source_index WHERE NOT (partition_day=ANY($1::date[])))")
        .bind(&days).fetch_one(&mut *db).await?;
    ensure!(
        !orphan,
        "observation_tail_source_index: orphan partition day"
    );
    for batch in days.chunks(crate::mapping::PROJECTION_BATCH) {
        let mut tails = sqlx::Connection::begin(&mut *db).await?;
        let mismatch: bool = sqlx::query_scalar("SELECT EXISTS (
            SELECT FROM (SELECT * FROM observation_tail_sources WHERE partition_day=ANY($1::date[])) s
            FULL JOIN (SELECT * FROM observation_tail_source_index WHERE partition_day=ANY($1::date[])) t
              ON (t.partition_day,t.run_id)=(s.partition_day,s.run_id)
            LEFT JOIN interaction_observations i ON i.partition_day=ANY($1::date[])
              AND i.partition_day=s.partition_day AND i.id=s.interaction_id
            WHERE i.id IS NULL OR t.run_id IS NULL OR
              (s.interaction_id,s.principal,i.project_id,s.last_unit_hash,s.generation_node_id,s.expires_at)
              IS DISTINCT FROM
              (t.interaction_id,t.principal,t.project_id,t.last_unit_hash,t.generation_node_id,t.expires_at))")
            .persistent(false).bind(batch).fetch_one(&mut *tails).await?;
        tails.rollback().await?;
        ensure!(
            !mismatch,
            "observation_tail_source_index: inconsistent tail projection"
        );
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PostgreSQL 18"]
async fn tail_projection_rejects_missing_rows_and_orphan_days() -> Result<()> {
    let db = stravia_db::test_harness::TemplateDb::shared(&[])
        .await?
        .clone_isolated()
        .await?;
    let mut conn = db.pool().direct().acquire().await?;
    sqlx::raw_sql("INSERT INTO interaction_observations
        (partition_day,id,principal,project_id,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
        VALUES (current_date,'i','owner','project','i','r','route','running',now(),now());
        INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
        VALUES (current_date,'r','i','http','route','running',false,now(),now());
        INSERT INTO observation_events(partition_day,interaction_id,kind,occurred_at)
        VALUES (current_date,'i','run_admitted',now());
        INSERT INTO observation_tail_sources(partition_day,run_id,interaction_id,principal,last_unit_hash,expires_at)
        VALUES (current_date,'r','i','owner','hash','epoch')").execute(&mut *conn).await?;
    crate::mapping::build_tail_index(&mut conn).await?;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    observation_indexes(&mut tx).await?;
    for (damage, reason) in [
        (
            "UPDATE observation_member_index SET project_id=NULL",
            "inconsistent",
        ),
        ("DELETE FROM observation_event_keys", "inconsistent"),
        (
            "UPDATE observation_member_index SET partition_day=current_date-1000",
            "orphan",
        ),
        (
            "UPDATE observation_event_keys SET partition_day=current_date-1000",
            "orphan",
        ),
    ] {
        let mut damaged = sqlx::Connection::begin(&mut *tx).await?;
        sqlx::query(Safe(damage)).execute(&mut *damaged).await?;
        assert!(
            observation_indexes(&mut damaged)
                .await
                .unwrap_err()
                .to_string()
                .contains(reason)
        );
        damaged.rollback().await?;
    }
    tail_index(&mut tx).await?;
    sqlx::query("UPDATE observation_tail_source_index SET partition_day=current_date-1000")
        .execute(&mut *tx)
        .await?;
    assert!(
        tail_index(&mut tx)
            .await
            .unwrap_err()
            .to_string()
            .contains("orphan partition day")
    );
    sqlx::query("DELETE FROM observation_tail_source_index")
        .execute(&mut *tx)
        .await?;
    assert!(
        tail_index(&mut tx)
            .await
            .unwrap_err()
            .to_string()
            .contains("inconsistent tail projection")
    );
    tx.rollback().await?;
    drop(conn);
    db.cleanup().await?;
    Ok(())
}

pub async fn integrity(db: &mut Pg) -> Result<()> {
    // 先按日核对，随后才能用事件键检查序列，避免 MAX 打开所有事件叶。
    observation_indexes(db).await?;
    // 在同一只读快照内按保存点释放分区及其索引锁，避免跨校验累计。
    let mut sequences = sqlx::Connection::begin(&mut *db).await?;
    crate::exec(&mut sequences,"DO $$ DECLARE col record; maximum bigint; BEGIN
    FOR col IN SELECT c.relname,a.attname FROM pg_class c JOIN pg_attribute a ON a.attrelid=c.oid
      WHERE c.relnamespace=quote_ident(current_schema())::regnamespace AND NOT c.relispartition AND a.attidentity<>'' AND NOT a.attisdropped LOOP
      EXECUTE format('SELECT max(%I) FROM %I',col.attname,CASE WHEN col.relname='observation_events' THEN 'observation_event_keys' ELSE col.relname END) INTO maximum;
      IF maximum > coalesce(pg_sequence_last_value(pg_get_serial_sequence(quote_ident(col.relname),col.attname)::regclass),0) THEN RAISE EXCEPTION 'identity sequence behind'; END IF;
    END LOOP; END $$".into()).await.context("checking identity sequences")?;
    sequences.rollback().await?;
    // 来源和归属表已分别对照 v1 指纹；再查投影的缺行、孤儿和可空列差异。
    tail_index(db).await?;
    // 0017 移除了两条复合外键；节点归属已在投影前检查，正文归属在导入完成后检查。
    let dangling: bool = sqlx::query_scalar(
        "SELECT count(*)<>0 FROM turn_nodes n CROSS JOIN LATERAL unnest(n.content_ids) r(id)
         WHERE NOT EXISTS (SELECT FROM contents c WHERE c.id=r.id AND c.scope_id=n.scope_id)",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(
        !dangling,
        crate::MigrationError::VerifyFailed {
            table: "turn_nodes".into(),
            message: "missing or out-of-scope content".into(),
        }
    );
    let dangling:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM observation_events e CROSS JOIN LATERAL unnest(e.content_ids) r(id)
        WHERE NOT EXISTS(SELECT FROM contents c WHERE c.id=r.id))").fetch_one(&mut *db).await?;
    ensure!(
        !dangling,
        crate::MigrationError::VerifyFailed {
            table: "observation_events".into(),
            message: "missing content".into()
        }
    );
    // 独立核对折叠前后的基数，不以投影视图作为唯一证据。
    for (source, target, expression) in [
        (
            "observation_event_contents",
            "observation_events",
            "coalesce(sum(cardinality(content_ids)),0)",
        ),
        (
            "turn_node_contents",
            "turn_nodes",
            "coalesce(sum(cardinality(content_ids)),0)",
        ),
        ("turn_node_payloads", "turn_nodes", "count(payload)"),
        (
            "turn_node_atomic_checkpoints",
            "turn_nodes",
            "count(atomic_checkpoint_id)",
        ),
        (
            "turn_node_retention WHERE deleting::boolean",
            "turn_nodes",
            "count(*) FILTER (WHERE deleting)",
        ),
        (
            "native_compaction_atomic_checkpoints",
            "native_compactions",
            "count(atomic_checkpoint_id)",
        ),
        (
            "worker_text_route_spaces",
            "models",
            "count(embedding_space_id)",
        ),
        (
            "provider_allowance_guards",
            "providers",
            "coalesce(sum(cardinality(guarded_allowance_keys)),0)",
        ),
        (
            "vendor_data_recovery",
            "providers",
            "coalesce(sum(cardinality(vendor_recovery_kinds)),0)",
        ),
        (
            "provider_allowance_suspensions",
            "provider_allowance_suspensions",
            "count(*) FILTER(WHERE model_id IS NULL)",
        ),
        (
            "provider_model_allowance_suspensions",
            "provider_allowance_suspensions",
            "count(model_id)",
        ),
        (
            "media_derivatives",
            "artifact_derivatives",
            "count(*) FILTER(WHERE derivative_kind='media')",
        ),
        (
            "audio_transcript_derivatives",
            "artifact_derivatives",
            "count(*) FILTER(WHERE derivative_kind='audio_transcript')",
        ),
        (
            "observation_delivered_markers",
            "observation_ephemeral_refs",
            "count(*) FILTER(WHERE ref_kind=1)",
        ),
        (
            "observation_pending_tools",
            "observation_ephemeral_refs",
            "count(*) FILTER(WHERE ref_kind=2)",
        ),
        (
            "history_search_progress",
            "history_search_interactions",
            "count(*)",
        ),
        ("instance_window_clock", "instance_window_state", "count(*)"),
        ("content_gc", "contents", "count(gc_candidate_at)"),
        (
            "history_marker_gc",
            "history_markers",
            "count(gc_candidate_at)",
        ),
        (
            "native_compaction_gc",
            "native_compactions",
            "count(gc_candidate_at)",
        ),
        (
            "redaction_mapping_gc",
            "reversible_redaction_mappings",
            "count(gc_candidate_at)",
        ),
        ("turn_node_gc", "turn_nodes", "count(gc_candidate_at)"),
    ] {
        let mut check = sqlx::Connection::begin(&mut *db).await?;
        let matches: bool = sqlx::query_scalar(Safe(format!(
            "SELECT (SELECT count(*) FROM _stravia_v1_{source})=(SELECT {expression} FROM {target})"
        )))
        .fetch_one(&mut *check)
        .await?;
        check.rollback().await?;
        ensure!(
            matches,
            crate::MigrationError::VerifyFailed {
                table: target.to_owned(),
                message: format!("{source} → {target}: folded count mismatch")
            }
        );
    }
    // 水位按交互归属日复核；两个父表不保证有相同日集，不能复用一侧的日期裁剪另一侧。
    for (parent, mismatch_sql) in [
        ("observation_events", "SELECT EXISTS(SELECT FROM observation_events e
            LEFT JOIN _stravia_v1_history_search_progress p ON p.interaction_id=e.interaction_id
            WHERE e.partition_day=ANY($1::date[]) AND CASE WHEN e.sequence<=p.last_event_sequence::bigint
                THEN e.commit_xid<>'3'::xid8 ELSE e.commit_xid<='3'::xid8 END)"),
        ("history_search_interactions", "SELECT EXISTS(SELECT FROM history_search_interactions
            WHERE partition_day=ANY($1::date[]) AND last_commit_xid<>'3'::xid8)"),
    ] {
        for batch in crate::mapping::projection_days(db, parent).await?.chunks(crate::mapping::PROJECTION_BATCH) {
            let mut check = sqlx::Connection::begin(&mut *db).await?;
            let mismatch: bool = sqlx::query_scalar(Safe(mismatch_sql)).persistent(false)
                .bind(batch).fetch_one(&mut *check).await?;
            check.rollback().await?;
            ensure!(!mismatch, "observation_events: history_search_interactions watermark mismatch");
        }
    }
    let ok: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM pg_constraint
        WHERE connamespace=pg_catalog.quote_ident(current_schema())::regnamespace AND NOT convalidated)
        AND NOT EXISTS(SELECT FROM pg_partitioned_table p JOIN pg_class c ON c.oid=p.partrelid
        WHERE c.relnamespace=pg_catalog.quote_ident(current_schema())::regnamespace AND partdefid<>0)",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(
        ok,
        "unvalidated constraints or DEFAULT partitions in target schema"
    );
    let reserved="content_gc_dirty_scopes replica_leases instance_window_shard_state instance_window_minute_buckets rpm_window_counters ephemeral_auth_flows
       worker_replica_routes billing_entries stats_rollup_outbox audit_events provider_allowance_samples_v2
       provider_allowance_latest provider_allowance_reset_requests provider_allowance_reset_baselines";
    for table in reserved.split_whitespace() {
        let empty: bool =
            sqlx::query_scalar(Safe(format!("SELECT NOT EXISTS(SELECT FROM {table})")))
                .fetch_one(&mut *db)
                .await
                .with_context(|| crate::at_table("checking", table))?;
        ensure!(
            empty,
            crate::MigrationError::VerifyFailed {
                table: table.to_owned(),
                message: "unexpected v2 rows".into()
            }
        );
    }
    Ok(())
}
