//! 以真实的独立 Worker 验证管理入口、反向连接和两种文本任务的跨进程契约。
//! STRAVIA_TEST_WORKER_BIN 指向本地可执行文件，STRAVIA_LLAMA_ASSETS 指向已核验的离线包及四款 Q8_0 权重。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};
use stravia_worker::WorkerEvent;
use stravia_worker_contract::{
    COMPONENT_ID_ENGINE_LLAMA, ComponentOutcome, ENGINE_ID_LLAMA_CPP, WorkerCapability,
};

use super::Platform;

struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("failed to stop local Worker: {error}");
        }
        self.0.wait().expect("reap local Worker");
    }
}

const MODELS: [(&str, &str); 4] = [
    ("bge-m3", "embedding"),
    ("qwen-embedding", "embedding"),
    ("bge-reranker", "rerank"),
    ("qwen-reranker", "rerank"),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires STRAVIA_TEST_WORKER_BIN and STRAVIA_LLAMA_ASSETS"]
async fn real_worker_offline_inventory_and_text_http() -> anyhow::Result<()> {
    let app = Platform::start().await?;
    let binary = PathBuf::from(std::env::var("STRAVIA_TEST_WORKER_BIN")?).canonicalize()?;
    let assets = PathBuf::from(std::env::var("STRAVIA_LLAMA_ASSETS")?).canonicalize()?;
    let temp = tempfile::tempdir()?;
    let command = |args: &[&str]| {
        let mut cmd = Command::new(&binary);
        cmd.current_dir(temp.path())
            .env_clear()
            .args(args)
            .arg("--runtime-root")
            .arg(temp.path().join("runtime"))
            .arg("--state-dir")
            .arg(temp.path().join("state"));
        cmd
    };
    let registration = app
        .create("/api/v1/workers", json!({"name":"local-text-test", "node_policy":{"disabled_capabilities":["embedding"]}}))
        .await?;
    let id = registration["worker"]["id"].as_str().unwrap();
    let mut enroll = command(&["enroll", "--token-stdin", "--platform-url", &app.url("")])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    writeln!(
        enroll.stdin.take().unwrap(),
        "{}",
        registration["enrollment_token"]["token"].as_str().unwrap()
    )?;
    assert!(enroll.wait()?.success());
    app.client
        .post(app.url(&format!("/api/v1/workers/{id}/activate")))
        .bearer_auth(&app.admin)
        .send()
        .await?
        .error_for_status()?;
    let mut events = app.gateway.worker_connection_registry().subscribe_events();
    let _worker = Node(command(&["run", "--platform-url", &app.url("")]).spawn()?);
    let component = format!("/api/v1/workers/{id}/components/{COMPONENT_ID_ENGINE_LLAMA}");
    let models_path = format!("/api/v1/workers/{id}/models");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let WorkerEvent::WorkerModelsChanged { worker_id, .. } = events.recv().await?
                && worker_id == id
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    let report = app
        .create(&format!("{component}/preflight"), json!({"variant":"cpu"}))
        .await?;
    assert_eq!(report["passed"], true, "{report}");
    let job = app.create(&format!("{component}/install"), json!({
        "variant":"cpu", "source":{"kind":"local_offline_path", "path":assets.join("llama.tar.gz")}
    })).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let WorkerEvent::ComponentJob {worker_id, job_id, finished:Some(outcome), ..} = events.recv().await?
                && worker_id == id && job["job_id"] == job_id.as_str() {
                anyhow::ensure!(matches!(&outcome, ComponentOutcome::Installed {engine:Some(engine),..} if engine.engine_id.as_str() == ENGINE_ID_LLAMA_CPP), "unexpected install outcome: {outcome:?}");
                return Ok::<_, anyhow::Error>(());
            }
        }
    }).await??;
    let mut capacities = app
        .gateway
        .worker_connection_registry()
        .subscribe_capacity_changes();
    for (model, _) in MODELS {
        let path = assets.join(format!("{model}.gguf"));
        let imported = app.client.post(app.url(&format!("{models_path}/import-local")))
            .bearer_auth(&app.admin)
            // 本地导入有独立的 60 秒 RPC 预算，包含大文件校验、复制与落盘。
            .timeout(Duration::from_secs(60))
            .json(&json!({"engine_id":ENGINE_ID_LLAMA_CPP,"worker_model_id":model,"source_paths":[path]}))
            .send().await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(imported["data"]["model"]["model_id"], model, "{imported}");
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let WorkerEvent::WorkerModelsChanged {
                worker_id, models, ..
            } = events.recv().await?
                && worker_id == id
                && models.len() == MODELS.len()
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    let registry = app.gateway.worker_connection_registry();
    let runtime = registry.worker_runtime_state(id).await.unwrap();
    assert!(
        !runtime
            .available_capabilities
            .contains(&WorkerCapability::Embedding)
    );
    app.client
        .patch(app.url(&format!("/api/v1/workers/{id}")))
        .bearer_auth(&app.admin)
        .json(&json!({"node_policy":{}}))
        .send()
        .await?
        .error_for_status()?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let WorkerEvent::WorkerModelsChanged { worker_id, .. } = events.recv().await?
                && worker_id == id
                && registry
                    .worker_runtime_state(id)
                    .await
                    .unwrap()
                    .available_capabilities
                    .contains(&WorkerCapability::Embedding)
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = capacities.recv().await?;
            if event.worker_id == id
                && [WorkerCapability::Embedding, WorkerCapability::Rerank]
                    .iter()
                    .all(|cap| {
                        event
                            .capability_slots
                            .iter()
                            .any(|s| &s.capability == cap && s.available_slots > 0)
                    })
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    let inventory = app
        .client
        .get(app.url(&models_path))
        .bearer_auth(&app.admin)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let key = app
        .create("/api/v1/api-keys", json!({"name":"local-text-test"}))
        .await?;
    let token = key["key"].as_str().unwrap();
    for (model, purpose) in MODELS {
        assert!(
            inventory["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["model_id"] == model && row["engine_id"] == ENGINE_ID_LLAMA_CPP)
        );
        let route = format!("Local-{model}");
        app.create("/api/v1/models", json!({
            "model_id":route,"purpose":purpose,"targets":[{
                "backend_kind":"worker","worker_id":id,"engine_id":ENGINE_ID_LLAMA_CPP,"model":model,
            }]
        })).await?;
        if purpose == "embedding" {
            let response = app
                .post(
                    "/v1/embeddings",
                    token,
                    json!({"model":route,"input":["Paris","巴黎","Paris"]}),
                    StatusCode::OK,
                )
                .await?;
            let items = response["data"].as_array().unwrap();
            assert_eq!(items.len(), 3);
            for (i, item) in items.iter().enumerate() {
                assert_eq!(item["index"], i);
                let vector = item["embedding"].as_array().unwrap();
                assert_eq!(vector.len(), 1024);
                let squared_norm: f64 = vector.iter().map(|v| v.as_f64().unwrap().powi(2)).sum();
                assert!((squared_norm - 1.0).abs() < 0.0001);
            }
        } else {
            let response = app.post("/v1/rerank", token, json!({
                "model":route,"query":"What is the capital of France?",
                "documents":["Cats sleep on warm windowsills.","法国的首都是巴黎。","法国的首都是巴黎。"],"top_n":2
            }), StatusCode::OK).await?;
            let results = response["results"].as_array().unwrap();
            assert_eq!(results.len(), 2);
            assert_eq!(results[0]["index"], 1);
            assert_eq!(results[1]["index"], 2);
            let score = results[0]["relevance_score"].as_f64().unwrap();
            if model == "bge-reranker" {
                assert!((score - 7.8906493).abs() < 0.08);
            } else {
                assert!((score - 0.9987499).abs() < 0.0003);
            }
        }
    }
    let too_long = app
        .post(
            "/v1/embeddings",
            token,
            json!({"model":"Local-bge-m3","input":["OK","hello ".repeat(4096)]}),
            StatusCode::BAD_REQUEST,
        )
        .await?;
    assert_eq!(too_long["error"]["code"], "invalid_input");
    assert!(too_long.get("data").is_none());
    for path in [
        component,
        format!("{models_path}/{ENGINE_ID_LLAMA_CPP}/bge-m3"),
    ] {
        let response = app
            .client
            .delete(app.url(&path))
            .bearer_auth(&app.admin)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let error = response.json::<Value>().await?;
        assert_eq!(error["code"], "resource_in_use", "{error}");
    }
    drop(_worker);
    app.server.shutdown().await?;
    Ok(())
}
