use std::time::Duration;

use futures::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::AdminAuth;
use stravia_core::{Gateway, config::GatewayConfig};
use stravia_worker_contract::{
    ENGINE_ID_LLAMA_CPP, EnrollResponse, FEATURE_TEXT_RETRIEVAL, Hello, HelloAck,
    MAX_INLINE_PAYLOAD_BYTES, MAX_TEXT_BATCH, PlatformToWorkerMessage, ProtocolVersion,
    TaskCancelReason, TaskError, TaskErrorCode, TaskFinished, TaskOutcome, TaskPayload,
    TaskResultOutput, TaskSubmit, WorkerToPlatformMessage, decode_platform_message,
    encode_worker_message,
};
use tokio::net::TcpStream;
use tokio_tungstenite_deflate::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::{AdminEntryPolicy, AdminMode, HttpAppConfig, build_http_app, start_http_server};

#[path = "catalog_tests.rs"]
mod catalog;
#[path = "real_worker.rs"]
mod real_worker;
#[path = "window.rs"]
mod window;

struct Platform {
    server: crate::RunningHttpServer,
    router: axum::Router,
    gateway: Gateway,
    client: Client,
    admin: String,
    _dir: tempfile::TempDir,
}

impl Platform {
    async fn start() -> anyhow::Result<Self> {
        Self::start_with(GatewayConfig::default(), Default::default()).await
    }

    async fn start_with(
        config: GatewayConfig,
        extensions: crate::MountedHttpRoutes,
    ) -> anyhow::Result<Self> {
        Self::start_with_extension(config, extensions, None).await
    }

    async fn start_with_extension(
        mut config: GatewayConfig,
        extensions: crate::MountedHttpRoutes,
        extension: Option<std::sync::Arc<dyn stravia_core::GatewayExtension>>,
    ) -> anyhow::Result<Self> {
        stravia_core::test_support::enable_shared_test_cache();
        let dir = tempfile::tempdir()?;
        config.data_dir = dir.path().to_owned();
        let mut builder = Gateway::builder(config)
            .worker_control_plane_config(stravia_core::WorkerControlPlaneConfig::default());
        if let Some(extension) = extension {
            builder = builder.extension(extension);
        }
        let gateway = builder.build().await?;
        let auth = AdminAuth::new(gateway.storage.clone());
        auth.ensure_native_admin().await?;
        let admin = auth.login_native().await?.access_token;
        let app = build_http_app(
            gateway.clone(),
            HttpAppConfig {
                admin_auth: auth,
                admin_mode: AdminMode::Desktop,
                admin_entry: AdminEntryPolicy::new(&[], &[])?,
                desktop_cors_origins: Vec::new(),
                proxy_cors_origins: Vec::new(),
                serve_embedded_webui: false,
                extensions,
            },
        );
        Ok(Self {
            server: start_http_server("127.0.0.1:0", app.clone()).await?,
            router: app,
            gateway,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()?,
            admin,
            _dir: dir,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.server.local_addr())
    }

    async fn create(&self, path: &str, body: Value) -> anyhow::Result<Value> {
        let mut response = self
            .client
            .post(self.url(path))
            .bearer_auth(&self.admin)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        Ok(response["data"].take())
    }

    async fn post(
        &self,
        path: &str,
        key: &str,
        body: Value,
        status: StatusCode,
    ) -> anyhow::Result<Value> {
        let response = self
            .client
            .post(self.url(path))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await?;
        assert_eq!(response.status(), status);
        Ok(response.json().await?)
    }
}

struct Worker {
    socket: WebSocketStream<TcpStream>,
    id: String,
    enrolled: EnrollResponse,
}

fn hello() -> anyhow::Result<Hello> {
    let model = |id: &str, purpose: &str, space: &str, shape: Value| {
        let mut extra = shape;
        extra["space_id"] = json!(space);
        extra["max_input_tokens"] = json!(512);
        json!({"engine_id": ENGINE_ID_LLAMA_CPP, "model_id": id, "install_state":"ready",
            "capabilities":{"supported_purposes":[purpose],"extra":extra}})
    };
    let vector = json!({"pooling":"cls","dimensions":2});
    let slot = |kind: &str| {
        json!({"capability":kind,"engine_id":ENGINE_ID_LLAMA_CPP,
        "total_slots":1,"used_slots":0,"available_slots":1})
    };
    Ok(serde_json::from_value(json!({
        "runtime_id":"runtime-1", "protocol_version": ProtocolVersion::CURRENT,
        "worker_software_version":"1.0", "supported_features":[FEATURE_TEXT_RETRIEVAL],
        "snapshot":{
            "hardware":{"os":"linux","arch":"x86_64","cpu_model":"test","cpu_cores":2,
                "total_memory_bytes":8000000000_u64,"available_memory_bytes":4000000000_u64,
                "storage":{"runtime_root_total_bytes":100000,"runtime_root_available_bytes":50000}},
            "runtime":{"worker_software_version":"1.0","protocol_version":ProtocolVersion::CURRENT,
                "supported_features":[FEATURE_TEXT_RETRIEVAL],
                "installed_engines":[{"engine_id":ENGINE_ID_LLAMA_CPP,"version":"1","variant":"cpu"}]},
            "models":[model("dense","embedding","space-a",vector.clone()),
                model("replica","embedding","space-a",vector.clone()),
                model("foreign","embedding","space-b",vector),
                model("wide","embedding","wide",json!({"pooling":"last","dimensions":1024})),
                model("ranker","rerank","rank",json!({"pooling":"rank","score_kind":"logit"})),
                model("probability","rerank","prob",json!({"pooling":"rank","score_kind":"yes_probability"}))],
            "available_capabilities":["embedding","rerank"],
            "capability_slots":[slot("embedding"),slot("rerank")]
        }
    }))?)
}

impl Worker {
    async fn connect(app: &Platform) -> anyhow::Result<Self> {
        Self::connect_with(app, hello()?).await
    }

