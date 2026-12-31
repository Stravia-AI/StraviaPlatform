use super::*;
use crate::pg18::billing::settle_in_tx;
use crate::{
    billing::{Amount, AttemptAmounts, BillingOutcome, CostBasis},
    pg18::{
        billing::Backend,
        observations::{self, ObservationTx},
    },
};
use chrono::Utc;
use std::sync::Arc;
use tokio::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn local_set_sync_confirmation() -> Result<()> {
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = PgPool::from_native(db.pool().primary().clone());
    let worker = BillingSettler::start(&pool);
    tokio::task::LocalSet::new()
        .run_until(async { worker.submit_sync(charge("sync".into())) })
        .await?;
    worker.shutdown().await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM billing_entries WHERE attempt_id='sync'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 1);
    db.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn full_queue_yields_and_shutdown_rejects_new_work() -> Result<()> {
    let (sender, receiver) = async_channel::bounded(1);
    let worker = BillingSettler {
        sender: Mutex::new(Some(sender)),
        worker: tokio::sync::Mutex::new(None),
    };
    let first = worker.submit_async(charge("first".into())).await?;
    let mut next = Box::pin(worker.submit_async(charge("next".into())));
    assert!(futures::poll!(&mut next).is_pending());
    let (usage, (_, receipt)) = receiver.recv().await?;
    assert_eq!(usage.attempt_id, "first");
    assert!(receipt.deliver(Ok(())));
    first.await?.unwrap();
    let second = next.await?;
    let (usage, (_, receipt)) = receiver.recv().await?;
    assert_eq!(usage.attempt_id, "next");
    assert!(receipt.deliver(Ok(())));
    second.await?.unwrap();
    worker.shutdown().await?;
    assert!(worker.submit_async(charge("late".into())).await.is_err());
    Ok(())
}

