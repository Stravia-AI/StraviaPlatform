//! 真实 Vendor Wasm + Core Gateway/HTTP router + 隔离 SQLite + 回环上游：
//! Claude 线程拒绝或 Codex 本地连接失效时，宿主在同一次逻辑 attempt 内恢复。
//!
//! 前置：`task build:vendors:all`（读取 target/vendor-plugins-all）。上游、凭据均为假 fixture。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use stravia_admin::GatewayAdminExt;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request as AxumRequest, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tower::ServiceExt;

use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::data_paths::DataPaths;

use stravia_core::db::models::{CreateApiKey, CreateProviderRecord, UpsertOAuthCredential};

use stravia_core::provider_models::CreateManualProviderModel;
use stravia_core::proxy::server::create_router;

use crate::support::sqlite_fixture;
use crate::vendor_plugin_artifacts::install_distributed_vendor_plugin;

#[path = "../../crates/stravia-vendor-claudecode/tests/gateway/vendor_continuation_replay.rs"]
mod claudecode;
#[path = "../../crates/stravia-vendor-codex/tests/gateway/vendor_continuation_replay.rs"]
mod codex;
#[path = "../../crates/stravia-vendor-grok/tests/gateway/vendor_continuation_replay.rs"]
mod grok;
#[path = "../../crates/stravia-vendor-opencode-free/tests/gateway/vendor_continuation_replay.rs"]
mod opencode_free;

const COOLDOWN_MS: i64 = 400;

fn id(response: &Value) -> &str {
    response["id"].as_str().expect("response id")
}

fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

async fn attempt_statuses(gateway: &Gateway) -> anyhow::Result<Vec<(String, Option<String>)>> {
    gateway.admin().observation_flush().await?;
    let paths = DataPaths::new(&gateway.config.data_dir);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(paths.database())
                .read_only(true),
        )
        .await?;
    let rows = sqlx::query_as(
        "SELECT status, error_code FROM target_attempt_observations ORDER BY started_at, id",
    )
    .fetch_all(&pool)
    .await?;
    pool.close().await;
    Ok(rows)
}
async fn replay_project(gateway: &Gateway, route_id: &str) -> anyhow::Result<String> {
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Continuation replay project".into(),
            model_ids: vec![route_id.to_owned()],
            ..Default::default()
        })
        .await?;
    Ok(project.id)
}

async fn replay_token(gateway: &Gateway, project_id: &str, name: &str) -> anyhow::Result<String> {
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: name.into(),
            project_id: Some(project_id.to_owned()),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?;
    Ok(key.token)
}
