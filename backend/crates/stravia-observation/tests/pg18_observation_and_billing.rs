use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use futures::future::try_join_all;
use std::{num::NonZeroU32, time::Duration};
use stravia_db::{
    CE_DAILY_DETACH_ORDER, DbPool,
    test_harness::{LocalPg18Cluster, TemplateDb},
};
use stravia_observation::{
    billing::{Amount, AttemptAmounts, BillingOutcome, CostBasis},
    pg18::{
        batcher::AttemptUsageBatcher,
        billing::{self, AttemptUsage, settle},
        events::*,
        observations::*,
        retention,
        rollup_worker::StatsRollupWorker,
    },
    storage_codec,
};
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_observation_and_billing() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let template = TemplateDb::get_or_create(cluster.admin_url(), &[]).await?;
    let db = template.clone_isolated().await?;
    let pool = db.pool();
    // 夹具默认异步提交，用临时测试约束检查真实写入时的会话值，而非检查 SQL 源码。
    sqlx::query("ALTER TABLE billing_entries ADD CONSTRAINT tier_a CHECK(current_setting('synchronous_commit')='on')").execute(pool.primary()).await?;
    sqlx::query("ALTER TABLE observation_events ADD CONSTRAINT tier_b CHECK(current_setting('synchronous_commit')='off')").execute(pool.primary()).await?;
    let now = Utc::now();
    let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let single = DbPool::connect(pool.config().clone().with_max_connections(1)).await?;
    sqlx::query("SET TIME ZONE 'Asia/Shanghai'")
        .execute(single.primary())
        .await?;
    sqlx::query("SET synchronous_commit = on")
        .execute(single.primary())
        .await?;
    let run = cross_midnight(&single, midnight).await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW synchronous_commit")
            .fetch_one(single.primary())
            .await?,
        "on"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW TIME ZONE")
            .fetch_one(single.primary())
            .await?,
        "Asia/Shanghai"
    );
    single.close().await;
    // 已过期的清零计划在同一次扣费中滚动；过期前金额不能带到新周期。
    sqlx::query(r#"INSERT INTO spend_ledgers (owner_kind,owner_id,spent_custom_nanos,next_reset_at,reset_policy)
        VALUES (3,'operator',100,now()-interval '40 days','{"type":"monthly","day":1,"time":"00:00","timezone":"UTC"}')"#)
        .execute(pool.primary()).await?;
    concurrent_writes(pool, &run, now).await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT reset_at<=now() AND next_reset_at>now() FROM spend_ledgers WHERE owner_kind=3"
        )
        .fetch_one(pool.primary())
        .await?
    );
    batches(pool, now).await?;
    rollups(pool, now).await?;
    let report =
        retention::maintain(pool, now + TimeDelta::days(1), NonZeroU32::new(1).unwrap()).await?;
    let suffix = (midnight - TimeDelta::days(1)).format("%Y%m%d");
    let expected: Vec<_> = CE_DAILY_DETACH_ORDER
        .iter()
        .map(|name| format!("{name}_p{suffix}"))
        .collect();
    assert_eq!(report.detached_partitions, expected);
    for table in expected {
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
                .bind(table)
                .fetch_one(pool.primary())
                .await?
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM billing_entries")
            .fetch_one(pool.primary())
            .await?,
        323
    );
    db.cleanup().await?;
    Ok(())
}