    async fn connect_with(app: &Platform, hello: Hello) -> anyhow::Result<Self> {
        Self::connect_named(app, hello, "retrieval").await
    }

    async fn connect_named(app: &Platform, hello: Hello, name: &str) -> anyhow::Result<Self> {
        let registered = app.create("/api/v1/workers", json!({"name":name})).await?;
        let id = registered["worker"]["id"].as_str().unwrap().to_owned();
        let token = registered["enrollment_token"]["token"].as_str().unwrap();
        let enrolled = app.client.post(app.url("/worker/v1/enroll")).bearer_auth(token)
            .json(&json!({"protocol_version":ProtocolVersion::CURRENT,"worker_software_version":"1.0"}))
            .send().await?.error_for_status()?.json::<EnrollResponse>().await?;
        app.client
            .post(app.url(&format!("/api/v1/workers/{id}/activate")))
            .bearer_auth(&app.admin)
            .send()
            .await?
            .error_for_status()?;
        let (worker, ack) = Self::open(app, enrolled, hello).await?;
        assert!(
            matches!(ack, HelloAck::Accepted {enabled_features, ..} if enabled_features.iter().any(|f| f == FEATURE_TEXT_RETRIEVAL))
        );
        Ok(worker)
    }

    async fn open(
        app: &Platform,
        enrolled: EnrollResponse,
        hello: Hello,
    ) -> anyhow::Result<(Self, HelloAck)> {
        let id = enrolled.worker_id.as_str().to_owned();
        let addr = app.server.local_addr();
        let mut req = format!("ws://{addr}/worker/v1/ws").into_client_request()?;
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", enrolled.worker_credential.expose_secret()).parse()?,
        );
        let (socket, _) =
            tokio_tungstenite_deflate::client_async(req, TcpStream::connect(addr).await?).await?;
        let mut worker = Self {
            socket,
            id,
            enrolled,
        };
        worker
            .send(WorkerToPlatformMessage::Hello(Box::new(hello)))
            .await?;
        let PlatformToWorkerMessage::HelloAck(ack) = worker.recv().await? else {
            anyhow::bail!("expected hello ack")
        };
        anyhow::ensure!(matches!(*ack, HelloAck::Accepted { .. }), "Worker rejected");
        Ok((worker, *ack))
    }

