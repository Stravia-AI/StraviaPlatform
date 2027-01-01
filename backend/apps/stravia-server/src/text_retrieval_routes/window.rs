//! 实例额度只从管理 HTTP 入口观测，任务派发及快切从回环 Worker 核对。
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI64, Ordering},
};
use stravia_core::instance_window::{
    PinnedWindowPolicy, WindowError, WindowPolicyProvider, WindowPolicyTx,
};
use stravia_core::rpm::runtime::TextAdmissionPoint;
use tokio::sync::oneshot;

// 只替换宿主授权。用传给宿主的账本时刻核对 Retry-After，不依赖测试机调度或墙钟。
#[derive(Default)]
struct Entitlement {
    paid: AtomicBool,
    at_ms: AtomicI64,
}

type AdmissionGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Default)]
struct AdmissionPolicy {
    gate: Arc<std::sync::Mutex<Option<AdmissionGate>>>,
}

impl AdmissionPolicy {
    fn pause_next(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, inside) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        assert!(self.gate.lock().unwrap().replace((entered, wait)).is_none());
        (inside, release)
    }
}

#[async_trait::async_trait]
impl stravia_core::GatewayExtension for AdmissionPolicy {
    async fn install(
        &self,
        _: &Gateway,
        extensions: &mut stravia_core::GatewayExtensions,
    ) -> anyhow::Result<()> {
        extensions.window_policy_provider = Some(Arc::new(self.clone()));
        Ok(())
    }
}

#[async_trait::async_trait]
impl WindowPolicyProvider for AdmissionPolicy {
    async fn pin_policy_tx(
        &self,
        _: WindowPolicyTx<'_>,
        _: &str,
    ) -> Result<PinnedWindowPolicy, WindowError> {
        let gate = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            // 已持有实例锁，尚未计数。异步挂起让取消能销毁事务，不与 COMMIT 竞争。
            entered.send(()).unwrap();
            release.await.unwrap();
        }
        Ok(Box::new(|_| true))
    }
}

impl crate::CapabilityProvider for Entitlement {
    fn capabilities(&self) -> crate::CapabilitiesSnapshot {
        crate::CeCapabilityProvider.capabilities()
    }

    fn instance_window_applies(&self, _: &str, at_ms: i64) -> bool {
        self.at_ms.store(at_ms, Ordering::Relaxed);
        !self.paid.load(Ordering::Relaxed)
    }
}

const EMBED: &str = "/v1/embeddings";
const RANK: &str = "/v1/rerank";

impl Platform {
    // 仅在独立测试库布置边界和注入故障，不绕过 HTTP 读取或断言计数。
    pub(super) async fn fixture(&self, sql: &'static str) -> anyhow::Result<()> {
        if let Some(pool) = self.gateway.sqlite_pool() {
            let mut tx = pool.begin_write().await?;
            sqlx::raw_sql(sql).execute(&mut *tx).await?;
            tx.commit().await?;
        } else {
            sqlx::raw_sql(sql)
                .execute(self.gateway.postgres_pool().unwrap())
                .await?;
        }
        Ok(())
    }

    fn send_text(&self, path: &str, key: &str) -> reqwest::RequestBuilder {
        let body = match path {
            EMBED => json!({"model":"Dense","input":"test"}),
            RANK => json!({"model":"Rank","query":"q","documents":["test"]}),
            _ => unreachable!(),
        };
        self.client
            .post(self.url(path))
            .bearer_auth(key)
            .json(&body)
    }

    async fn admin_data(&self, path: &str) -> anyhow::Result<Value> {
        let mut value = self
            .client
            .get(self.url(path))
            .bearer_auth(&self.admin)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        Ok(value["data"].take())
    }

    async fn rpm(&self, worker: &Worker, model: &str, limit: i32) -> anyhow::Result<()> {
        let config = json!({"preferred_wait_ms":0,"total_wait_ms":0,"destinations":[{
            "provider_id":"","worker_id":worker.id,"worker_engine_id":ENGINE_ID_LLAMA_CPP,"model":model,"rpm_limit":limit
        }]});
        self.set_rpm(&config).await
    }