async fn cross_midnight(pool: &DbPool, midnight: DateTime<Utc>) -> Result<Run> {
    let start = midnight - TimeDelta::seconds(2);
    let end = midnight + TimeDelta::seconds(3);
    let content=sqlx::query_scalar("WITH s AS (INSERT INTO content_scopes (principal) VALUES ('p') RETURNING id)
        INSERT INTO contents (scope_id,digest,format,raw_len,body) SELECT id,sha256('abc'),0,3,$1 FROM s RETURNING id")
        .bind(storage_codec::encode(b"abc".as_slice().into())?).fetch_one(pool.primary()).await?;
    let mut tx = ObservationTx::begin(pool).await?;
    let interaction = tx
        .interaction("i", "p", "root", "r", "route", start)
        .await?;
    let run = tx
        .run(&interaction, "r", "http", "route", midnight, false)
        .await?;
    tx.turn(&run, "t", "route", midnight, 0).await?;
    tx.attempt(
        &run,
        Attempt {
            id: "a",
            turn: "t",
            target: "target",
            backend: Backend::Provider {
                id: "provider",
                name: "provider",
            },
            model: "m",
            protocol: "http",
            started_at: midnight,
            finished_at: Some(end),
            status: "completed",
            sequence: 0,
        },
    )
    .await?;
    let raw = vec![42; 32768];
    let sequence = tx
        .append(
            Source::Run(&run),
            Event {
                occurred_at: end,
                kind: "client_visible_content",
                attrs: Some(Payload::Plain(&raw)),
                item: Some(Item {
                    ordinal: 0,
                    complete: true,
                    turn: Some("t"),
                    attempt: Some("a"),
                    envelope: Some(Payload::Encoded(b"encoded")),
                }),
                contents: &[Content {
                    id: content,
                    tool: None,
                }],
            },
        )
        .await?;
    tx.index_segment(
        &run,
        sequence,
        Segment {
            ordinal: 0,
            weight: 1,
            byte_start: 0,
            byte_end: 3,
            text: "abc",
        },
    )
    .await?;
    for reference in [
        Reference::PendingTool("tool"),
        Reference::DeliveredMarker("marker"),
        Reference::Tail {
            hash: "hash",
            generation_node: None,
        },
    ] {
        tx.reference(&run, reference, end).await?;
    }
    tx.reuse(&run, "marker", "input", None, true, end).await?;
    let rejection = tx
        .reject(RejectedRequest {
            id: "reject",
            occurred_at: start,
            method: "GET",
            path: "/",
            protocol: "http",
            stage: "auth",
            code: "failed",
            status_code: 403,
            debug_enabled: false,
        })
        .await?;
    tx.append(
        Source::Rejection(&rejection),
        Event {
            occurred_at: end,
            kind: "rejected",
            attrs: None,
            item: None,
            contents: &[],
        },
    )
    .await?;
    tx.finish(&run, "t", "completed", end, sequence).await?;
    tx.commit().await?;
    let key = Interaction::load(pool, start.date_naive(), "i").await?;
    assert_eq!(key.partition_day(), start.date_naive());
    let (attrs,envelope,at):(Vec<u8>,Vec<u8>,DateTime<Utc>)=sqlx::query_as("SELECT e.attrs,e.envelope,i.last_active_at FROM interaction_observations i
        JOIN observation_events e ON (i.partition_day,i.id)=(e.partition_day,e.interaction_id)
        JOIN observation_event_contents c ON (c.sequence,c.partition_day)=(e.sequence,e.partition_day) WHERE i.partition_day=$1 AND e.sequence=$2")
        .bind(key.partition_day()).bind(sequence).fetch_one(pool.primary()).await?;
    assert_eq!(at, end);
    assert_eq!(storage_codec::decode(&attrs)?.as_ref(), raw);
    assert_eq!(envelope, b"encoded");
    Ok(run)
}

fn usage(now: DateTime<Utc>, id: usize) -> AttemptUsage {
    AttemptUsage {
        charged_at: now,
        attempt_id: format!("a{id}"),
        interaction_id: "i".into(),
        run_id: "r".into(),
        api_key_id: Some(format!("key{}", id % 3)),
        project_id: Some(format!("project{}", id % 2)),
        owner_user_id: Some("operator".into()),
        backend: billing::Backend::Provider {
            provider_id: "provider".into(),
        },
        route_id: "route".into(),
        upstream_model: "model".into(),
        input_tokens: Some(3),
        output_tokens: Some(5),
        cache_read_tokens: None,
        cache_write_tokens: Some(0),
        amounts: AttemptAmounts {
            cost_basis: CostBasis::Usage,
            cost: None,
            billing: Some(BillingOutcome::Charged(Amount {
                custom_nanos: Some(7),
                usd_nanos: 2,
            })),
        },
    }
}

async fn concurrent_writes(pool: &DbPool, run: &Run, now: DateTime<Utc>) -> Result<()> {
    let winners =
        try_join_all((0..8).map(|_| async move { settle(pool, &[usage(now, 0)]).await })).await?;
    assert_eq!(winners.iter().sum::<usize>(), 1);
    let totals:(i64,i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM billing_entries WHERE uuid_extract_version(id)=7),
        (SELECT count(*) FROM stats_rollup_outbox WHERE payload->>'owner_user_id'='operator'),count(*),min(spent_custom_nanos) FROM spend_ledgers").fetch_one(pool.primary()).await?;
    assert_eq!(totals, (1, 1, 3, 7));
    let mut invalid = usage(now, 999);
    invalid.owner_user_id = Some("".into());
    let err = settle(pool, &[invalid])
        .await
        .unwrap_err()
        .downcast::<sqlx::Error>()?;
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let events = try_join_all((0..64).map(|_| async move {
        let mut tx = ObservationTx::begin(pool).await?;
        let seq = tx
            .append(
                Source::Run(run),
                Event {
                    occurred_at: now,
                    kind: "event",
                    attrs: None,
                    item: None,
                    contents: &[],
                },
            )
            .await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(seq)
    }));
    let charges =
        try_join_all((1..=64).map(|i| async move { settle(pool, &[usage(now, i)]).await }));
    // 并发写入期间用独立连接采样，不能等所有事务结束后才检查锁。
    let mut observer = pool.primary().acquire().await?;
    let writes = async { tokio::try_join!(events, charges) };
    tokio::pin!(writes);
    let mut samples = 0;
    let (mut ids, counts) = loop {
        tokio::select! {
            result = &mut writes => break result?,
            waiting = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database())").fetch_one(&mut *observer) => {
                assert_eq!(waiting?, 0);
                samples += 1;
            }
        }
    };
    assert!(samples > 0);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 64);
    assert_eq!(counts.iter().sum::<usize>(), 64);
    Ok(())
}