    fn route(&self, name: &str, purpose: &str, models: &[&str]) -> Value {
        let targets: Vec<_> = models
            .iter()
            .enumerate()
            .map(|(i, model)| {
                json!({
                    "backend_kind":"worker","worker_id":self.id,"engine_id":ENGINE_ID_LLAMA_CPP,
                    "model":model,"priority":10-i,"target_retry_budget":0,"max_queue_wait_ms":50,
                })
            })
            .collect();
        json!({"model_id":name,"purpose":purpose,"balance":"priority","targets":targets})
    }

    async fn send(&mut self, message: WorkerToPlatformMessage) -> anyhow::Result<()> {
        self.socket
            .send(Message::Text(encode_worker_message(&message)?.into()))
            .await?;
        Ok(())
    }

    async fn recv(&mut self) -> anyhow::Result<PlatformToWorkerMessage> {
        let Some(Message::Text(text)) =
            tokio::time::timeout(Duration::from_secs(5), self.socket.next())
                .await?
                .transpose()?
        else {
            anyhow::bail!("expected worker control message")
        };
        Ok(decode_platform_message(&text)?)
    }

    async fn submit(&mut self) -> anyhow::Result<TaskSubmit> {
        let PlatformToWorkerMessage::TaskSubmit(task) = self.recv().await? else {
            anyhow::bail!("expected a text task")
        };
        assert_eq!(task.engine_id.as_str(), ENGINE_ID_LLAMA_CPP);
        assert!(task.timeout_ms > 0 && task.stream_id.is_none() && task.transfer_grants.is_empty());
        Ok(*task)
    }

    async fn finish(&mut self, task: TaskSubmit, outcome: TaskOutcome) -> anyhow::Result<()> {
        let task_id = task.task_id;
        self.send(WorkerToPlatformMessage::TaskFinished(Box::new(
            TaskFinished {
                task_id: task_id.clone(),
                outcome,
            },
        )))
        .await?;
        assert!(
            matches!(self.recv().await?, PlatformToWorkerMessage::TaskAck(ack) if ack.task_id == task_id)
        );
        Ok(())
    }
}

fn success(payload: Value) -> TaskOutcome {
    TaskOutcome::Succeeded {
        output: TaskResultOutput::Inline {
            payload,
            content_type: None,
        },
        usage: Default::default(),
    }
}

fn failure(code: TaskErrorCode) -> TaskOutcome {
    TaskOutcome::Failed {
        error: TaskError::new(code, "private-worker-diagnostic"),
    }
}

