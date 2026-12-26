use super::{Pg, exec};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::AssertSqlSafe as Safe;

// 由 PostgreSQL 排序（受 work_mem 限制、可落盘）。固定 32 字节行摘要可直接拼接，
// 重复行保留重数；JSONB 在 UTC 下规范化列、精确整数、时间、数组与 NULL。
async fn fingerprint(db: &mut Pg, from: &str, columns: &str, agg: &str) -> Result<Value> {
    // 聚合可超过 i64，报告统一使用十进制字符串，避免 JSON 消费端丢精度。
    let metrics: Value = sqlx::query_scalar(Safe(format!(
        "SELECT jsonb_object_agg(key,value) FROM (SELECT count(*) AS rows{agg} FROM {from}) m,
          LATERAL jsonb_each_text(to_jsonb(m))"
    )))
    .fetch_one(&mut *db)
    .await?;
    exec(
        db,
        format!(
            "DECLARE hashes NO SCROLL CURSOR FOR
        SELECT sha256(convert_to(to_jsonb(r)::text,'UTF8')) h
        FROM (SELECT {columns} FROM {from}) r ORDER BY h"
        ),
    )
    .await?;
    let mut digest = Sha256::new();
    loop {
        let hashes: Vec<Vec<u8>> = sqlx::query_scalar("FETCH 10000 FROM hashes")
            .fetch_all(&mut *db)
            .await?;
        let done = hashes.len() < 10000;
        for hash in hashes {
            digest.update(hash);
        }
        if done {
            break;
        }
    }
    exec(db, "CLOSE hashes".into()).await?;
    let mut hex = String::with_capacity(64);
    for byte in digest.finalize() {
        use std::fmt::Write;
        write!(hex, "{byte:02x}")?;
    }
    Ok(json!({"metrics":metrics,"sha256":hex}))
}

pub async fn compare(db: &mut Pg, table: &str, columns: &str) -> Result<Value> {
    let sums = match table {
        "spend_ledgers" => {
            ",sum(spent_custom_nanos) custom,sum(spent_usd_unconverted_nanos) usd,sum(coalesce(spend_limit_nanos,0)) limits"
        }
        "usage_rollups_15m" => {
            ",sum(request_count) requests,sum(input_tokens_sum) inputs,sum(output_tokens_sum) outputs,sum(cost_custom_nanos) costs,sum(billing_custom_nanos) billed"
        }
        "model_rollups_15m" => {
            ",sum(request_count) requests,sum(input_tokens_sum) inputs,sum(output_tokens_sum) outputs,sum(input_tokens_known) ik,sum(output_tokens_known) ok,sum(cache_read_tokens_sum) cr,sum(cache_write_tokens_sum) cw,sum(cache_read_tokens_known) rk,sum(cache_write_tokens_known) wk"
        }
        "instance_window_counts" => {
            ",max(cumulative) cumulative,min(started_at) first,max(started_at) last"
        }
        _ => "",
    };
    let mut report = Vec::new();
    let filters: &[&str] = if table == "spend_ledgers" {
        &[
            " WHERE owner_kind=1",
            " WHERE owner_kind=2",
            " WHERE owner_kind=3",
            " WHERE owner_kind NOT IN(1,2,3)",
        ]
    } else {
        &[""]
    };
    for filter in filters {
        let expected = fingerprint(db, &format!("expected_{table}{filter}"), columns, sums).await?;
        let actual = fingerprint(db, &format!("public.{table}{filter}"), columns, sums).await?;
        ensure!(
            actual == expected,
            "{table}{filter}: row count, aggregate or SHA-256 mismatch"
        );
        report.push(json!({"filter":filter,"summary":expected}));
    }
    Ok(report.into())
}

pub async fn integrity(db: &mut Pg) -> Result<()> {
    // 独立核对折叠前后的基数，不以投影视图作为唯一证据。
    for (source, target, expression) in [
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
        ("stats_usage_buckets", "usage_rollups_15m", "count(*)"),
    ] {
        let matches: bool = sqlx::query_scalar(Safe(format!(
            "SELECT (SELECT count(*) FROM v1_{source})=(SELECT {expression} FROM public.{target})"
        )))
        .fetch_one(&mut *db)
        .await?;
        ensure!(matches, "{source} → {target}: folded count mismatch");
    }
    let ok: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM pg_constraint
        WHERE connamespace='public'::regnamespace AND NOT convalidated)
        AND NOT EXISTS(SELECT FROM pg_partitioned_table p JOIN pg_class c ON c.oid=p.partrelid
        WHERE c.relnamespace='public'::regnamespace AND partdefid<>0)",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(
        ok,
        "unvalidated constraints or DEFAULT partitions in public"
    );
    let reserved="replica_leases instance_window_minute_buckets rpm_window_counters ephemeral_auth_flows
       worker_replica_routes billing_entries stats_rollup_outbox audit_events provider_allowance_samples_v2
       provider_allowance_latest provider_allowance_reset_requests provider_allowance_reset_baselines";
    for table in reserved.split_whitespace() {
        let empty: bool = sqlx::query_scalar(Safe(format!(
            "SELECT NOT EXISTS(SELECT FROM public.{table})"
        )))
        .fetch_one(&mut *db)
        .await
        .with_context(|| format!("checking {table}"))?;
        ensure!(empty, "{table}: unexpected v2 rows");
    }
    Ok(())
}