    async fn set_rpm(&self, config: &Value) -> anyhow::Result<()> {
        let previous = self.admin_data("/api/v1/settings/rpm_admission").await?;
        let mut value = config.clone();
        if value.get("queue_capacity").is_none() {
            value["queue_capacity"] = json!(128);
        }
        self.client
            .put(self.url("/api/v1/settings/rpm_admission"))
            .bearer_auth(&self.admin)
            .json(&json!({"revision":previous["revision"],"setting":{"key":"rpm_admission","value":value}}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub(super) async fn availability(&self, terminal: u64, failed: u64) -> anyhow::Result<Value> {
        self.gateway.admin().observation_flush().await?;
        if let Some(pool) = self.gateway.postgres_pool() {
            // v2 的 writer 屏障只保证终态进入 outbox。独立归并事务同时删增量、写统计桶；
            // 隔离库中等终态增量全部提交再读 HTTP，不用预期统计值作等待条件。
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut check = tokio::time::interval(Duration::from_millis(50));
                loop {
                    check.tick().await;
                    let pending: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT FROM stats_rollup_outbox WHERE source_kind=1 AND payload->>'terminal'='true')",
                    )
                    .fetch_one(pool)
                    .await?;
                    if !pending {
                        return Ok::<_, sqlx::Error>(());
                    }
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("terminal observation rollup did not drain"))??;
        }
        let stats = self.admin_data("/api/v1/stats/overview").await?;
        assert_eq!(stats["terminal_request_count"], terminal);
        assert_eq!(stats["failed_request_count"], failed);
        self.admin_data("/api/v1/observations/client-errors").await
    }

    pub(super) async fn window(&self) -> anyhow::Result<Value> {
        Ok(self
            .client
            .get(self.url("/api/v1/instance-window"))
            .bearer_auth(&self.admin)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}

async fn batches(
    app: &Platform,
    worker: &mut Worker,
    key: &str,
    initial: i64,
) -> anyhow::Result<()> {
    let serve = async {
        let first = worker.submit().await?;
        assert_eq!(first.model_id.as_str(), "dense");
        assert_eq!(app.window().await?["total"], initial + 1);
        worker
            .finish(first, failure(TaskErrorCode::SlotBusy))
            .await?;
        let next = worker.submit().await?;
        assert_eq!(next.model_id.as_str(), "replica");
        let items: Vec<_> = (0..100)
            .map(|i| json!({"index":i,"kind":"embedding","embedding":[1,0]}))
            .collect();
        worker
            .finish(next, success(json!({"input_tokens":100,"items":items})))
            .await
    };
    let dense = json!({"model":"Dense","input":vec!["x";100]});
    let (vectors, ()) = tokio::try_join!(
        app.post("/v1/embeddings", key, dense, StatusCode::OK),
        serve
    )?;
    assert_eq!(vectors["data"][99]["index"], 99);
    assert_eq!(app.window().await?["total"], initial + 1);
    let serve = async {
        let task = worker.submit().await?;
        assert_eq!(task.model_id.as_str(), "ranker");
        let items: Vec<_> = (0..50)
            .map(|i| json!({"index":i,"kind":"rerank","relevance_score":i}))
            .collect();
        worker
            .finish(task, success(json!({"input_tokens":100,"items":items})))
            .await
    };
    let rank = json!({"model":"Rank","query":"q","documents":vec!["d";50]});
    let (scores, ()) = tokio::try_join!(app.post("/v1/rerank", key, rank, StatusCode::OK), serve)?;
    assert_eq!(scores["results"][0]["index"], 49);
    assert_eq!(app.window().await?["total"], initial + 2);
    Ok(())
}

async fn rejected_and_cancelled(
    app: &Platform,
    worker: &mut Worker,
    key: &str,
) -> anyhow::Result<()> {
    let limited = app
        .create("/api/v1/api-keys", json!({"name":"limited","rpm_limit":1}))
        .await?;
    let limited = limited["key"].as_str().unwrap();
    app.post(
        EMBED,
        key,
        json!({"model":"Wide","input":vec!["x";MAX_TEXT_BATCH]}),
        StatusCode::BAD_REQUEST,
    )
    .await?;
    let errors = app.availability(2, 0).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "rejected");
    assert_eq!(errors["items"][0]["error"]["code"], "invalid_request_error");
    app.post(
        RANK,
        key,
        json!({"model":"Rank","query":" ","documents":["d"]}),
        StatusCode::BAD_REQUEST,
    )
    .await?;
    assert_eq!(
        app.send_text(EMBED, "bad-key").send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(app.window().await?["total"], 2);

    // 模型分词后拒绝与断连都发生在受理后；客户端再次提交是另一笔。
    let (response, ()) = tokio::try_join!(
        async { anyhow::Ok(app.send_text(RANK, limited).send().await?) },
        async {
            let task = worker.submit().await?;
            worker
                .finish(task, failure(TaskErrorCode::InvalidInput))
                .await
        }
    )?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(app.window().await?["total"], 3);
    let denied = app.send_text(RANK, limited).send().await?;
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "rate_limit_exceeded"
    );
    assert_eq!(app.window().await?["total"], 3);
    let errors = app.availability(3, 1).await?;
    for (code, kind) in [
        (TaskErrorCode::InvalidInput.as_str(), "failed"),
        ("rate_limit_exceeded", "rejected"),
    ] {
        assert!(
            errors["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["error"]["code"] == code && row["type"] == kind)
        );
    }
    for total in [4, 5] {
        let task = tokio::select! {
            task = worker.submit() => task?,
            _ = app.send_text(EMBED, key).send() => anyhow::bail!("request ended before cancellation"),
        };
        assert!(
            matches!(worker.recv().await?, PlatformToWorkerMessage::TaskCancel(cancel)
            if cancel.task_id == task.task_id && cancel.reason == TaskCancelReason::CallerDisconnected)
        );
        worker
            .finish(task, failure(TaskErrorCode::Cancelled))
            .await?;
        assert_eq!(app.window().await?["total"], total);
    }
    Ok(())
}

fn text_result(task: &TaskSubmit) -> anyhow::Result<TaskOutcome> {
    let item = match &task.payload {
        TaskPayload::Embedding(_) => json!({"index":0,"kind":"embedding","embedding":[1,0]}),
        TaskPayload::Rerank(_) => json!({"index":0,"kind":"rerank","relevance_score":1}),
        _ => anyhow::bail!("expected text task"),
    };
    Ok(success(json!({"input_tokens":2,"items":[item]})))
}

async fn serve_one(worker: &mut Worker) -> anyhow::Result<()> {
    let task = worker.submit().await?;
    let outcome = text_result(&task)?;
    worker.finish(task, outcome).await
}

async fn exhausted(response: reqwest::Response, release: i64, at_ms: i64) -> anyhow::Result<()> {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = response.headers()["retry-after"].to_str()?.parse::<i64>()?;
    let remaining = release - at_ms;
    assert!(retry > 0 && (retry - 1) * 1000 < remaining && remaining <= retry * 1000);
    let body = response.json::<Value>().await?;
    assert_eq!(body["error"]["code"], "instance_window_exhausted");
    assert_eq!(body["error"]["earliest_release_at_ms"], release);
    assert_eq!(body["error"]["retry_after_seconds"], retry);
    Ok(())
}

async fn last_slot(
    app: &Platform,
    worker: &mut Worker,
    key: &str,
    policy: &Entitlement,
) -> anyhow::Result<()> {
    let pg = app.gateway.postgres_pool().is_some();
    app.fixture(if pg {
        "DELETE FROM instance_window_counts; INSERT INTO instance_window_counts(instance_id,shard_id,started_at,cumulative) SELECT instance_id,min(shard_id),max(last_clock_at)-interval '3600123 milliseconds',9999 FROM instance_window_shard_state GROUP BY instance_id"
    } else {
        "DELETE FROM instance_window_counts; INSERT INTO instance_window_counts(instance_id,started_at_ms,cumulative) SELECT instance_id,last_at_ms-3600123,9999 FROM instance_window_clock"
    }).await?;
    let before = app.window().await?;
    assert_eq!(before["available"], 1);
    let release = before["earliest_release_at_ms"].as_i64().unwrap();
    let (dense, rank, served) = tokio::join!(
        app.send_text(EMBED, key).send(),
        app.send_text(RANK, key).send(),
        serve_one(worker)
    );
    served?;
    let (dense, rank) = (dense?, rank?);
    let rejected = match (dense.status(), rank.status()) {
        (StatusCode::OK, StatusCode::TOO_MANY_REQUESTS) => rank,
        (StatusCode::TOO_MANY_REQUESTS, StatusCode::OK) => dense,
        pair => anyhow::bail!("last slot: {pair:?}"),
    };
    exhausted(rejected, release, policy.at_ms.load(Ordering::Relaxed)).await?;
    assert_eq!(app.window().await?["total"], 10_000);
    // 单目标 Rank 只剩一次 RPM，满额拒绝后必须仍能派发付费请求。
    app.rpm(worker, "ranker", 1).await?;
    for path in [EMBED, RANK] {
        let response = no_dispatch(app, worker, path, key).await?;
        exhausted(response, release, policy.at_ms.load(Ordering::Relaxed)).await?;
    }
    policy.paid.store(true, Ordering::Relaxed);
    batches(app, worker, key, 10_000).await?;
    let denied = no_dispatch(app, worker, RANK, key).await?;
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    // 1 → 2 仍保留首发的 60s TAT，后续实例故障检查必须独立于先前的目标窗口。
    app.set_rpm(&json!({"preferred_wait_ms":0,"total_wait_ms":0,"destinations":[]}))
        .await?;
    let paid = app.window().await?;
    assert_eq!(paid["total"], 10_002);
    assert!(paid["limit"].is_null());
    policy.paid.store(false, Ordering::Relaxed);
    app.fixture(if pg {
        "UPDATE instance_window_counts SET started_at=timestamptz 'epoch' WHERE cumulative=9999"
    } else {
        "UPDATE instance_window_counts SET started_at_ms=0 WHERE cumulative=9999"
    })
    .await?;
    assert_eq!(app.window().await?["available"], 9997);
    Ok(())
}

async fn no_dispatch(
    app: &Platform,
    worker: &mut Worker,
    path: &str,
    key: &str,
) -> anyhow::Result<reqwest::Response> {
    tokio::select! {
        biased;
        _ = worker.recv() => anyhow::bail!("unexpected dispatch on {path}"),
        reply = app.send_text(path, key).send() => Ok(reply?),
    }
}

async fn unavailable(app: &Platform, worker: &mut Worker, key: &str) -> anyhow::Result<()> {
    for (fault, code, restore) in [
        if app.gateway.postgres_pool().is_some() {
            (
                "UPDATE instance_window_shard_state SET last_clock_at=last_clock_at+interval '1 day'",
                "instance_clock_anomaly",
                "UPDATE instance_window_shard_state SET last_clock_at=last_clock_at-interval '1 day'",
            )
        } else {
            (
                "UPDATE instance_window_clock SET last_at_ms=last_at_ms+86400000",
                "instance_clock_anomaly",
                "UPDATE instance_window_clock SET last_at_ms=last_at_ms-86400000",
            )
        },
        (
            "ALTER TABLE instance_window_counts RENAME TO unavailable_counts",
            "instance_window_unavailable",
            "ALTER TABLE unavailable_counts RENAME TO instance_window_counts",
        ),
    ] {
        app.fixture(fault).await?;
        for path in [EMBED, RANK] {
            let response = no_dispatch(app, worker, path, key).await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(response.headers().get("retry-after").is_none());
            let body = response.json::<Value>().await?;
            assert_eq!(body["error"]["code"], code);
            assert!(body["error"].get("retry_after_seconds").is_none());
            assert!(body["error"].get("earliest_release_at_ms").is_none());
        }
        app.fixture(restore).await?;
        assert_eq!(app.window().await?["total"], 3);
    }
    let (response, served) = tokio::join!(app.send_text(EMBED, key).send(), serve_one(worker));
    served?;
    assert_eq!(response?.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 4);
    Ok(())
}

async fn retry_same_target(app: &Platform, worker: &mut Worker, key: &str) -> anyhow::Result<()> {
    let mut route = worker.route("Retry", "embedding", &["foreign"]);
    route["targets"][0]["target_retry_budget"] = json!(1);
    app.create("/api/v1/models", route).await?;
    app.rpm(worker, "foreign", 2).await?;
    let body = json!({"model":"Retry","input":"again"});
    let serve = async {
        let first = worker.submit().await?;
        assert_eq!(first.model_id.as_str(), "foreign");
        assert_eq!(app.window().await?["total"], 5);
        let id = first.task_id.clone();
        let mut error = TaskError::new(TaskErrorCode::EngineCrashed, "engine stopped");
        error.retry_after_ms = Some(1);
        worker.finish(first, TaskOutcome::Failed { error }).await?;
        let retry = worker.submit().await?;
        assert_ne!(id, retry.task_id);
        assert_eq!(retry.model_id.as_str(), "foreign");
        assert_eq!(app.window().await?["total"], 5);
        worker.finish(retry, success(json!({"input_tokens":1,"items":[{"kind":"embedding","index":0,"embedding":[1,0]}]}))).await
    };
    let (response, ()) =
        tokio::try_join!(app.post(EMBED, key, body.clone(), StatusCode::OK), serve)?;
    assert_eq!(response["data"][0]["embedding"], json!([1.0, 0.0]));
    // 两次实际发送耗尽目标 RPM，但重试和接下来的首派前拒绝均不追加实例计次。
    let denied = app
        .post(EMBED, key, body, StatusCode::TOO_MANY_REQUESTS)
        .await?;
    assert_eq!(denied["error"]["code"], "target_rpm_exceeded");
    assert_eq!(app.window().await?["total"], 5);
    Ok(())
}

async fn exercise(mut config: GatewayConfig) -> anyhow::Result<()> {
    config.test_instance_window_mode = Some("enforce");
    let policy = Arc::new(Entitlement::default());
    let extensions = crate::MountedHttpRoutes::default().with_capability_provider(policy.clone());
    let app = Platform::start_with(config, extensions).await?;
    let mut worker = Worker::connect(&app).await?;
    let mut route = worker.route("Dense", "embedding", &["dense", "replica"]);
    route["billing"] = json!({"mode":"per_call","amount":"0.10","currency":"usd"});
    let dense = app.create("/api/v1/models", route).await?;
    app.create(
        "/api/v1/models",
        worker.route("Rank", "rerank", &["ranker"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"window"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    assert_eq!(app.window().await?["total"], 0);
    batches(&app, &mut worker, key, 0).await?;
    app.create(
        "/api/v1/models",
        worker.route("Wide", "embedding", &["wide"]),
    )
    .await?;
    rejected_and_cancelled(&app, &mut worker, key).await?;
    let project = app
        .create(
            "/api/v1/projects",
            json!({"name":"restricted","allow_all_models":false,"model_ids":[dense["id"]]}),
        )
        .await?;
    let restricted = app
        .create(
            "/api/v1/api-keys",
            json!({"name":"budget","project_id":project["id"],"spend_limit":"0.05"}),
        )
        .await?;
    let restricted = restricted["key"].as_str().unwrap();
    assert_eq!(
        no_dispatch(&app, &mut worker, RANK, restricted)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(app.window().await?["total"], 5);
    let (response, served) = tokio::join!(
        app.send_text(EMBED, restricted).send(),
        serve_one(&mut worker)
    );
    served?;
    assert_eq!(response?.status(), StatusCode::OK);
    app.gateway.admin().observation_flush().await?;
    let denied = no_dispatch(&app, &mut worker, EMBED, restricted).await?;
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "api_key_spend_limit_reached"
    );
    assert_eq!(app.window().await?["total"], 6);
    last_slot(&app, &mut worker, key, &policy).await?;
    unavailable(&app, &mut worker, key).await?;
    retry_same_target(&app, &mut worker, key).await?;
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

async fn competing_targets(app: &Platform) -> anyhow::Result<(Worker, String)> {
    let mut snapshot = hello()?;
    let slot = &mut snapshot.snapshot.capability_slots[0];
    slot.total_slots = 2;
    slot.available_slots = 2;
    let worker = Worker::connect_with(app, snapshot).await?;
    app.create(
        "/api/v1/models",
        worker.route("Dense", "embedding", &["dense"]),
    )
    .await?;
    app.create(
        "/api/v1/models",
        worker.route("Rank", "rerank", &["ranker"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"competition"}))
        .await?;
    Ok((worker, key["key"].as_str().unwrap().to_owned()))
}

// 仅把 PG 行锁用作屏障：首个等待者等待事务，其余等待者可能排在它的元组锁后面。
// 不查询账本数据，发送次数、实例次数和拒绝分类分别取自 WS 和管理 HTTP。
async fn competing_reservations(config: GatewayConfig, reduce: bool) -> anyhow::Result<()> {
    let app = Platform::start_with(config, Default::default()).await?;
    let (mut worker, key) = competing_targets(&app).await?;
    let previous = i64::from(reduce);
    if reduce {
        // 30 RPM 的初始突发容量为 3，允许一笔已发送和两笔并发预留。
        app.rpm(&worker, "dense", 30).await?;
        let (sent, served) =
            tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
        served?;
        assert_eq!(sent?.status(), StatusCode::OK);
    }
    assert_eq!(app.window().await?["total"], previous);
    let pool = app.gateway.postgres_pool().unwrap();
    let mut lock = pool.begin_write().await?;
    let blocker: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM instance_window_shard_state ORDER BY shard_id FOR UPDATE",
    )
    .fetch_all(&mut *lock)
    .await?
    .into_iter()
    .next()
    .expect("window initialized by admin read");
    let first = tokio::spawn(app.send_text(EMBED, &key).send());
    let second = tokio::spawn(app.send_text(EMBED, &key).send());
    // 不同目的地也能同时走到实例锁，不应被全局 RPM 锁串行化。
    let other = tokio::spawn(app.send_text(RANK, &key).send());
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH RECURSIVE blocked(pid) AS (SELECT $1::int UNION \
                 SELECT a.pid FROM pg_stat_activity a JOIN blocked b ON b.pid=ANY(pg_blocking_pids(a.pid))) \
                 SELECT count(*) FROM blocked WHERE pid<>$1",
            ).bind(blocker).fetch_one(pool).await?;
            if waiting >= 3 { return Ok::<_, sqlx::Error>(()); }
        }
    }).await??;
    app.rpm(&worker, "dense", if reduce { 2 } else { 1 })
        .await?;
    lock.commit().await?;
    let responses = async { tokio::join!(first, second, other) };
    tokio::pin!(responses);
    let mut sends = 0;
    let (a, b, rank) = loop {
        tokio::select! {
            replies = &mut responses => break replies,
            message = worker.recv() => match message? {
                PlatformToWorkerMessage::TaskSubmit(task) => {
                    let outcome = text_result(&task)?;
                    worker.send(WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
                        task_id: task.task_id, outcome,
                    }))).await?;
                    sends += 1;
                }
                // 并发任务可能先于上一个完成回执到达。
                PlatformToWorkerMessage::TaskAck(_) => (),
                _ => anyhow::bail!("unexpected control message"),
            }
        }
    };
    assert_eq!(rank??.status(), StatusCode::OK);
    let (a, b) = (a??, b??);
    let (accepted, denied) = if a.status() == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    let total = app.window().await?["total"].as_i64().unwrap();
    assert_eq!(
        (sends, total, accepted.status(), denied.status()),
        (
            2,
            previous + 2,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS
        )
    );
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    let errors = app.availability(total as u64, 0).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "rejected");
    assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_exceeded");
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_competing_reservations_enable_limit() -> anyhow::Result<()> {
    on_postgres(|config| competing_reservations(config, false)).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_competing_reservations_lower_limit_with_send() -> anyhow::Result<()> {
    on_postgres(|config| competing_reservations(config, true)).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_limit_reduced_while_commit_is_pending() -> anyhow::Result<()> {
    on_postgres(|config| async move {
        let app = Platform::start_with(config, Default::default()).await?;
        let (mut worker, key) = competing_targets(&app).await?;
        app.rpm(&worker, "dense", 2).await?;
        let (first, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
        served?;
        assert_eq!(first?.status(), StatusCode::OK);
        // 延迟约束触发器仅在 COMMIT 内执行，此时实例事务已经完成同步资格确认。
        app.fixture("CREATE FUNCTION hold_commit() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM pg_advisory_xact_lock(TG_RELID::bigint); RETURN NULL; END $$;
            CREATE CONSTRAINT TRIGGER hold_commit AFTER INSERT OR UPDATE ON instance_window_counts
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hold_commit();").await?;
        let pool = app.gateway.postgres_pool().unwrap();
        let mut lock = pool.begin_write().await?;
        sqlx::query("SELECT pg_advisory_xact_lock('instance_window_counts'::regclass::oid::bigint)")
            .execute(&mut *lock).await?;
        let second = tokio::spawn(app.send_text(EMBED, &key).send());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))")
                    .fetch_one(&mut *lock).await?;
                if blocked { return Ok::<_, sqlx::Error>(()); }
            }
        }).await??;
        app.rpm(&worker, "dense", 1).await?;
        lock.commit().await?;
        let response = tokio::select! {
            reply = second => reply??,
            task = worker.submit() => anyhow::bail!("sent {} after lowering RPM to one", task?.model_id.as_str()),
        };
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.json::<Value>().await?["error"]["code"], "target_rpm_exceeded");
        assert_eq!(app.window().await?["total"], 2);
        let errors = app.availability(2, 1).await?;
        assert_eq!(errors["total"], 1);
        assert_eq!(errors["items"][0]["type"], "failed");
        assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_exceeded");
        app.rpm(&worker, "dense", 2).await?;
        let (next, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
        served?;
        assert_eq!(next?.status(), StatusCode::OK);
        assert_eq!(app.window().await?["total"], 3);
        drop(worker);
        app.server.shutdown().await?;
        app.gateway.shutdown().await;
        Ok(())
    }).await
}

