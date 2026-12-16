use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::CreateApiKey;
use tower::ServiceExt;

use super::*;
use crate::AdminMode;

async fn sqlite_app_fixture() -> anyhow::Result<(tempfile::TempDir, Gateway, axum::Router, String)>
{
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth.clone(), AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
    );
    let tokens = auth.login_native().await?;
    Ok((dir, gateway, app, tokens.access_token))
}

async fn send_json(
    app: &axum::Router,
    token: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = if let Some(payload) = body {
        req = req.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&payload)?)
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(req.body(body)?).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }))
    };
    Ok((status, json))
}

#[tokio::test]
async fn project_observability_and_stats_preserve_historical_attribution_after_key_reassignment()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture().await?;
    let pool = gw
        .sqlite_pool()
        .expect("sqlite fixture must expose sqlite pool")
        .clone();

    // Create two projects via admin API.
    let (status, proj_a) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Alpha Project" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let proj_a_id = proj_a["data"]["id"].as_str().unwrap().to_string();

    let (status, proj_b) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Beta Project" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let proj_b_id = proj_b["data"]["id"].as_str().unwrap().to_string();

    // Create API key assigned to Alpha Project.
    let key = gw
        .storage
        .api_keys()
        .expect("api_keys store")
        .create(CreateApiKey {
            key: None,
            name: "Movable Key".into(),
            project_id: Some(proj_a_id.clone()),
            rpm_limit: None,
            spend_limit: None,
            spend_reset_policy: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            expires_at: None,
        })
        .await?;

    let bucket_ms = 900_000_i64;
    let start_ms = (chrono::Utc::now().timestamp_millis() / bucket_ms) * bucket_ms;
    let end_ms = start_ms + bucket_ms;
    let now_ms = start_ms + 10_000;

    // Seed Interaction 1 + Run 1 + Turn 1 + Attempt 1 + Rejection 1 while key is in Alpha Project.
    {
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO interaction_observations
                (id, principal, api_key_id, api_key_name, project_id, project_name, root_id,
                 root_run_id, first_route_id, first_model_display_name, status, started_at,
                 last_active_at, last_event_sequence)
             VALUES
                ('int-alpha', ?, ?, 'Movable Key', ?, 'Alpha Project', 'int-alpha',
                 'run-alpha', 'route-gpt5', 'GPT-5', 'completed', ?, ?, 1)",
        )
        .bind(format!("api_key:{}", key.id))
        .bind(&key.id)
        .bind(&proj_a_id)
        .bind(now_ms - 2_000)
        .bind(now_ms - 1_880)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO inference_run_observations
                (id, interaction_id, ingress_protocol, route_id, model_display_name, status,
                 debug_enabled, started_at, last_active_at, finished_at, last_event_sequence)
             VALUES
                ('run-alpha', 'int-alpha', 'openai-chat', 'route-gpt5', 'GPT-5', 'completed',
                 0, ?, ?, ?, 2)",
        )
        .bind(now_ms - 2_000)
        .bind(now_ms - 1_880)
        .bind(now_ms - 1_880)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO model_turn_observations
                (id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name,
                 project_id, project_name, status, started_at, finished_at, last_event_sequence)
             VALUES
                ('turn-alpha', 'run-alpha', 'int-alpha', 'route-gpt5', 'GPT-5', ?, 'Movable Key',
                 ?, 'Alpha Project', 'completed', ?, ?, 3)",
        )
        .bind(&key.id)
        .bind(&proj_a_id)
        .bind(now_ms - 2_000)
        .bind(now_ms - 1_880)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO target_attempt_observations
                (id, model_turn_id, run_id, interaction_id, project_id, target_id, provider_id,
                 provider_name, upstream_model, protocol, status, input_tokens, output_tokens,
                 cache_read_tokens, started_at, finished_at, duration_ms, last_event_sequence,
                 billing_state, billing_usd_nanos)
             VALUES
                ('att-alpha', 'turn-alpha', 'run-alpha', 'int-alpha', ?, 't1', 'prov-1',
                 'OpenAI', 'gpt-5', 'openai_chat', 'completed', 100, 50, 0, ?, ?, 120, 4,
                 'charged', 2500)",
        )
        .bind(&proj_a_id)
        .bind(now_ms - 2_000)
        .bind(now_ms - 1_880)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO rejected_request_observations
                (id, occurred_at, method, path, ingress_protocol, stage, code, status_code,
                 debug_enabled, last_event_sequence, started_at, duration_ms, failure_json,
                 request_model, api_key_id, api_key_name, project_id, project_name)
             VALUES
                ('rej-alpha', ?, 'POST', '/v1/chat/completions', 'openai-chat', 'auth',
                 'forbidden', 403, 0, 5, ?, 5, '{\"message\":\"not allowed\"}', 'gpt-5',
                 ?, 'Movable Key', ?, 'Alpha Project')",
        )
        .bind(now_ms - 1_500)
        .bind(now_ms - 1_500)
        .bind(&key.id)
        .bind(&proj_a_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }

    // Reassign the API key from Alpha Project to Beta Project!
    let (status, updated_key) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/api-keys/{}", key.id),
        Some(json!({ "project_id": proj_b_id })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated_key["data"]["project_id"], json!(proj_b_id));

    // Seed Interaction 2 + Run 2 + Turn 2 + Attempt 2 while key is in Beta Project.
    {
        let mut tx = pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO interaction_observations
                (id, principal, api_key_id, api_key_name, project_id, project_name, root_id,
                 root_run_id, first_route_id, first_model_display_name, status, started_at,
                 last_active_at, last_event_sequence)
             VALUES
                ('int-beta', ?, ?, 'Movable Key', ?, 'Beta Project', 'int-beta',
                 'run-beta', 'route-claude4', 'Claude 4', 'completed', ?, ?, 6)",
        )
        .bind(format!("api_key:{}", key.id))
        .bind(&key.id)
        .bind(&proj_b_id)
        .bind(now_ms - 1_000)
        .bind(now_ms - 910)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO inference_run_observations
                (id, interaction_id, ingress_protocol, route_id, model_display_name, status,
                 debug_enabled, started_at, last_active_at, finished_at, last_event_sequence)
             VALUES
                ('run-beta', 'int-beta', 'openai-chat', 'route-claude4', 'Claude 4', 'completed',
                 0, ?, ?, ?, 7)",
        )
        .bind(now_ms - 1_000)
        .bind(now_ms - 910)
        .bind(now_ms - 910)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO model_turn_observations
                (id, run_id, interaction_id, route_id, model_display_name, api_key_id, api_key_name,
                 project_id, project_name, status, started_at, finished_at, last_event_sequence)
             VALUES
                ('turn-beta', 'run-beta', 'int-beta', 'route-claude4', 'Claude 4', ?, 'Movable Key',
                 ?, 'Beta Project', 'completed', ?, ?, 8)",
        )
        .bind(&key.id)
        .bind(&proj_b_id)
        .bind(now_ms - 1_000)
        .bind(now_ms - 910)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO target_attempt_observations
                (id, model_turn_id, run_id, interaction_id, project_id, target_id, provider_id,
                 provider_name, upstream_model, protocol, status, input_tokens, output_tokens,
                 cache_read_tokens, started_at, finished_at, duration_ms, last_event_sequence,
                 billing_state, billing_usd_nanos)
             VALUES
                ('att-beta', 'turn-beta', 'run-beta', 'int-beta', ?, 't1', 'prov-1',
                 'OpenAI', 'claude-4', 'openai_chat', 'completed', 300, 150, 0, ?, ?, 90, 9,
                 'charged', 7500)",
        )
        .bind(&proj_b_id)
        .bind(now_ms - 1_000)
        .bind(now_ms - 910)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }

    // 1. GET /api/v1/stats/projects returns BOTH projects with isolated historical stats!
    let (status, stats_projects) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/stats/projects?start_at={start_ms}&end_at={end_ms}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let rows = stats_projects["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "expected 2 project stats rows, got {rows:?}");
    let alpha_row = rows
        .iter()
        .find(|r| r["project_id"] == json!(proj_a_id))
        .expect("Alpha Project row missing");
    assert_eq!(alpha_row["project_name"], json!("Alpha Project"));
    assert_eq!(alpha_row["request_count"], json!(1));
    assert_eq!(alpha_row["total_input_tokens"], json!(100));
    assert_eq!(alpha_row["total_output_tokens"], json!(50));

    let beta_row = rows
        .iter()
        .find(|r| r["project_id"] == json!(proj_b_id))
        .expect("Beta Project row missing");
    assert_eq!(beta_row["project_name"], json!("Beta Project"));
    assert_eq!(beta_row["request_count"], json!(1));
    assert_eq!(beta_row["total_input_tokens"], json!(300));
    assert_eq!(beta_row["total_output_tokens"], json!(150));
    assert!(alpha_row.get("hourly_requests").is_none());

    // 已改绑的密钥不能将旧项目的小时请求转移到新项目。
    let day_start = end_ms - 86_400_000;
    let (status, day) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/stats/projects?start_at={day_start}&end_at={end_ms}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut hourly = [0; 24];
    hourly[23] = 1;
    for id in [&proj_a_id, &proj_b_id] {
        let row = day["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["project_id"] == json!(id))
            .unwrap();
        assert_eq!(row["hourly_requests"], json!(hourly));
        assert_eq!(row["request_count"], json!(1));
    }

    for (project, input, billed) in [
        (&proj_a_id, 100, "0.0000025"),
        (&proj_b_id, 300, "0.0000075"),
    ] {
        let (status, keys) = send_json(
            &app,
            &token,
            Method::GET,
            &format!(
                "/api/v1/stats/api-keys?start_at={start_ms}&end_at={end_ms}&project_id={project}"
            ),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let rows = keys["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["api_key_id"], key.id);
        assert_eq!(rows[0]["request_count"], 1);
        assert_eq!(rows[0]["total_input_tokens"], input);
        assert_eq!(rows[0]["billing"]["amount"], billed);
    }

    // 2. GET /api/v1/stats/overview?project_id=... and ?project_ids=...
    let (status, overview_a) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/stats/overview?start_at={start_ms}&end_at={end_ms}&project_id={proj_a_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview_a["data"]["total_requests"], json!(1));
    assert_eq!(overview_a["data"]["total_input_tokens"], json!(100));
    assert_eq!(overview_a["data"]["billing"]["amount"], "0.0000025");

    let (status, overview_b) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/stats/overview?start_at={start_ms}&end_at={end_ms}&project_ids={proj_b_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview_b["data"]["total_requests"], json!(1));
    assert_eq!(overview_b["data"]["total_input_tokens"], json!(300));

    // Mutual exclusion check: project_id + project_ids rejected with 400.
    let (status, _) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/stats/overview?start_at={start_ms}&end_at={end_ms}&project_id={proj_a_id}&project_ids={proj_b_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. GET /api/v1/stats/models?project_id=...
    let (status, models_a) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/stats/models?start_at={start_ms}&end_at={end_ms}&project_id={proj_a_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let models_a_arr = models_a["data"].as_array().unwrap();
    assert_eq!(models_a_arr.len(), 1);
    assert_eq!(models_a_arr[0]["model"], json!("GPT-5"));

    // 4. GET /api/v1/observations/interactions?project_id=...
    let (status, interactions_a) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/observations/interactions?start_at={start_ms}&end_at={end_ms}&project_id={proj_a_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let roots_a = interactions_a["data"]["roots"].as_array().unwrap();
    assert_eq!(roots_a.len(), 1);
    assert_eq!(roots_a[0]["id"], json!("int-alpha"));
    assert_eq!(
        roots_a[0]["interactions"][0]["project_id"],
        json!(proj_a_id)
    );

    let (status, interactions_b) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/observations/interactions?start_at={start_ms}&end_at={end_ms}&project_id={proj_b_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let roots_b = interactions_b["data"]["roots"].as_array().unwrap();
    assert_eq!(roots_b.len(), 1);
    assert_eq!(roots_b[0]["id"], json!("int-beta"));
    assert_eq!(
        roots_b[0]["interactions"][0]["project_id"],
        json!(proj_b_id)
    );

    // 5. GET /api/v1/observations/client-errors?project_id=... and /rejections?project_id=...
    let (status, ce_a) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/observations/client-errors?start_at={start_ms}&end_at={end_ms}&project_id={proj_a_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let ce_items = ce_a["data"]["items"].as_array().unwrap();
    assert_eq!(ce_items.len(), 1);
    assert_eq!(ce_items[0]["id"], json!("rej-alpha"));
    assert_eq!(ce_items[0]["project_id"], json!(proj_a_id));

    let (status, ce_b) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/observations/client-errors?start_at={start_ms}&end_at={end_ms}&project_id={proj_b_id}"
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(ce_b["data"]["items"].as_array().unwrap().is_empty());

    // 6. project_spend table attributes spend to each project via snapshot project_id.
    let spend_a: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(spent_usd_unconverted_nanos), 0) FROM project_spend WHERE project_id = ?",
    )
    .bind(&proj_a_id)
    .fetch_one(&pool)
    .await?;
    let spend_b: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(spent_usd_unconverted_nanos), 0) FROM project_spend WHERE project_id = ?",
    )
    .bind(&proj_b_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(spend_a, 2500);
    assert_eq!(spend_b, 7500);

    Ok(())
}

#[tokio::test]
async fn stage_a_upgraded_sqlite_database_boots_full_http_app_and_rejects_legacy_key_fields()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    {
        let root = stravia_core::data_paths::resolve_data_dir(dir.path())?;
        let paths = stravia_core::data_paths::DataPaths::new(&root);
        paths.prepare()?;
        std::fs::create_dir_all(paths.database_dir())?;
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(paths.database())
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        stravia_core::migrations::migrate_sqlite_through(&pool, Some(77)).await?;
        sqlx::query(
            "INSERT INTO models (id, model_id, display_name) VALUES ('route-1', 'gpt-5', 'GPT-5')",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO api_keys (id, token, name, allow_all_models, transparent_injection_enabled, transparent_injections, mcp_access_enabled)
             VALUES ('legacy-key', 'sk-legacy', 'Legacy App', 0, 1, '[\"web_search\"]', 0)",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO api_key_models (api_key_id, model_id) VALUES ('legacy-key', 'route-1')",
        )
        .execute(&pool)
        .await?;
        pool.close().await;
    }

    // Boot full Gateway + HTTP router on the v0077 database — migrations 0078..0082 run automatically.
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth.clone(), AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
    );
    let tokens = auth.login_native().await?;

    // GET /api/v1/projects includes Default + migrated 'Legacy App'.
    let (status, projects) = send_json(
        &app,
        &tokens.access_token,
        Method::GET,
        "/api/v1/projects",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let proj_arr = projects["data"].as_array().unwrap();
    assert!(proj_arr.iter().any(|p| p["id"] == json!("default")));
    assert!(proj_arr.iter().any(|p| p["name"] == json!("Legacy App")));

    // GET /api/v1/api-keys returns clean slimmed contract without legacy fields.
    let (status, keys) = send_json(
        &app,
        &tokens.access_token,
        Method::GET,
        "/api/v1/api-keys",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key_obj = keys["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == json!("legacy-key"))
        .expect("legacy-key must exist");
    for legacy_field in [
        "allow_all_models",
        "model_ids",
        "mcp_access_enabled",
        "transparent_injections",
    ] {
        assert!(
            key_obj.get(legacy_field).is_none(),
            "legacy field {legacy_field} must not appear in API key response"
        );
    }

    // POST /api/v1/api-keys rejects legacy fields.
    for payload in [
        json!({ "name": "Bad1", "allow_all_models": false }),
        json!({ "name": "Bad2", "model_ids": ["route-1"] }),
        json!({ "name": "Bad3", "mcp_access_enabled": true }),
        json!({ "name": "Bad4", "transparent_injections": ["web_search"] }),
    ] {
        let (status, _) = send_json(
            &app,
            &tokens.access_token,
            Method::POST,
            "/api/v1/api-keys",
            Some(payload),
        )
        .await?;
        assert!(
            status.is_client_error(),
            "expected 4xx for legacy field payload, got {status}"
        );
    }

    Ok(())
}