async fn batches(pool: &DbPool, now: DateTime<Utc>) -> Result<()> {
    let b = AttemptUsageBatcher::start(pool.clone());
    let mut receipts = Vec::new();
    for i in 65..321 {
        receipts.push(b.enqueue(usage(now, i)).await?);
    }
    for receipt in receipts {
        timeout(Duration::from_secs(5), receipt).await??.unwrap();
    }
    let largest: i64 = sqlx::query_scalar(
        "SELECT max(n) FROM (SELECT count(*) n FROM stats_rollup_outbox GROUP BY commit_xid) t",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(largest, 256);
    let before = tokio::time::Instant::now();
    timeout(Duration::from_secs(5), b.enqueue(usage(now, 321)).await?)
        .await??
        .unwrap();
    assert!(before.elapsed() >= Duration::from_millis(100));
    let last = b.enqueue(usage(now, 322)).await?;
    assert_eq!(b.shutdown().await?, 258);
    last.await?.unwrap();
    Ok(())
}

async fn rollups(pool: &DbPool, now: DateTime<Utc>) -> Result<()> {
    let a = StatsRollupWorker::new(pool.clone());
    let b = StatsRollupWorker::new(pool.clone());
    let mut blocker = pool.primary().begin().await?;
    sqlx::query("SELECT id FROM stats_rollup_outbox ORDER BY id LIMIT 1 FOR UPDATE")
        .fetch_one(&mut *blocker)
        .await?;
    let (x, y) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(a.fold_once(), b.fold_once())
    })
    .await??;
    assert_eq!(x + y, 322);
    assert!(x > 0 && y > 0);
    blocker.rollback().await?;
    assert_eq!(a.fold_once().await?, 1);
    assert_eq!(b.fold_once().await?, 0);
    let expected = 323 * 7;
    let ledger:Vec<i64>=sqlx::query_scalar("SELECT sum(spent_custom_nanos)::bigint FROM spend_ledgers GROUP BY owner_kind ORDER BY owner_kind").fetch_all(pool.primary()).await?;
    assert_eq!(ledger, [expected; 3]);
    let charged: i64 =
        sqlx::query_scalar("SELECT sum(billing_custom_nanos)::bigint FROM billing_entries")
            .fetch_one(pool.primary())
            .await?;
    assert_eq!(charged, expected);
    let bucket = DateTime::from_timestamp_secs(now.timestamp().div_euclid(900) * 900).unwrap();
    let usage:(i64,i64,i64)=sqlx::query_as("SELECT sum(billing_custom_nanos)::bigint,sum(upstream_request_count)::bigint,sum(total_tokens)::bigint FROM usage_rollups_15m WHERE bucket_start=$1 AND owner_user_id='operator'").bind(bucket).fetch_one(pool.primary()).await?;
    assert_eq!(usage, (expected, 323, 323 * 8));
    // DDL 中模型表只有请求数与 token，不把金额伪装成 token。
    let model:(i64,i64)=sqlx::query_as("SELECT sum(request_count)::bigint,sum(input_tokens_sum+output_tokens_sum)::bigint FROM model_rollups_15m WHERE bucket_start=$1").bind(bucket).fetch_one(pool.primary()).await?;
    assert_eq!(model, (usage.1, usage.2));
    sqlx::query("INSERT INTO stats_rollup_outbox (source_kind,source_id,bucket_start,payload) VALUES(3,'bad',now(),'{\"input_tokens\":\"bad\"}')").execute(pool.primary()).await?;
    assert_eq!(a.fold_once().await?, 1);
    assert_eq!(a.fold_once().await?, 0);
    let code: String = sqlx::query_scalar(
        "SELECT payload->>'_sqlstate' FROM stats_rollup_outbox WHERE source_id='bad'",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(code, "22P02");
    // 在测试库中推进重试期限，不依赖墙钟等待；死信保留原始数据并停止自动消费。
    for _ in 1..5 {
        sqlx::query(
            "UPDATE stats_rollup_outbox SET payload=payload-'_retry_at' WHERE source_id='bad'",
        )
        .execute(pool.primary())
        .await?;
        assert_eq!(a.fold_once().await?, 1);
    }
    let dead: bool = sqlx::query_scalar("SELECT payload @> '{\"_dead\":true,\"_tries\":5,\"input_tokens\":\"bad\"}' FROM stats_rollup_outbox WHERE source_id='bad'").fetch_one(pool.primary()).await?;
    assert!(dead);
    Ok(())
}