#[tokio::test]
async fn sqlite_reduced_limit_on_retry_switches_worker_without_recounting() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    app.gateway.worker_admission_policy.store(Arc::new(Arc::new(
        crate::tests::MultiWorkerTestAdmissionPolicy,
    )));
    let (mut primary, key) = competing_targets(&app).await?;
    let mut snapshot = hello()?;
    snapshot.runtime_id = "runtime-2".into();
    let mut backup = Worker::connect_named(&app, snapshot, "backup").await?;
    let mut route = primary.route("Retry", "embedding", &["dense", "replica"]);
    route["targets"][0]["target_retry_budget"] = json!(1);
    route["targets"][1]["worker_id"] = json!(backup.id);
    app.create("/api/v1/models", route).await?;
    app.rpm(&primary, "dense", 2).await?;
    let pending = tokio::spawn(
        app.client
            .post(app.url(EMBED))
            .bearer_auth(&key)
            .json(&json!({"model":"Retry","input":"test"}))
            .send(),
    );
    let task = primary.submit().await?;
    assert_eq!(task.model_id.as_str(), "dense");
    let (inside, release) = app
        .gateway
        .rpm_admission
        .pause_next_text_at(TextAdmissionPoint::BeforeSend);
    let mut error = TaskError::new(TaskErrorCode::EngineCrashed, "retry");
    error.retry_after_ms = Some(1);
    primary.finish(task, TaskOutcome::Failed { error }).await?;
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    // 单目标路由与首选节点共享 dense。另一席必须已被同节点重试占住，不能是直接快切。
    let probe = tokio::select! {
        response = app.send_text(EMBED, &key).send() => response?,
        _ = primary.recv() => anyhow::bail!("primary retry did not reserve the last RPM slot"),
    };
    assert_eq!(probe.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        probe.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    assert_eq!(app.window().await?["total"], 1);
    app.rpm(&primary, "dense", 1).await?;
    release.send(()).unwrap();
    let next = tokio::select! {
        task = backup.submit() => task?,
        _ = primary.recv() => anyhow::bail!("retry exceeded the primary's reduced RPM"),
    };
    assert_eq!(next.model_id.as_str(), "replica");
    let result = text_result(&next)?;
    backup.finish(next, result).await?;
    assert_eq!(pending.await??.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 1);
    let errors = app.availability(1, 0).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "rejected");
    assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_exceeded");
    drop((primary, backup));
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_cancel_admitted_rpm_wait_does_not_refund_or_block_other_targets()
-> anyhow::Result<()> {
    use tower::ServiceExt;
    let app = Platform::start().await?;
    let (mut worker, key) = competing_targets(&app).await?;
    app.rpm(&worker, "dense", 2).await?;
    let (first, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(first?.status(), StatusCode::OK);
    let rpm = &app.gateway.rpm_admission;
    let (inside, release) = rpm.pause_next_text_at(TextAdmissionPoint::BeforeSend);
    let request = axum::http::Request::post(EMBED)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            r#"{"model":"Dense","input":"cancel"}"#,
        ))?;
    let second = tokio::spawn(app.router.clone().oneshot(request));
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    assert_eq!(app.window().await?["total"], 2);
    app.set_rpm(&json!({"preferred_wait_ms":0,"total_wait_ms":30000,"queue_capacity":1,
        "destinations":[{"provider_id":"","worker_id":worker.id,"worker_engine_id":ENGINE_ID_LLAMA_CPP,"model":"dense","rpm_limit":1}]})).await?;
    let (waiting, resume) = rpm.pause_next_text_at(TextAdmissionPoint::Waiting);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting).await??;
    let (rank, served) = tokio::join!(app.send_text(RANK, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(rank?.status(), StatusCode::OK);
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    drop(resume);
    assert_eq!(app.window().await?["total"], 3);
    app.rpm(&worker, "dense", 2).await?;
    let (next, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(next?.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 4);
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_target_rpm_exhausted_between_dispatch_checks() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let (mut worker, key) = competing_targets(&app).await?;
    app.rpm(&worker, "dense", 1).await?;
    let (inside, release) = app
        .gateway
        .rpm_admission
        .pause_next_text_at(TextAdmissionPoint::Recheck);
    let pending = tokio::spawn(app.send_text(EMBED, &key).send());
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    let (response, served) =
        tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(response?.status(), StatusCode::OK);
    release.send(()).unwrap();
    let denied = tokio::select! {
        reply = pending => reply??,
        _ = worker.recv() => anyhow::bail!("second submission exceeded the last RPM"),
    };
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    assert_eq!(app.window().await?["total"], 1);
    let errors = app.availability(1, 0).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "rejected");
    assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_exceeded");
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

// SQLite 的 BEGIN IMMEDIATE 也会挡住设置写入，故在取得目的地预留、进入事务前暂停。
async fn sqlite_reselect_after_reduction(failover: bool) -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let (mut worker, key) = competing_targets(&app).await?;
    let request = if failover {
        app.create(
            "/api/v1/models",
            worker.route("Fallback", "embedding", &["dense", "replica"]),
        )
        .await?;
        app.client
            .post(app.url(EMBED))
            .bearer_auth(&key)
            .json(&json!({"model":"Fallback","input":"test"}))
    } else {
        app.send_text(EMBED, &key)
    };
    let mut config = json!({"preferred_wait_ms":0,"total_wait_ms":30000,"queue_capacity":1,
        "destinations":[{"provider_id":"","worker_id":worker.id,"worker_engine_id":ENGINE_ID_LLAMA_CPP,"model":"dense","rpm_limit":2}]});
    app.set_rpm(&config).await?;
    let rpm = &app.gateway.rpm_admission;
    let (reserved, resume) = rpm.pause_next_text_at(TextAdmissionPoint::Reserved);
    let pending = tokio::spawn(request.send());
    tokio::time::timeout(Duration::from_secs(5), reserved).await??;
    let (sent, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(sent?.status(), StatusCode::OK);
    config["destinations"][0]["rpm_limit"] = json!(1);
    app.set_rpm(&config).await?;
    if failover {
        resume.send(()).unwrap();
    } else {
        let (waiting, release) = rpm.pause_next_text_at(TextAdmissionPoint::Waiting);
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting).await??;
        assert_eq!(app.window().await?["total"], 1);
        // 回滚后的输家已按原预算进入唯一等待位，后来的请求必须看到真队满。
        let full = no_dispatch(&app, &mut worker, EMBED, &key).await?;
        assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            full.json::<Value>().await?["error"]["code"],
            "target_rpm_queue_full"
        );
        config["destinations"][0]["rpm_limit"] = json!(2);
        app.set_rpm(&config).await?;
        release.send(()).unwrap();
    }
    let task = worker.submit().await?;
    assert_eq!(
        task.model_id.as_str(),
        if failover { "replica" } else { "dense" }
    );
    let outcome = text_result(&task)?;
    worker.finish(task, outcome).await?;
    assert_eq!(pending.await??.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 2);
    if failover {
        assert_eq!(app.availability(2, 0).await?["total"], 0);
    } else {
        let errors = app.availability(3, 1).await?;
        assert_eq!(errors["total"], 1);
        assert_eq!(errors["items"][0]["type"], "failed");
        assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_queue_full");
    }
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_reduced_limit_waits_before_counting() -> anyhow::Result<()> {
    sqlite_reselect_after_reduction(false).await
}

#[tokio::test]
async fn sqlite_reduced_limit_switches_before_counting() -> anyhow::Result<()> {
    sqlite_reselect_after_reduction(true).await
}

async fn last_target_rpm(
    config: GatewayConfig,
    enable_during_admission: bool,
) -> anyhow::Result<()> {
    let policy = Arc::new(AdmissionPolicy::default());
    let app =
        Platform::start_with_extension(config, Default::default(), Some(policy.clone())).await?;
    let (mut worker, key) = competing_targets(&app).await?;
    let key = key.as_str();
    if !enable_during_admission {
        app.rpm(&worker, "dense", 1).await?;
    }
    // 直接丢弃同一 HTTP Router 的请求 future，避免用 TCP 断开时间猜测服务端取消时刻。
    use tower::ServiceExt;
    let (inside, release) = policy.pause_next();
    let request = axum::http::Request::post(EMBED)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            r#"{"model":"Dense","input":"cancel"}"#,
        ))?;
    let pending = tokio::spawn(app.router.clone().oneshot(request));
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    drop(release);
    assert_eq!(app.window().await?["total"], 0);

    // 将赢家停在实例事务内，败者必须无需等待账本即可返回目标 RPM 拒绝。
    let (inside, release) = policy.pause_next();
    let first = tokio::spawn(app.send_text(EMBED, key).send());
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    if enable_during_admission {
        // PG 的实例行锁不阻塞设置写入；此时首个请求已选定目标，但尚未发送。
        app.rpm(&worker, "dense", 1).await?;
    }
    let rejected = tokio::time::timeout(
        Duration::from_secs(3),
        no_dispatch(&app, &mut worker, EMBED, key),
    )
    .await;
    release.send(()).unwrap();
    let denied = rejected??;
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        denied.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    serve_one(&mut worker).await?;
    assert_eq!(first.await??.status(), StatusCode::OK);
    let after = no_dispatch(&app, &mut worker, EMBED, key).await?;
    assert_eq!(after.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        after.json::<Value>().await?["error"]["code"],
        "target_rpm_exceeded"
    );
    assert_eq!(app.window().await?["total"], 1);
    let errors = app.availability(1, 0).await?;
    assert_eq!(errors["total"], 2);
    for item in errors["items"].as_array().unwrap() {
        assert_eq!(item["type"], "rejected");
        assert_eq!(item["error"]["code"], "target_rpm_exceeded");
    }
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_target_rpm_precedes_instance_window() -> anyhow::Result<()> {
    last_target_rpm(GatewayConfig::default(), false).await
}