#[tokio::test]
async fn route_access_replica_failover_preserves_text_and_bills_once() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    let mut route = worker.route("Dense", "embedding", &["dense", "replica"]);
    route["billing"] = json!({"mode":"per_call","amount":"0.10","currency":"usd"});
    let dense = app.create("/api/v1/models", route).await?;
    app.create(
        "/api/v1/models",
        worker.route("Rank", "rerank", &["ranker"]),
    )
    .await?;
    let denied = app
        .client
        .post(app.url("/api/v1/models"))
        .bearer_auth(&app.admin)
        .json(&worker.route("Mixed", "embedding", &["dense", "foreign"]))
        .send()
        .await?;
    assert!(denied.status().is_client_error());
    let project = app
        .create(
            "/api/v1/projects",
            json!({"name":"vectors","allow_all_models":false,"model_ids":[dense["id"]]}),
        )
        .await?;
    let key = app
        .create(
            "/api/v1/api-keys",
            json!({"name":"indexer","project_id":project["id"],"spend_limit":"0.05"}),
        )
        .await?;
    let key = key["key"].as_str().unwrap();
    let models = app
        .client
        .get(app.url("/v1/models"))
        .bearer_auth(key)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(models["data"].as_array().unwrap().len(), 1);
    assert_eq!(models["data"][0]["id"], "Dense");
    assert_eq!(models["data"][0]["stravia"]["purpose"], "embedding");
    let q = json!({"model":"Rank","query":"secret","documents":["doc"]});
    app.post("/v1/rerank", key, q, StatusCode::FORBIDDEN)
        .await?;
    app.post(
        "/v1/rerank",
        key,
        json!({"model":"Dense","query":"q","documents":["a"]}),
        StatusCode::BAD_REQUEST,
    )
    .await?;
    app.post(
        "/v1/embeddings",
        key,
        json!({"model":"dense","input":"x"}),
        StatusCode::NOT_FOUND,
    )
    .await?;
    let body = json!({"model":"Dense","input":["  查询\n","doc\"\\","  查询\n"],"encoding_format":"float"});
    app.post(
        "/v1/embeddings",
        "bad-key",
        body.clone(),
        StatusCode::UNAUTHORIZED,
    )
    .await?;
    let serve = async {
        for variant in ["dense", "replica"] {
            let task = worker.submit().await?;
            assert_eq!(task.model_id.as_str(), variant);
            let TaskPayload::Embedding(payload) = &task.payload else {
                anyhow::bail!("expected embedding")
            };
            assert_eq!(payload.space_id, "space-a");
            assert_eq!(payload.input, ["  查询\n", "doc\"\\", "  查询\n"]);
            let outcome = if variant == "dense" {
                failure(TaskErrorCode::SlotBusy)
            } else {
                success(json!({"input_tokens":17,"items":[
                    {"kind":"embedding","index":0,"embedding":[0.6,0.8]},
                    {"kind":"embedding","index":1,"embedding":[1.0,0.0]},
                    {"kind":"embedding","index":2,"embedding":[0.6,0.8]}
                ]}))
            };
            worker.finish(task, outcome).await?;
        }
        anyhow::Ok(())
    };
    let (output, ()) = tokio::try_join!(
        app.post("/v1/embeddings", key, body.clone(), StatusCode::OK),
        serve
    )?;
    assert_eq!(
        output,
        json!({"model":"Dense","object":"list","usage":{"prompt_tokens":17,"total_tokens":17},"data":[
            {"object":"embedding","index":0,"embedding":[0.6,0.8]},
            {"object":"embedding","index":1,"embedding":[1.0,0.0]},
            {"object":"embedding","index":2,"embedding":[0.6,0.8]}
        ]})
    );
    app.gateway.admin().observation_flush().await?;
    let forest = app
        .client
        .get(app.url(&format!(
            "/api/v1/observations/interactions?worker={}",
            worker.id
        )))
        .bearer_auth(&app.admin)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let interaction = &forest["data"]["roots"][0]["interactions"][0];
    assert_eq!(interaction["usage"]["input_tokens"], 17);
    assert_eq!(interaction["usage"]["output_tokens"], 0);
    let detail = app
        .client
        .get(app.url(&format!(
            "/api/v1/observations/interactions/{}",
            interaction["id"].as_str().unwrap()
        )))
        .bearer_auth(&app.admin)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let detail = detail.to_string();
    for private in ["查询", "private-worker-diagnostic", key, "[0.6,0.8]"] {
        assert!(!detail.contains(private));
    }
    let denied = app
        .post("/v1/embeddings", key, body, StatusCode::TOO_MANY_REQUESTS)
        .await?;
    assert_eq!(denied["error"]["code"], "api_key_spend_limit_reached");
    assert_eq!(app.window().await?["total"], 1);
    Ok(())
}