fn charge(id: String) -> Settlement {
    Settlement {
        usage: AttemptUsage {
            charged_at: chrono::DateTime::from_timestamp_millis(Utc::now().timestamp_millis())
                .unwrap(),
            attempt_id: id,
            interaction_id: "i".into(),
            run_id: "run".into(),
            api_key_id: Some("key".into()),
            project_id: Some("project".into()),
            owner_user_id: Some("owner".into()),
            backend: Backend::Provider {
                provider_id: "provider".into(),
            },
            route_id: "route".into(),
            upstream_model: "model".into(),
            input_tokens: Some(1024),
            output_tokens: Some(256),
            cache_read_tokens: Some(128),
            cache_write_tokens: Some(0),
            amounts: AttemptAmounts {
                cost_basis: CostBasis::Usage,
                cost: None,
                billing: Some(BillingOutcome::Charged(Amount {
                    usd_nanos: 5,
                    custom_nanos: Some(7),
                })),
            },
        },
        observation: serde_json::json!({"status":"completed","duration_ms":8885,"first_token_ms":5543,"route_purpose":"inference","backend_name":"provider","model_display_name":"model","reasoning_tokens":32}),
    }
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_billing_recovery_before_concurrent_replay() -> Result<()> {
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = PgPool::from_native(db.pool().primary().clone());
    let dir = tempfile::tempdir()?;
    let entry = charge("attempt".into());
    let now = entry.usage.charged_at;
    let mut tx = ObservationTx::begin(db.pool()).await?;
    let interaction = tx
        .interaction("i", "p", "root", "run", "route", now)
        .await?;
    let run = tx
        .run(&interaction, "run", "http", "route", now, false)
        .await?;
    tx.turn(&run, "turn", "route", now, 1).await?;
    tx.attempt(
        &run,
        observations::Attempt {
            id: "attempt",
            turn: "turn",
            target: "target",
            backend: observations::Backend::Provider {
                id: "provider",
                name: "provider",
            },
            model: "model",
            protocol: "responses",
            started_at: now,
            finished_at: None,
            status: "running",
            sequence: 1,
        },
    )
    .await?;
    tx.commit().await?;
    // 与在线计价请求一致：开始时已冻结成本基准，但尚未收到结算事实。
    sqlx::query("UPDATE target_attempt_observations SET cost_basis='usage' WHERE id='attempt'")
        .execute(&pool)
        .await?;
    // 强制最坏顺序：先恢复，再提交完全相同的 (charged_at,attempt_id)。
    let observation = crate::interaction_observation::InteractionObservation::new(
        None,
        Some(pool.clone()),
        dir.path().into(),
        crate::history_retention::HistoryRetention::new(1),
        false,
        crate::test_db::noop_generations(),
    )
    .await;
    observation.shutdown().await;
    let recovered: bool = sqlx::query_scalar(
        "SELECT status='interrupted' AND cost_basis='usage' AND error_code='process_restarted'
            AND NOT EXISTS (SELECT FROM billing_entries)
            AND NOT EXISTS (SELECT FROM stats_rollup_outbox WHERE source_kind=3)
         FROM target_attempt_observations WHERE id='attempt'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(recovered);
    let workers: Vec<_> = (0..2)
        .map(|_| Arc::new(BillingSettler::start(&pool)))
        .collect();
    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..16 {
        let worker = workers[i % 2].clone();
        let entry = entry.clone();
        jobs.spawn(async move {
            worker
                .submit_async(entry)
                .await
                .unwrap()
                .await
                .unwrap()
                .unwrap()
        });
    }
    jobs.join_all().await;
    for worker in workers {
        worker.shutdown().await?;
    }
    let totals:(i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM billing_entries WHERE billing_state='charged' AND billing_custom_nanos=7),(SELECT count(*) FROM spend_ledgers WHERE spent_custom_nanos=7),(SELECT count(*) FROM stats_rollup_outbox WHERE source_kind=3)").fetch_one(&pool).await?;
    assert_eq!(totals, (1, 3, 1));

    // 客户端断开只取消回执；一次真实的数据库拒绝必须返回失败，且整个事务回滚。
    let worker = BillingSettler::start(&pool);
    drop(worker.submit_async(charge("disconnected".into())).await?);
    worker.shutdown().await?;
    sqlx::query("ALTER TABLE stats_rollup_outbox ADD CONSTRAINT fail_charge CHECK (source_id <> 'rejected')").execute(&pool).await?;
    let worker = BillingSettler::start(&pool);
    assert!(
        worker
            .submit_async(charge("rejected".into()))
            .await?
            .await?
            .is_err()
    );
    worker.shutdown().await?;
    // 先锁住写表，确保错误回执在接收者离开后才产生。未交付的失败仍须报告。
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE stats_rollup_outbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let worker = BillingSettler::start(&pool);
    drop(worker.submit_async(charge("rejected".into())).await?);
    lock.commit().await?;
    assert!(worker.shutdown().await.is_err());
    let after:(i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM billing_entries),(SELECT count(*) FROM spend_ledgers WHERE spent_custom_nanos=14),(SELECT count(*) FROM stats_rollup_outbox WHERE source_kind=3)").fetch_one(&pool).await?;
    assert_eq!(after, (2, 3, 2));
    db.cleanup().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "manual PG18 durable settlement throughput benchmark; seeds one million rows"]
async fn pg18_group_commit_curve() -> Result<()> {
    use futures::StreamExt;
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = PgPool::from_native(db.pool().primary().clone());
    let worker = BillingSettler::start(&pool);
    // 与隔离库池的实际容量一致；显式背压而非让 c=128 竞争 8 条连接直至 PoolTimedOut。
    // 排队时间必须计入逐笔延迟和吞吐。
    let slots =
        tokio::sync::Semaphore::new(pool.migration_pool().options().get_max_connections() as usize);
    let mut previous = 0_i32;
    let mut total = 0_i64;
    for history in [0_i32, 150_000, 1_000_000] {
        if history > previous {
            sqlx::query("INSERT INTO billing_entries(charged_at,attempt_id,interaction_id,run_id,api_key_id,project_id,owner_user_id,backend_kind,provider_id,route_id,upstream_model,billing_state,billing_custom_nanos) SELECT now()-n*interval '1 millisecond','hist-'||n,'i-'||n,'run-'||n,'key','project','owner','provider','provider','route','model','charged',7 FROM generate_series($1::int,$2::int) n").bind(previous+1).bind(history).execute(&pool).await?;
            sqlx::query("ANALYZE billing_entries")
                .execute(&pool)
                .await?;
            previous = history;
        }
        for concurrency in [32, 64, 128] {
            for grouped in [false, true] {
                let start = Instant::now();
                let mut latencies = futures::stream::iter(0..256)
                    .map(|i| {
                        let entry = charge(format!("test-{}", total + i));
                        let pool = &pool;
                        let worker = &worker;
                        let slots = &slots;
                        async move {
                            let at = Instant::now();
                            if grouped {
                                worker
                                    .submit_async(entry)
                                    .await
                                    .unwrap()
                                    .await
                                    .unwrap()
                                    .unwrap();
                            } else {
                                let _slot = slots.acquire().await.unwrap();
                                let mut tx = pool.begin().await.unwrap();
                                assert_eq!(
                                    settle_in_tx(
                                        &mut *tx,
                                        &[entry.usage],
                                        Some(vec![Json(entry.observation)])
                                    )
                                    .await
                                    .unwrap(),
                                    1
                                );
                                tx.commit().await.unwrap();
                            }
                            at.elapsed().as_secs_f64() * 1000.
                        }
                    })
                    .buffer_unordered(concurrency)
                    .collect::<Vec<_>>()
                    .await;
                let rate = latencies.len() as f64 / start.elapsed().as_secs_f64();
                latencies.sort_by(f64::total_cmp);
                eprintln!(
                    "history={history} c={concurrency} grouped={grouped} n={} tps={rate:.2} p50={:.3} p95={:.3} p99={:.3}",
                    latencies.len(),
                    latencies[127],
                    latencies[243],
                    latencies[253]
                );
                total += 256;
            }
        }
        let facts:(i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM billing_entries WHERE attempt_id LIKE 'test-%'),(SELECT count(*) FROM spend_ledgers WHERE spent_custom_nanos=$1),(SELECT count(*) FROM stats_rollup_outbox WHERE source_kind=3)").bind(total*7).fetch_one(&pool).await?;
        assert_eq!(facts, (total, 3, total));
    }
    worker.shutdown().await?;
    db.cleanup().await?;
    Ok(())
}
