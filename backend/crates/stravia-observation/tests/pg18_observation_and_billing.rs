use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use futures::future::try_join_all;
use std::{num::NonZeroU32, time::Duration};
use stravia_db::LeaderRunOutcome;
use stravia_db::{CE_DAILY_DETACH_ORDER, DbPool, test_harness::TemplateDb};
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
use stravia_runtime_contract::replica_lease::{
    ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
};
use tokio::time::timeout;

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn event_sequence_increases_across_pool_connections() -> Result<()> {
    let template = TemplateDb::shared(&[]).await?;
    let db = template.clone_isolated().await?;
    let pool = db.pool().primary();
    let mut a = pool.acquire().await?;
    let mut b = pool.acquire().await?;
    let next = "SELECT nextval(pg_get_serial_sequence('observation_events','sequence'))";
    let first: i64 = sqlx::query_scalar(next).fetch_one(&mut *a).await?;
    let second: i64 = sqlx::query_scalar(next).fetch_one(&mut *b).await?;
    let third: i64 = sqlx::query_scalar(next).fetch_one(&mut *a).await?;
    assert!(
        first < second && second < third,
        "{first}, {second}, {third}"
    );
    drop((a, b));
    db.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn route_rollup_preserves_display_name_across_batches() -> Result<()> {
    let db = TemplateDb::shared(&[]).await?.clone_isolated().await?;
    let pool = db.pool().primary();
    let worker = StatsRollupWorker::new(db.pool().clone());
    let bucket = Utc::now();
    for (id, name, expected) in [
        ("1", None, "z-route"),
        ("2", Some("Alpha"), "Alpha"),
        ("3", Some(""), "Alpha"),
        ("4", Some("Bravo"), "Bravo"),
    ] {
        sqlx::query("INSERT INTO stats_rollup_outbox(source_kind,source_id,bucket_start,payload)
            VALUES (3,$1,$2,jsonb_build_object('charged_at',$2::timestamptz,'backend_kind','provider',
                'provider_id','p','upstream_model','up','route_id','z-route','model_display_name',$3::text))")
            .bind(id).bind(bucket).bind(name).execute(pool).await?;
        assert_eq!(worker.fold_once().await?, 1);
        let labels: Vec<String> = sqlx::query_scalar(
            "SELECT label FROM model_rollups_15m WHERE filter_scope='provider' ORDER BY model_kind",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(labels, [expected, "up"]);
    }
    db.cleanup().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn failed_attempts_do_not_contribute_partial_tokens() -> Result<()> {
    let template = TemplateDb::shared(&[]).await?;
    let db = template.clone_isolated().await?;
    let pool = db.pool().primary();
    sqlx::query("INSERT INTO stats_rollup_outbox (source_kind,source_id,bucket_start,payload)
        SELECT 3,id,now(),jsonb_build_object('charged_at',now(),'status',status,'error_source',source,
            'backend_kind','provider','provider_id','p','upstream_model','m','route_id','r',
            'api_key_id','key','project_id','project','input_tokens',11,'output_tokens',5,
            'cache_read_tokens',3,'cache_write_tokens',2)
        FROM (VALUES ('a','failed','upstream'),('b','failed','platform'),('c','interrupted',NULL)) t(id,status,source)")
        .execute(pool).await?;
    assert_eq!(
        StatsRollupWorker::new(db.pool().clone())
            .fold_once()
            .await?,
        3
    );
    let usage: (i64, i64, i64) = sqlx::query_as(
        "SELECT upstream_request_count,
        input_tokens_sum+output_tokens_sum+cache_read_tokens_sum+cache_write_tokens_sum,
        input_tokens_known+output_tokens_known+cache_read_tokens_known+cache_write_tokens_known
        FROM usage_rollups_15m WHERE scope='global'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(usage, (1, 0, 0));
    let models: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT filter_scope,model_kind,request_count,
        input_tokens_sum+output_tokens_sum+cache_read_tokens_sum+cache_write_tokens_sum,
        input_tokens_known+output_tokens_known+cache_read_tokens_known+cache_write_tokens_known
        FROM model_rollups_15m ORDER BY filter_scope,model_kind",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        models,
        vec![
            ("api_key".into(), "upstream".into(), 1, 0, 0),
            ("project".into(), "upstream".into(), 1, 0, 0),
            ("provider".into(), "route".into(), 1, 0, 0),
            ("provider".into(), "upstream".into(), 1, 0, 0),
        ]
    );
    db.cleanup().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_observation_and_billing() -> Result<()> {
    let template = TemplateDb::shared(&[]).await?;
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
    billing_edges(&single, pool, midnight).await?;
    single.close().await;
    let leader = pool.replica_lease(ReplicaLeaseRegistration::new("a", ReplicaRole::Gateway));
    let follower = pool.replica_lease(ReplicaLeaseRegistration::new("b", ReplicaRole::Gateway));
    leader.acquire().await?;
    follower.acquire().await?;
    let days = NonZeroU32::new(1).unwrap();
    let today = now + TimeDelta::days(1);
    assert_eq!(
        retention::maintain(pool, &follower, today, days).await?,
        LeaderRunOutcome::SkippedNotLeader {
            leader_id: Some("a".into())
        }
    );
    let LeaderRunOutcome::Executed(report) =
        retention::maintain(pool, &leader, today, days).await?
    else {
        anyhow::bail!("maintenance leader skipped")
    };
    for day in [today, today + TimeDelta::days(1)] {
        for table in CE_DAILY_DETACH_ORDER {
            assert!(sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM pg_inherits WHERE inhparent=to_regclass($1) AND inhrelid=to_regclass($2))").bind(table).bind(format!("{table}_p{}",day.format("%Y%m%d"))).fetch_one(pool.primary()).await?);
        }
    }
    let suffix = (midnight - TimeDelta::days(1)).format("%Y%m%d");
    let expected: Vec<_> = CE_DAILY_DETACH_ORDER
        .iter()
        .map(|name| format!("{name}_p{suffix}"))
        .collect();
    assert_eq!(report.detached_partitions, expected);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS (SELECT FROM observation_tail_source_index WHERE run_id='r')"
        )
        .fetch_one(pool.primary())
        .await?
    );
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
        1092 + 9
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
    let encoded = storage_codec::encode(raw.as_slice().into())?;
    let oversized = vec![0; 8 * 1024 * 1024 + 15];
    let compressed = storage_codec::encode(oversized.as_slice().into())?;
    let mut damaged = encoded.clone();
    damaged[0] ^= 1;
    let corrupt = storage_codec::decode(&damaged).unwrap_err().to_string();
    for (payload, reason) in [
        (Payload::Encoded(b"encoded"), "truncated storage payload"),
        (Payload::Encoded(&damaged), corrupt.as_str()),
        (Payload::Plain(&oversized), "event payload too large"),
        (Payload::Encoded(&compressed), "event payload too large"),
        (Payload::Encoded(&oversized), "event payload too large"),
    ] {
        let err = tx
            .append(
                Source::Run(&run),
                Event {
                    occurred_at: end,
                    kind: "event",
                    attrs: Some(payload),
                    item: None,
                    contents: &[],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), reason);
    }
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
                    envelope: Some(Payload::Encoded(&encoded)),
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
    let error = tx
        .append(
            Source::Rejection(&rejection),
            Event {
                occurred_at: end,
                kind: "rejected",
                attrs: None,
                item: None,
                contents: &[Content { id: 1, tool: None }],
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "rejection events cannot reference contents"
    );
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
    tx.finish(&run, "t", "completed", midnight, 0).await?;
    tx.commit().await?;
    let key = Interaction::load(pool, start.date_naive(), "i").await?;
    assert_eq!(key.partition_day(), start.date_naive());
    assert!(sqlx::query_scalar::<_,bool>("SELECT interaction_id='i' AND principal='p' AND project_id IS NULL AND last_unit_hash='hash' AND expires_at=$2
        FROM observation_tail_source_index WHERE partition_day=$1 AND run_id='r'")
        .bind(key.partition_day()).bind(end).fetch_one(pool.primary()).await?);
    let (attrs, envelope, at): (Vec<u8>, Vec<u8>, DateTime<Utc>) = sqlx::query_as(
        "SELECT e.attrs,e.envelope,i.last_active_at FROM interaction_observations i
        JOIN observation_events e ON (i.partition_day,i.id)=(e.partition_day,e.interaction_id)
        WHERE e.content_ids IS NOT NULL AND i.partition_day=$1 AND e.sequence=$2",
    )
    .bind(key.partition_day())
    .bind(sequence)
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(at, end);
    assert_eq!(storage_codec::decode(&attrs)?.as_ref(), raw);
    assert_eq!(storage_codec::decode(&envelope)?.as_ref(), raw);
    assert_eq!(CE_DAILY_DETACH_ORDER.len(), 11);
    for table in CE_DAILY_DETACH_ORDER {
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE partition_day=$1"
        )))
        .bind(key.partition_day())
        .fetch_one(pool.primary())
        .await?;
        assert_eq!(
            count,
            match *table {
                "observation_events" | "observation_ephemeral_refs" => 2,
                _ => 1,
            },
            "{table}"
        );
    }
    // xmin 是集群水位，其他库尚未提交的写入也会阻挡本库已提交的事件。
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !sqlx::query_scalar::<_, bool>("SELECT commit_xid < pg_snapshot_xmin(pg_current_snapshot()) FROM observation_events WHERE sequence=$1")
            .bind(sequence).fetch_one(pool.primary()).await? {
            tokio::task::yield_now().await;
        }
        Ok::<_, sqlx::Error>(())
    }).await??;
    let watermarks:(i64,i64,DateTime<Utc>,bool)=sqlx::query_as("SELECT i.last_event_sequence,r.last_event_sequence,r.last_active_at,h.last_commit_xid=e.commit_xid AND h.last_commit_xid < pg_snapshot_xmin(pg_current_snapshot()) FROM interaction_observations i CROSS JOIN inference_run_observations r CROSS JOIN history_search_interactions h CROSS JOIN observation_events e WHERE e.sequence=$1").bind(sequence).fetch_one(pool.primary()).await?;
    assert_eq!(watermarks, (sequence, sequence, end, true));
    let mut tx = ObservationTx::begin(pool).await?;
    for ordinal in 1..=16 {
        let text = (0..6000)
            .map(|n| format!("w{ordinal:02}{n:05} "))
            .collect::<String>();
        tx.index_segment(
            &run,
            sequence,
            Segment {
                ordinal,
                weight: 1,
                byte_start: 0,
                byte_end: text.len() as i64,
                text: &text,
            },
        )
        .await?;
    }
    tx.commit().await?;
    assert!(sqlx::query_scalar::<_,bool>("SELECT truncated AND segment_count=17 AND last_commit_xid > (SELECT commit_xid FROM observation_events WHERE sequence=$1) AND merged_tokens @@ plainto_tsquery('simple','abc') FROM history_search_interactions").bind(sequence).fetch_one(pool.primary()).await?);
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
        cache_read_tokens: Some(0),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn shared_project_and_key_reconcile_exactly() -> Result<()> {
    let db = TemplateDb::shared(&[]).await?.clone_isolated().await?;
    let pool = db.pool();
    let now = Utc::now();
    let settled = try_join_all((0..100).map(|i| async move {
        let mut item = usage(now, i);
        item.api_key_id = Some("shared-key".into());
        item.project_id = Some("shared-project".into());
        if i % 2 == 0 {
            item.amounts.billing = Some(BillingOutcome::Charged(Amount {
                custom_nanos: None,
                usd_nanos: 2,
            }));
        }
        settle(pool, &[item]).await
    }))
    .await?;
    assert_eq!(settled, vec![1; 100]);
    let sums: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT attempt_id), sum(billing_custom_nanos)::bigint,
        sum(billing_usd_unconverted_nanos)::bigint FROM billing_entries",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(sums, (100, 350, 100));
    let ledgers: Vec<(i64, i64)> =
        sqlx::query_as("SELECT spent_custom_nanos, spent_usd_unconverted_nanos FROM spend_ledgers")
            .fetch_all(pool.primary())
            .await?;
    assert_eq!(ledgers, vec![(sums.1, sums.2); 3]);
    db.cleanup().await?;
    Ok(())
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
    assert_eq!(
        settle(pool, &[invalid]).await.unwrap_err().to_string(),
        "invalid settlement identifier"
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
    // 四批真实计费事件；独立 ID 段避免占用 billing_edges 的 400..=408。
    for i in 2000..3024 {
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
    timeout(Duration::from_secs(5), b.enqueue(usage(now, 1089)).await?)
        .await??
        .unwrap();
    assert!(before.elapsed() >= Duration::from_millis(100));
    let last = b.enqueue(usage(now, 1090)).await?;
    let stats = b.shutdown().await?;
    assert_eq!((stats.inserted, stats.failed), (1026, 0));
    last.await?.unwrap();
    Ok(())
}

async fn billing_edges(single: &DbPool, pool: &DbPool, midnight: DateTime<Utc>) -> Result<()> {
    let bucket = midnight + TimeDelta::hours(2);
    let at = bucket + TimeDelta::minutes(14);
    let make = |i| {
        let mut u = usage(at, i);
        u.backend = billing::Backend::Worker {
            worker_id: "worker".into(),
        };
        u.api_key_id = Some("personal".into());
        u.project_id = Some("org".into());
        u.owner_user_id = Some("other".into());
        u.route_id = "other-route".into();
        u.cache_read_tokens = Some(2);
        u.amounts.cost = Some(Amount {
            usd_nanos: 4,
            custom_nanos: Some(11),
        });
        u
    };
    let mut invalid = make(400);
    invalid.amounts.billing = None;
    invalid.run_id = " ".into();
    assert_eq!(
        settle(single, &[invalid]).await.unwrap_err().to_string(),
        "invalid settlement identifier"
    );
    for (usd_nanos, custom_nanos) in [(-1, Some(0)), (0, Some(-1))] {
        let mut invalid = make(400);
        invalid.amounts.cost = Some(Amount {
            usd_nanos,
            custom_nanos,
        });
        assert_eq!(
            settle(single, &[invalid]).await.unwrap_err().to_string(),
            "negative cost"
        );
    }
    sqlx::query(r#"INSERT INTO spend_ledgers(owner_kind,owner_id,spent_custom_nanos,next_reset_at,reset_policy) VALUES
        (1,'personal',100,now()-interval '40 days',NULL),(2,'org',100,now()-interval '40 days','{"type":"monthly","day":1,"time":"00:00","timezone":"Asia/Shanghai"}')"#).execute(single.primary()).await?;
    let mut overflow = make(400);
    overflow.amounts.billing = Some(BillingOutcome::Charged(Amount {
        usd_nanos: 1,
        custom_nanos: Some(i64::MAX),
    }));
    assert_eq!(
        settle(single, &[overflow, make(401)])
            .await
            .unwrap_err()
            .to_string(),
        "custom charge overflow"
    );
    let mut usd = make(400);
    let amount = Amount {
        usd_nanos: 5,
        custom_nanos: None,
    };
    usd.amounts.cost = Some(amount);
    usd.amounts.billing = Some(BillingOutcome::Charged(amount));
    let mut subscription = make(401);
    subscription.amounts.cost_basis = CostBasis::Subscription;
    subscription.amounts.billing = Some(BillingOutcome::Unknown);
    let mut untracked = make(402);
    untracked.amounts.cost_basis = CostBasis::Untracked;
    untracked.amounts.billing = None;
    let mut unknown = make(403);
    unknown.amounts.cost = None;
    assert_eq!(
        settle(
            single,
            &[
                usd.clone(),
                usd,
                subscription,
                untracked,
                unknown,
                make(404)
            ]
        )
        .await?,
        5
    );
    let worker = StatsRollupWorker::new(single.clone());
    assert_eq!(worker.fold_once().await?, 5);
    sqlx::query("ALTER TABLE billing_entries ADD CONSTRAINT poison CHECK(attempt_id <> 'a406')")
        .execute(single.primary())
        .await?;
    let b = AttemptUsageBatcher::start(single.clone());
    let mut invalid = make(406);
    invalid.amounts.billing = Some(BillingOutcome::Unknown);
    invalid.api_key_id = Some(" ".into());
    assert_eq!(
        b.enqueue(invalid).await.unwrap_err().to_string(),
        "invalid settlement identifier"
    );
    let good = b.enqueue(make(405)).await?;
    let bad = b.enqueue(make(406)).await?;
    let other = b.enqueue(make(407)).await?;
    good.await?.unwrap();
    let err = bad.await?.unwrap_err();
    assert_eq!(
        err.downcast_ref::<sqlx::Error>()
            .unwrap()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23514")
    );
    other.await?.unwrap();
    sqlx::query("ALTER TABLE billing_entries DROP CONSTRAINT poison")
        .execute(single.primary())
        .await?;
    b.enqueue(make(406)).await?.await?.unwrap();
    let stats = b.shutdown().await?;
    assert_eq!((stats.inserted, stats.failed), (3, 1));
    let left = [make(407), make(408)];
    let right = [make(408), make(407)];
    let (x, y) = tokio::try_join!(settle(pool, &left), settle(pool, &right))?;
    assert_eq!(x + y, 1);
    assert_eq!(worker.fold_once().await?, 4);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW TIME ZONE")
            .fetch_one(single.primary())
            .await?,
        "Asia/Shanghai"
    );
    let spend:Vec<(i64,i64,bool)>=sqlx::query_as("SELECT spent_custom_nanos,spent_usd_unconverted_nanos,next_reset_at>now() FROM spend_ledgers WHERE owner_id IN ('personal','org') ORDER BY owner_kind").fetch_all(single.primary()).await?;
    assert_eq!(spend, [(142, 5, false), (42, 5, true)]);
    let rows:Vec<(String,String,bool)>=sqlx::query_as("SELECT scope,identity,owner_user_id IS NOT DISTINCT FROM 'other' FROM usage_rollups_15m WHERE bucket_start=$1 AND (scope,identity) IN (('api_key','personal'),('model','other-route'),('worker','worker'),('project','org'),('project_api_key:org','personal')) AND payg_cost_custom_nanos=55 AND payg_cost_usd_unconverted_nanos=5 AND payg_cost_known_count=6 AND payg_cost_unknown_count=1 AND cost_custom_nanos=66 AND cost_known_count=7 AND cost_unknown_count=1 AND billing_custom_nanos=42 AND billing_usd_unconverted_nanos=5 AND billing_charged_count=7 AND billing_unknown_count=1 AND total_tokens=54").bind(bucket).fetch_all(single.primary()).await?;
    assert_eq!(rows.len(), 5);
    for (scope, _, owned) in rows {
        assert_eq!(owned, scope == "api_key");
    }
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM model_rollups_15m WHERE bucket_start=$1 AND (filter_scope,filter_id) IN (('worker','worker'),('project','org'),('api_key','personal')) AND (model_kind,provider_id,model_key) IN (('upstream','worker','model'),('route','','other-route')) AND request_count=CASE WHEN model_kind='route' AND filter_scope<>'worker' THEN 0 ELSE 9 END AND input_tokens_sum=9 AND output_tokens_sum=45").bind(bucket).fetch_one(single.primary()).await?,6);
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
    assert_eq!(x + y, 1090);
    assert!(x > 0 && y > 0);
    assert!(x <= 1024 && y <= 1024);
    blocker.rollback().await?;
    assert_eq!(a.fold_once().await?, 1);
    assert_eq!(b.fold_once().await?, 0);
    let expected = 1091 * 7;
    let ledger:Vec<i64>=sqlx::query_scalar("SELECT sum(spent_custom_nanos)::bigint FROM spend_ledgers GROUP BY owner_kind ORDER BY owner_kind").fetch_all(pool.primary()).await?;
    assert_eq!(ledger, [expected; 3]);
    let charged: i64 =
        sqlx::query_scalar("SELECT sum(billing_custom_nanos)::bigint FROM billing_entries")
            .fetch_one(pool.primary())
            .await?;
    assert_eq!(charged, expected);
    let bucket = DateTime::from_timestamp_secs(now.timestamp().div_euclid(900) * 900).unwrap();
    let totals:(i64,i64,i64)=sqlx::query_as("SELECT sum(billing_custom_nanos)::bigint,sum(upstream_request_count)::bigint,sum(total_tokens)::bigint FROM usage_rollups_15m WHERE bucket_start=$1 AND owner_user_id='operator'").bind(bucket).fetch_one(pool.primary()).await?;
    assert_eq!(totals, (expected, 1091, 1091 * 8));
    for (scope, identity) in [("global", ""), ("provider", "provider")] {
        let marginal:(i64,i64,i64,i64,bool)=sqlx::query_as("SELECT billing_custom_nanos,upstream_request_count,total_tokens,payg_cost_unknown_count,owner_user_id IS NULL FROM usage_rollups_15m WHERE scope=$1 AND identity=$2 AND bucket_start=$3").bind(scope).bind(identity).bind(bucket).fetch_one(pool.primary()).await?;
        assert_eq!(marginal, (expected, 1091, 1091 * 8, 1091, true));
    }
    // DDL 中模型表只有请求数与 token，不把金额伪装成 token。
    let model:(i64,i64)=sqlx::query_as("SELECT sum(request_count)::bigint,sum(input_tokens_sum+output_tokens_sum)::bigint FROM model_rollups_15m WHERE bucket_start=$1 AND filter_scope IN ('provider','worker') AND model_kind='upstream'").bind(bucket).fetch_one(pool.primary()).await?;
    assert_eq!(model, (totals.1, totals.2));
    sqlx::query("INSERT INTO stats_rollup_outbox (source_kind,source_id,bucket_start,payload) VALUES(3,'bad',now(),'{\"input_tokens\":\"bad\"}')").execute(pool.primary()).await?;
    assert_eq!(settle(pool, &[usage(now, 1091)]).await?, 1);
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move { b.run(rx).await });
    shutdown.send(true)?;
    timeout(Duration::from_secs(5), worker).await???;
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT upstream_request_count FROM usage_rollups_15m WHERE scope='global' AND identity='' ").fetch_one(pool.primary()).await?,1092);
    assert_eq!(a.fold_once().await?, 0);
    let code: String = sqlx::query_scalar(
        "SELECT payload->>'_sqlstate' FROM stats_rollup_outbox WHERE source_id='bad'",
    )
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(code, "22P02");
    // 在测试库中推进重试期限，不依赖墙钟等待；死信保留原始数据并停止自动消费。
    for _ in 1..5 {
        sqlx::query("UPDATE stats_rollup_outbox SET retry_at=NULL WHERE source_id='bad'")
            .execute(pool.primary())
            .await?;
        assert_eq!(a.fold_once().await?, 1);
    }
    let dead: bool = sqlx::query_scalar("SELECT dead AND retry_at IS NOT NULL AND payload @> '{\"_tries\":5,\"input_tokens\":\"bad\"}' FROM stats_rollup_outbox WHERE source_id='bad'").fetch_one(pool.primary()).await?;
    assert!(dead);
    Ok(())
}