#[tokio::test]
async fn rerank_validates_the_whole_batch_before_sorting_and_truncating() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    app.create(
        "/api/v1/models",
        worker.route("Rank", "rerank", &["ranker"]),
    )
    .await?;
    app.create(
        "/api/v1/models",
        worker.route("Prob", "rerank", &["probability"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"search"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let body = json!({"model":"Rank","query":" q\n","documents":["long document","同","同"]});
    for n in [None, Some(1), Some(2), Some(3)] {
        let mut body = body.clone();
        if let Some(n) = n {
            body["top_n"] = json!(n);
        }
        let serve = async {
            let task = worker.submit().await?;
            let TaskPayload::Rerank(input) = &task.payload else {
                anyhow::bail!("expected rerank")
            };
            assert_eq!(input.query, " q\n");
            assert_eq!(input.documents, ["long document", "同", "同"]);
            worker
                .finish(
                    task,
                    success(json!({"input_tokens":31,"items":[
                        {"kind":"rerank","index":0,"relevance_score":-4.1},
                        {"kind":"rerank","index":1,"relevance_score":2.5},
                        {"kind":"rerank","index":2,"relevance_score":2.5}
                    ]})),
                )
                .await
        };
        let (reply, ()) =
            tokio::try_join!(app.post("/v1/rerank", key, body, StatusCode::OK), serve)?;
        let expected = [
            json!({"index":1,"relevance_score":2.5}),
            json!({"index":2,"relevance_score":2.5}),
            json!({"index":0,"relevance_score":-4.1}),
        ];
        assert_eq!(
            reply["results"].as_array().unwrap(),
            &expected[..n.unwrap_or(3)]
        );
        assert_eq!(reply["score_kind"], "logit");
        assert_eq!(reply["usage"]["total_tokens"], 31);
        assert!(!reply.to_string().contains("long document"));
    }
    let serve = async {
        let task = worker.submit().await?;
        worker
            .finish(
                task,
                success(json!({"input_tokens":11,"items":[
                    {"kind":"rerank","index":0,"relevance_score":1.0},
                    {"kind":"rerank","index":1,"relevance_score":-0.1}
                ]})),
            )
            .await
    };
    let (reply, ()) = tokio::try_join!(
        app.post(
            "/v1/rerank",
            key,
            json!({"model":"Prob","query":"q","documents":["a","b"],"top_n":1}),
            StatusCode::BAD_GATEWAY
        ),
        serve
    )?;
    assert!(reply.get("results").is_none());
    Ok(())
}

#[tokio::test]
async fn malformed_vectors_and_untrusted_usage_never_produce_partial_success() -> anyhow::Result<()>
{
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"vectors"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let row = json!({"kind":"embedding","index":0,"embedding":[0.0,1.0]});
    let mut invalid = vec![
        json!({"input_tokens":1,"items":[]}),
        json!({"input_tokens":1,"items":[{"kind":"embedding","index":1,"embedding":[0.0,1.0]}]}),
        json!({"input_tokens":1,"items":[{"kind":"rerank","index":0,"relevance_score":0.1}]}),
        json!({"input_tokens":513,"items":[row]}),
        json!({"input_tokens":0,"items":[row]}),
        json!({"input_tokens":1,"items":[row,row]}),
        json!({"input_tokens":1,"items":[row],"padding":"x".repeat(MAX_INLINE_PAYLOAD_BYTES)}),
    ];
    for vector in [
        json!([0, 0]),
        json!([1, 1]),
        json!([1]),
        json!([null, 1]),
        json!([1e100, 1]),
    ] {
        invalid.push(
            json!({"input_tokens":1,"items":[{"kind":"embedding","index":0,"embedding":vector}]}),
        );
    }
    let mut route = worker.route("Dense", "embedding", &["dense"]);
    route["targets"][0]["target_cooldown_ms"] = json!(0);
    app.create("/api/v1/models", route).await?;
    for payload in invalid {
        let serve = async {
            let task = worker.submit().await?;
            worker.finish(task, success(payload)).await
        };
        let (reply, ()) = tokio::try_join!(
            app.post(
                "/v1/embeddings",
                key,
                json!({"model":"Dense","input":"text"}),
                StatusCode::BAD_GATEWAY
            ),
            serve
        )?;
        assert!(reply.get("data").is_none());
        assert_eq!(reply["error"]["code"], "execution_failed");
    }
    Ok(())
}

#[tokio::test]
async fn queue_timeout_legacy_connection_and_drift_never_dispatch() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    app.create(
        "/api/v1/models",
        worker.route("Dense", "embedding", &["dense"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"availability"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let mut busy = hello()?;
    let slot = &mut busy.snapshot.capability_slots[0];
    slot.used_slots = 1;
    slot.available_slots = 0;
    let mut legacy = hello()?;
    legacy.supported_features.clear();
    legacy.snapshot.runtime.supported_features.clear();
    let mut drift = hello()?;
    drift.snapshot.models[0]
        .capabilities
        .extra
        .as_mut()
        .unwrap()["space_id"] = json!("other-space");
    for (snapshot, expected) in [
        (busy, "worker_slot_busy"),
        (legacy, "model_unavailable"),
        (drift, "model_unavailable"),
    ] {
        (worker, _) = Worker::open(&app, worker.enrolled, snapshot).await?;
        let response = tokio::select! {
            reply = app.post("/v1/embeddings",key,json!({"model":"Dense","input":"private-query"}),StatusCode::SERVICE_UNAVAILABLE) => reply?,
            _ = worker.submit() => anyhow::bail!("unexpected task sent to ineligible worker"),
        };
        assert_eq!(response["error"]["code"], expected);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_pooling_is_not_offered_for_binding() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let worker = Worker::connect(&app).await?;
    let mut snapshot = hello()?;
    snapshot.snapshot.models[0]
        .capabilities
        .extra
        .as_mut()
        .unwrap()["pooling"] = json!("rank");
    let (worker, _) = Worker::open(&app, worker.enrolled, snapshot).await?;
    let inventory = app
        .client
        .get(app.url(&format!("/api/v1/workers/{}/models", worker.id)))
        .bearer_auth(&app.admin)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let purposes = |model: &str| {
        let item = inventory["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["model_id"] == model)
            .unwrap();
        item["capabilities"]["supported_purposes"].clone()
    };
    assert_eq!(purposes("dense"), json!([]));
    assert_eq!(purposes("replica"), json!(["embedding"]));
    Ok(())
}

#[tokio::test]
async fn reconnect_resends_one_completed_task_without_duplicate_usage() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    let mut route = worker.route("Dense", "embedding", &["dense"]);
    route["billing"] = json!({"mode":"per_call","amount":"0.10","currency":"usd"});
    app.create("/api/v1/models", route).await?;
    let key = app
        .create(
            "/api/v1/api-keys",
            json!({"name":"reconnect","spend_limit":"0.15"}),
        )
        .await?;
    let key = key["key"].as_str().unwrap();
    let body = json!({"model":"Dense","input":"one"});
    let answer = || {
        success(
            json!({"input_tokens":7,"items":[{"kind":"embedding","index":0,"embedding":[1,0]}]}),
        )
    };
    let resend = async {
        let task = worker.submit().await?;
        let mut snapshot = hello()?;
        snapshot
            .completed_unacked_task_ids
            .push(task.task_id.clone());
        let (mut replacement, ack) = Worker::open(&app, worker.enrolled, snapshot).await?;
        assert!(
            matches!(ack,HelloAck::Accepted {reconcile,..} if reconcile.resend_completed_task_ids == [task.task_id.clone()])
        );
        replacement.finish(task.clone(), answer()).await?;
        replacement.finish(task, answer()).await?;
        anyhow::Ok(replacement)
    };
    let (reply, mut worker) = tokio::try_join!(
        app.post("/v1/embeddings", key, body.clone(), StatusCode::OK),
        resend
    )?;
    assert_eq!(reply["usage"]["total_tokens"], 7);
    app.gateway.admin().observation_flush().await?;
    let next = async {
        let task = worker.submit().await?;
        worker.finish(task, answer()).await
    };
    tokio::try_join!(
        app.post("/v1/embeddings", key, body.clone(), StatusCode::OK),
        next
    )?;
    app.gateway.admin().observation_flush().await?;
    app.post("/v1/embeddings", key, body, StatusCode::TOO_MANY_REQUESTS)
        .await?;
    Ok(())
}

#[tokio::test]
async fn serialized_input_and_output_boundaries_and_root_rpm() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    app.create("/api/v1/models", worker.route("E", "embedding", &["dense"]))
        .await?;
    let blocked = app
        .client
        .delete(app.url(&format!(
            "/api/v1/workers/{}/models/{ENGINE_ID_LLAMA_CPP}/dense",
            worker.id
        )))
        .bearer_auth(&app.admin)
        .send()
        .await?;
    assert_eq!(blocked.status(), StatusCode::CONFLICT);
    // 超限载荷在首次派发前被拒，不占用唯一的 Root RPM；只有成功请求消耗它。
    let key = app
        .create("/api/v1/api-keys", json!({"name":"bounded","rpm_limit":1}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let envelope = r#"{"kind":"embedding","input":[""],"space_id":"space-a"}"#;
    let size = MAX_INLINE_PAYLOAD_BYTES - envelope.len();
    app.post(
        "/v1/embeddings",
        key,
        json!({"model":"E","input":"x".repeat(size+1)}),
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await?;
    let errors = app.availability(0, 0).await?;
    assert_eq!(errors["items"][0]["error"]["code"], "payload_too_large");
    assert_eq!(errors["items"][0]["type"], "rejected");
    let serve = async {
        let task = worker.submit().await?;
        assert_eq!(
            serde_json::to_vec(&task.payload)?.len(),
            MAX_INLINE_PAYLOAD_BYTES
        );
        let mut payload = json!({"input_tokens":512,"items":[{"kind":"embedding","index":0,"embedding":[1,0]}],"padding":""});
        payload["padding"] =
            json!("x".repeat(MAX_INLINE_PAYLOAD_BYTES - serde_json::to_vec(&payload)?.len()));
        worker.finish(task, success(payload)).await
    };
    let (reply, ()) = tokio::try_join!(
        app.post(
            "/v1/embeddings",
            key,
            json!({"model":"E","input":"x".repeat(size)}),
            StatusCode::OK
        ),
        serve
    )?;
    assert_eq!(reply["data"][0]["index"], 0);
    let denied = app
        .post(
            "/v1/embeddings",
            key,
            json!({"model":"E","input":"x"}),
            StatusCode::TOO_MANY_REQUESTS,
        )
        .await?;
    assert_eq!(denied["error"]["code"], "rate_limit_exceeded");
    assert_eq!(app.window().await?["total"], 1);
    Ok(())
}

#[tokio::test]
async fn disconnect_and_token_limit_do_not_cool_down_the_target() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let mut worker = Worker::connect(&app).await?;
    app.create(
        "/api/v1/models",
        worker.route("Dense", "embedding", &["dense"]),
    )
    .await?;
    app.create(
        "/api/v1/models",
        worker.route("Wide", "embedding", &["wide"]),
    )
    .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"client"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    let body = json!({"model":"Dense","input":"one"});
    app.post(
        "/v1/embeddings",
        key,
        json!({"model":"Wide","input":vec!["x";MAX_TEXT_BATCH]}),
        StatusCode::BAD_REQUEST,
    )
    .await?;
    let pending = app
        .client
        .post(app.url("/v1/embeddings"))
        .bearer_auth(key)
        .json(&body)
        .send();
    let task = tokio::select! {
        task = worker.submit() => task?,
        _ = pending => anyhow::bail!("request completed before cancellation"),
    };
    assert!(
        matches!(worker.recv().await?,PlatformToWorkerMessage::TaskCancel(cancel) if cancel.task_id == task.task_id && cancel.reason == TaskCancelReason::CallerDisconnected)
    );
    worker
        .finish(task, failure(TaskErrorCode::Cancelled))
        .await?;
    let reject = async {
        let task = worker.submit().await?;
        worker
            .finish(task, failure(TaskErrorCode::InvalidInput))
            .await
    };
    let (reply, ()) = tokio::try_join!(
        app.post("/v1/embeddings", key, body.clone(), StatusCode::BAD_REQUEST),
        reject
    )?;
    assert!(!reply.to_string().contains("private-worker-diagnostic"));
    let serve = async {
        let task = worker.submit().await?;
        assert!(matches!(&task.payload,TaskPayload::Embedding(input) if input.input == ["one"]));
        worker.finish(task,success(json!({"input_tokens":3,"items":[{"kind":"embedding","index":0,"embedding":[1,0]}]}))).await
    };
    let (reply, ()) =
        tokio::try_join!(app.post("/v1/embeddings", key, body, StatusCode::OK), serve)?;
    assert_eq!(reply["usage"]["prompt_tokens"], 3);
    Ok(())
}

#[tokio::test]
async fn invalid_fields_empty_text_batch_and_body_limits_are_explicit() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"validation"}))
        .await?;
    let key = key["key"].as_str().unwrap();
    for body in [
        json!({}),
        json!({"model":" ","input":"hello"}),
        json!({"model":"E","input":"\t "}),
        json!({"model":"E","input":[]}),
        json!({"model":"E","input":["a","　"]}),
        json!({"model":"E","input":[1,2]}),
        json!({"model":"E","input":vec!["x"; MAX_TEXT_BATCH+1]}),
        json!({"model":"E","input":"x","encoding_format":"base64"}),
        json!({"model":"E","input":"x","encoding_format":null}),
        json!({"model":"E","input":"x","dimensions":2}),
        json!({"model":"E","input":"x","stream":false}),
    ] {
        let reply = app
            .post("/v1/embeddings", key, body, StatusCode::BAD_REQUEST)
            .await?;
        assert_eq!(reply["error"]["type"], "invalid_request_error");
    }
    for body in [
        json!({"model":"R","query":"  ","documents":["x"]}),
        json!({"model":"R","query":"q","documents":[]}),
        json!({"model":"R","query":"q","documents":"x"}),
        json!({"model":"R","query":"q","documents":["x",null]}),
        json!({"model":"R","query":"q","documents":["x"," "]}),
        json!({"model":"R","query":"q","documents":vec!["x"; MAX_TEXT_BATCH+1]}),
        json!({"model":"R","query":"q","documents":["x"],"return_documents":true}),
    ] {
        app.post("/v1/rerank", key, body, StatusCode::BAD_REQUEST)
            .await?;
    }
    for top_n in [
        json!(0),
        json!(2),
        json!(-1),
        json!(null),
        json!(1.5),
        json!("1"),
        json!(true),
    ] {
        app.post(
            "/v1/rerank",
            key,
            json!({"model":"R","query":"q","documents":["x"],"top_n":top_n}),
            StatusCode::BAD_REQUEST,
        )
        .await?;
    }
    let too_large = json!({"model":"E","input":"x".repeat(MAX_INLINE_PAYLOAD_BYTES)});
    app.post(
        "/v1/embeddings",
        key,
        too_large,
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await?;
    Ok(())
}