async fn queue_full_after_admission(config: GatewayConfig) -> anyhow::Result<()> {
    let app = Platform::start_with(config, Default::default()).await?;
    let (mut worker, key) = competing_targets(&app).await?;
    let mut config = json!({"preferred_wait_ms":0,"total_wait_ms":30000,"queue_capacity":1,
        "destinations":[{"provider_id":"","worker_id":worker.id,"worker_engine_id":ENGINE_ID_LLAMA_CPP,"model":"dense","rpm_limit":2}]});
    app.set_rpm(&config).await?;
    let (first, served) = tokio::join!(app.send_text(EMBED, &key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(first?.status(), StatusCode::OK);

    // 第二笔已提交实例计数，但保留最后一个 RPM 占位，尚未向节点投递。
    let rpm = &app.gateway.rpm_admission;
    let (inside, release) = rpm.pause_next_text_at(TextAdmissionPoint::BeforeSend);
    let admitted = tokio::spawn(app.send_text(EMBED, &key).send());
    tokio::time::timeout(Duration::from_secs(5), inside).await??;
    assert_eq!(app.window().await?["total"], 2);
    config["destinations"][0]["rpm_limit"] = json!(1);
    app.set_rpm(&config).await?;

    // 等后来者确实拿到唯一等待位，才让第二笔按新限额重选。
    let enqueue = async |input: &str| {
        let (waiting, resume) = rpm.pause_next_text_at(TextAdmissionPoint::Waiting);
        let request = app
            .client
            .post(app.url(EMBED))
            .bearer_auth(&key)
            .json(&json!({"model":"Dense","input":input}));
        let response = tokio::spawn(request.send());
        tokio::time::timeout(Duration::from_secs(5), waiting).await??;
        anyhow::Ok((response, resume))
    };
    let (queued, resume) = enqueue("queued").await?;
    release.send(()).unwrap();
    let full = tokio::select! {
        biased;
        _ = worker.recv() => anyhow::bail!("queue overflow dispatched after admission"),
        reply = admitted => reply??,
    };
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = full.json::<Value>().await?;
    assert_eq!(error["error"]["code"], "target_rpm_queue_full");
    assert_eq!(error["error"]["type"], "server_error");
    assert_eq!(app.window().await?["total"], 2);
    let errors = app.availability(2, 1).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "failed");
    assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_queue_full");

    // 只恢复一个名额，必须交给等待者而非已失败的请求，不能遗留占位或虚扣发送次数。
    config["destinations"][0]["rpm_limit"] = json!(2);
    app.set_rpm(&config).await?;
    resume.send(()).unwrap();
    let task = worker.submit().await?;
    let TaskPayload::Embedding(payload) = &task.payload else {
        anyhow::bail!("expected embedding")
    };
    assert_eq!(payload.input, ["queued"]);
    let result = text_result(&task)?;
    worker.finish(task, result).await?;
    assert_eq!(queued.await??.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 3);

    // 唯一等待位也能复用；排队本身不计次。
    let (next, resume) = enqueue("next").await?;
    assert_eq!(app.window().await?["total"], 3);
    // 连续 GCRA 调整上限保留旧 TAT：2 → 3 的突发容量均为 2，不会多出第三个名额。
    // 清除目标限额释放已复用等待位的请求。
    config["destinations"] = json!([]);
    app.set_rpm(&config).await?;
    resume.send(()).unwrap();
    serve_one(&mut worker).await?;
    assert_eq!(next.await??.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 4);
    assert_eq!(app.availability(4, 1).await?["total"], 1);
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_queue_full_after_admission_retains_count_and_releases_slot() -> anyhow::Result<()> {
    queue_full_after_admission(GatewayConfig::default()).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_queue_full_after_admission_retains_count_and_releases_slot() -> anyhow::Result<()>
{
    on_postgres(queue_full_after_admission).await
}

#[tokio::test]
async fn target_rpm_queue_full_is_a_service_failure() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    app.create(
        "/api/v1/models",
        worker.route("Rank", "rerank", &["ranker"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"queued"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let mut config = json!({"preferred_wait_ms":0,"total_wait_ms":30000,"queue_capacity":1,
        "destinations":[{"provider_id":"","worker_id":worker.id,"worker_engine_id":ENGINE_ID_LLAMA_CPP,"model":"ranker","rpm_limit":1}]});
    app.set_rpm(&config).await?;
    let (sent, served) = tokio::join!(app.send_text(RANK, key).send(), serve_one(&mut worker));
    served?;
    assert_eq!(sent?.status(), StatusCode::OK);
    // 两个请求争一个等待位，先返回的必为队满，另一个等待配置发布后才能发送。
    let first = app.send_text(RANK, key).send();
    let second = app.send_text(RANK, key).send();
    tokio::pin!(first, second);
    let (full, waiting) = tokio::select! {
        reply = &mut first => (reply?, second),
        reply = &mut second => (reply?, first),
        _ = worker.recv() => anyhow::bail!("queue overflow dispatched"),
    };
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = full.json::<Value>().await?;
    assert_eq!(error["error"]["code"], "target_rpm_queue_full");
    assert_eq!(error["error"]["type"], "server_error");
    assert_eq!(app.window().await?["total"], 1);
    // 1 → 2 RPM 保留首发的 60 秒 TAT，扣除 30 秒容差后仍需等待。
    // 解除目的地限额，让配置发布立即唤醒唯一的等待者。
    config["destinations"] = json!([]);
    app.set_rpm(&config).await?;
    let (accepted, ()) =
        tokio::try_join!(async { anyhow::Ok(waiting.await?) }, serve_one(&mut worker))?;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(app.window().await?["total"], 2);
    let errors = app.availability(3, 1).await?;
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["type"], "failed");
    assert_eq!(errors["items"][0]["error"]["code"], "target_rpm_queue_full");
    drop(worker);
    app.server.shutdown().await?;
    app.gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn oversized_http_body_is_observed_without_content_or_usage() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    for path in [EMBED, RANK] {
        let mut body = String::from(r#"{"model":"private-model","input":"private-body"}"#);
        body.extend(std::iter::repeat_n(
            ' ',
            MAX_INLINE_PAYLOAD_BYTES + 1 - body.len(),
        ));
        let response = app
            .client
            .post(app.url(path))
            .bearer_auth("private-header")
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response.json::<Value>().await?["error"]["code"],
            "payload_too_large"
        );
    }
    assert_eq!(app.window().await?["total"], 0);
    let errors = app.availability(0, 0).await?;
    assert_eq!(errors["total"], 2);
    assert!(!errors.to_string().contains("private-"));
    for error in errors["items"].as_array().unwrap() {
        assert_eq!(error["type"], "rejected");
        assert_eq!(error["error"]["status_code"], 413);
        assert_eq!(error["error"]["code"], "payload_too_large");
        assert!(error["run_id"].is_null());
    }
    let stats = app.admin_data("/api/v1/stats/overview").await?;
    assert_eq!(stats["total_requests"], 2);
    assert_eq!(stats["upstream_request_count"], 0);
    Ok(())
}

#[tokio::test]
async fn sqlite_text_instance_window() -> anyhow::Result<()> {
    exercise(GatewayConfig::default()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_enable_target_rpm_during_admission() -> anyhow::Result<()> {
    on_postgres(|config| last_target_rpm(config, true)).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_text_instance_window() -> anyhow::Result<()> {
    on_postgres(exercise).await
}

pub(super) async fn on_postgres<F>(run: impl FnOnce(GatewayConfig) -> F) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let db = stravia_core_test_support::Pg18V2TestDb::clone_from_admin_url(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        &[],
    )
    .await?;
    let mut config = GatewayConfig::default();
    config.storage.backend = stravia_core::config::StorageBackendKind::Postgres;
    config.storage.postgres.url = Some(db.database_url().to_owned());
    let result = tokio::spawn(run(config)).await;
    db.cleanup().await?;
    result?
}
