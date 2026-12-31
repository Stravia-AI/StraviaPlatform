use super::*;

#[tokio::test]
async fn provider_operations_reject_project_scoped_admins() -> anyhow::Result<()> {
    use stravia_admin::identity::{AdminAuthorizer, AdminPrincipal, SingleAdminAuthorizer};
    let dir = tempfile::tempdir()?;
    let app = create_router_inner(
        memory_gateway(dir.path()).await?,
        None,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    )
    .layer(Extension(AdminPrincipal {
        user_id: "user".into(),
        session_id: "test".into(),
        username: None,
        roles: vec!["admin".into()],
        project_scopes: Some(vec!["default".into()]),
    }))
    .layer(Extension(
        Arc::new(SingleAdminAuthorizer) as Arc<dyn AdminAuthorizer>
    ));
    for (method, path, body) in [
        ("GET", "providers/p/models", ""),
        ("POST", "providers/p/model/prepare", r#"{"model_id":"m"}"#),
        ("POST", "providers/p/account-hold/links", ""),
        ("DELETE", "providers/p/model?model_id=m", ""),
        ("POST", "providers/p/models/actions/unpause-all", ""),
        ("GET", "providers/p/cost-plans", ""),
        ("POST", "providers/p/cost-plans", r#"{"basis":"none"}"#),
        ("GET", "provider-allowances", ""),
        ("POST", "provider-allowances/p/refresh", ""),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body))?;
        assert_eq!(
            app.clone().oneshot(request).await?.status(),
            StatusCode::FORBIDDEN,
            "{method} {path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn instance_window_denies_members_and_project_admins() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    for (role, scopes) in [("member", None), ("admin", Some(vec!["default".into()]))] {
        let principal = stravia_admin::identity::AdminPrincipal {
            user_id: "member".into(),
            session_id: "session".into(),
            username: None,
            roles: vec![role.into()],
            project_scopes: scopes,
        };
        let response = operations()
            .build()?
            .0
            .with_state(gateway.clone())
            .layer(Extension(principal))
            .oneshot(Request::get("/instance-window").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    Ok(())
}

#[tokio::test]
async fn status_reports_the_running_server_version() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let response = create_unprotected_router(gateway)
        .oneshot(Request::get("/api/v1/status").body(Body::empty())?)
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["status"], "running");
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    Ok(())
}

#[tokio::test]
async fn account_preferences_require_admin_and_bind_updates_to_current_owner() -> anyhow::Result<()>
{
    use serde_json::{Value, json};

    let dir = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(dir.path()).await?;
    let path = "/api/v1/account/preferences";
    let image_path = "/api/v1/account/preferences/background";
    let auth = format!("Bearer {token}");
    for request in [
        Request::get(path),
        Request::put(path),
        Request::get(image_path),
    ] {
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let get = |uri: &'static str| {
        let app = app.clone();
        let request = Request::get(uri).header("authorization", &auth);
        async move {
            let response = app.oneshot(request.body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let bytes = to_bytes(response.into_body(), usize::MAX).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
        }
    };
    let put = |payload: Value| {
        let request = Request::put(path)
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        app.clone().oneshot(request)
    };
    let initial = get(path).await?;
    let owner = initial["data"]["owner"].as_str().unwrap();
    assert_eq!(get(image_path).await?, json!({"data": null}));
    let wrong = put(json!({"owner":"someone-else", "theme":"light"})).await?;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let upload = json!({
        "owner": owner, "background":"custom", "locale":"zh-CN", "number_scale":"international",
        "custom": {"previous":null, "value":{
            "revision":"v1", "name":"pic", "position":5, "highlight":10,
            "image":{"mime":"image/png", "data":png}
        }}
    });
    // Cross the default JSON limit without constructing a multi-megabyte PNG.
    let padded = |uri: &str, payload: &Value| {
        let mut body = " ".repeat(2 * 1024 * 1024);
        body.push_str(&payload.to_string());
        let request = Request::put(uri)
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        app.clone().oneshot(request)
    };
    let generic = padded("/api/v1/settings/example", &json!({"value":"x"})).await?;
    assert_eq!(generic.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let response = padded(path, &upload).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, json!({"ok":true}));
    assert_eq!(put(upload).await?.status(), StatusCode::CONFLICT);
    let metadata = get(path).await?;
    assert_eq!(metadata["data"]["locale"], "zh-CN");
    assert_eq!(metadata["data"]["number_scale"], "international");
    assert!(metadata["data"]["custom"].get("image").is_none());
    assert_eq!(
        get(image_path).await?,
        json!({
            "data":{"owner":owner, "revision":"v1", "mime":"image/png", "data":png}
        })
    );
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn desktop_cli_tools_reject_native_sessions_and_read_the_current_project()
-> anyhow::Result<()> {
    use serde_json::{Value, from_value, json};
    let directory = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(directory.path()).await?;
    for endpoint in [
        "authorize",
        "device/code",
        "device/token",
        "device/verify",
        "device/authorize",
    ] {
        let request = Request::post(format!("/api/v1/cli/{endpoint}")).body(Body::empty())?;
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{endpoint}");
    }
    let token = desktop_cli_token(&gateway, &native).await?;
    for (endpoint, command) in [
        ("v2/catalog", "project_list"),
        ("projects/default/commands", "read"),
    ] {
        for (bearer, status) in [
            (&native, StatusCode::UNAUTHORIZED),
            (&token, StatusCode::OK),
        ] {
            let request = Request::get(format!("/api/v1/cli/{endpoint}"))
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), status);
            if status == StatusCode::OK {
                assert_eq!(response.headers()["cache-control"], "private, no-cache");
                let etag = &response.headers()["etag"];
                assert!(etag.to_str()?.starts_with('"'));
                let cached = app
                    .clone()
                    .oneshot(
                        Request::get(format!("/api/v1/cli/{endpoint}"))
                            .header("authorization", format!("Bearer {token}"))
                            .header("if-none-match", etag)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
                assert_eq!(cached.headers()["etag"], etag);
                assert!(to_bytes(cached.into_body(), 0).await?.is_empty());
                let catalog: Value = serde_json::from_slice(
                    &to_bytes(response.into_body(), 4 * 1024 * 1024).await?,
                )?;
                assert_eq!(catalog["version"], 2);
                assert!(
                    catalog["commands"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["path"] == command || entry["operation_id"] == command)
                );
            }
        }
    }
    let path = "/api/v1/cli/projects/default/tools";
    let list = |token: &str| {
        Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
    };
    assert_eq!(
        app.clone().oneshot(list(&native)?).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    gateway
        .admin()
        .update_project_web_fetch_override(
            "default",
            from_value(json!({
                "mode":"override", "config":{"enabled":true}
            }))?,
        )
        .await?;
    let response = app.clone().oneshot(list(&token)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["tools"][0]["name"], "StraviaRead");
    let response = app
        .oneshot(
            Request::post(format!("{path}/StraviaRead"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"arguments":{"path":"http://127.0.0.1/"}}"#))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(result["project_id"], "default");
    assert_eq!(result["structured_content"]["error"]["code"], "read_failed");
    Ok(())
}

#[tokio::test]
async fn cli_step_up_reveal_and_catalog() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    use std::sync::Mutex;
    #[derive(Clone, Default)]
    struct Audit(Arc<Mutex<String>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Audit {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == "stravia::audit" {
                let mut log = self.0.lock().unwrap();
                event.record(
                    &mut |_: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        log.push_str(&format!("{value:?}"))
                    },
                );
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    let log = Audit::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));
    let call = async |method: &str,
                      path: &str,
                      bearer: &str,
                      body: Option<Value>,
                      approval: Option<&str>|
           -> anyhow::Result<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json");
        if let Some(approval) = approval {
            request = request.header("x-stravia-approval", approval);
        }
        let response = app
            .clone()
            .oneshot(request.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))?)
            .await?;
        let status = response.status();
        if status == StatusCode::OK {
            assert_eq!(
                response.headers()["cache-control"],
                if path.starts_with("/cli/v2/catalog") {
                    "private, no-cache"
                } else {
                    "no-store"
                }
            );
        }
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        Ok((
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)?
            },
        ))
    };
    let (_, catalog) = call("GET", "/cli/v2/catalog", &token, None, None).await?;
    assert_eq!(catalog["version"], 2);
    let commands = catalog["commands"].as_array().unwrap();
    let (_, thin) = call("GET", "/cli/v2/catalog?schemas=none", &token, None, None).await?;
    assert!(thin.pointer("/components/schemas").is_none());
    assert_eq!(thin["commands"], catalog["commands"]);
    for id in ["oauth_status", "connect_clients_preview"] {
        let entry = commands.iter().find(|e| e["operation_id"] == id).unwrap();
        assert_eq!(entry["secret_output"], false);
        assert!(!entry["summary"].as_str().unwrap().is_empty());
    }
    let stats = commands
        .iter()
        .find(|e| e["operation_id"] == "stats_workers")
        .unwrap();
    let help = stats["params"][0]["description"].as_str().unwrap();
    assert!(help.contains("milliseconds") && help.contains("15-minute"));
    let (_, one) = call(
        "GET",
        "/cli/v2/catalog?operation=api_key_create",
        &token,
        None,
        None,
    )
    .await?;
    assert_eq!(one["commands"].as_array().unwrap().len(), 1);
    assert_eq!(one["commands"][0]["operation_id"], "api_key_create");
    let schemas = one["components"]["schemas"].as_object().unwrap();
    assert!(schemas.contains_key("IssuedKeyResult") && schemas.contains_key("IssuedKey"));
    assert!(schemas.len() * 5 < catalog["components"]["schemas"].as_object().unwrap().len());
    assert_eq!(
        call(
            "GET",
            "/cli/v2/catalog?operation=unknown",
            &token,
            None,
            None
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    for id in [
        "observation_events",
        "observation_interaction_live",
        "observation_debug",
        "observation_debug_clear",
        "observation_history_clear",
        "observation_platform_error_list",
        "observation_platform_error_detail",
        "observation_platform_error_bundle",
        "observation_interaction_bundle",
        "observation_rejection_bundle",
    ] {
        assert!(
            commands
                .iter()
                .any(|c| c["command_path"][0] == "logs" && c["operation_id"] == id)
        );
    }
    for command in commands.iter().filter(|c| c["command_path"][0] == "logs") {
        let action = match command["operation_id"].as_str().unwrap() {
            "observation_debug_clear" | "observation_history_clear" => "delete",
            "observation_interaction_bundle"
            | "observation_rejection_bundle"
            | "observation_platform_error_bundle" => "manage_security",
            _ => "read",
        };
        assert_eq!(command["permissions"][0]["action"], action);
        assert_eq!(command["secret_output"], action == "manage_security");
        let codes = command["error_codes"].as_array().unwrap();
        assert!(codes.iter().any(|code| code == "admin_entry_forbidden"));
        assert_eq!(
            codes.iter().any(|code| code == "OPERATION_COMMITTED"),
            action != "read"
        );
    }
    assert!(catalog.get("transitional_commands").is_none());
    for (name, operation_id) in [
        ("spend", "user_quota_spend_get"),
        ("set-spend", "user_quota_spend_update"),
        ("reset-spend", "user_quota_spend_reset"),
        ("rpm", "user_quota_rpm_get"),
        ("set-rpm", "user_quota_rpm_update"),
    ] {
        assert!(
            commands
                .iter()
                .any(|c| c["command_path"] == json!(["quota", name])
                    && c["operation_id"] == operation_id)
        );
    }
    assert!(commands.iter().all(|c| c["operation_id"].is_string()
        && !c["path_template"].as_str().unwrap().starts_with("/cli/")));
    let reveal = commands
        .iter()
        .find(|c| c["operation_id"] == "api_key_reveal")
        .unwrap();
    assert_eq!(reveal["guard"], "step_up_approval");
    assert_eq!(reveal["secret_output"], true);
    assert_eq!(reveal["method"], "POST");
    assert_eq!(reveal["cli_auth_supported"], true);
    assert!(
        commands
            .iter()
            .filter(|c| c["operation_id"] != "api_key_reveal")
            .all(|c| c["cli_auth_supported"] == true)
    );
    let entry = |id: &str| commands.iter().find(|c| c["operation_id"] == id).unwrap();
    assert_eq!(entry("worker_switch_remote")["guard"], "confirm");
    assert_eq!(entry("worker_switch_remote")["cli_auth_supported"], true);
    assert_eq!(entry("provider_test")["request_body_required"], false);
    assert_eq!(entry("api_key_create")["request_body_required"], true);
    for (id, code) in [
        ("api_key_create", "API_KEY_NAME_CONFLICT"),
        ("api_key_update", "INVALID_KEY_PATCH"),
        ("project_create", "PROJECT_NAME_CONFLICT"),
        ("api_key_reveal", "STEP_UP_REQUIRED"),
        ("route_bind_batch", "PROVIDER_MODEL_NOT_FOUND"),
        ("route_bind_batch", "PROVIDER_NOT_FOUND"),
        ("oauth_refresh_token", "AUTH_REFRESH_TOKEN_REQUIRED"),
        ("oauth_refresh_token", "AUTH_REFRESH_TOKEN_NOT_SUPPORTED"),
        (
            "provider_model_restore_sync",
            "PROVIDER_MODEL_FIELD_NOT_PINNED",
        ),
    ] {
        assert!(
            entry(id)["error_codes"]
                .as_array()
                .unwrap()
                .contains(&json!(code))
        );
    }
    assert!(
        catalog
            .pointer(
                reveal["response_schema"]["$ref"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches('#')
            )
            .is_some()
    );
    let (_, key) = call(
        "POST",
        "/api-keys?project_id=default",
        &token,
        Some(json!({"name":"approval"})),
        None,
    )
    .await?;
    let id = key["data"]["id"].as_str().unwrap();
    let secret = key["data"]["key"].as_str().unwrap();
    let url = format!("/api-keys/{id}/reveal");
    let (status, missing) = call("POST", &url, &token, None, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        missing["params"]["approval_path"],
        "/api/v1/cli/v2/approvals"
    );
    let (_, start) = call(
        "POST",
        "/cli/v2/approvals",
        &token,
        Some(json!({"operation_id":"api_key_reveal","target_key":id})),
        None,
    )
    .await?;
    let path = format!("/cli/v2/approvals/{}", start["id"].as_str().unwrap());
    let credential = start["credential"].as_str().unwrap();
    let (_, summary) = call("GET", &path, &native, None, None).await?;
    assert_eq!(summary["target_key"], id);
    assert!(!summary.to_string().contains(secret) && !summary.to_string().contains(credential));
    let decision = Some(json!({"approved":true}));
    assert_eq!(
        call("POST", &path, &token, decision.clone(), None).await?.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call("POST", &url, &token, None, Some(credential)).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call("POST", &path, &native, decision, None).await?.0,
        StatusCode::NO_CONTENT
    );
    let (_, state) = call("GET", &format!("{path}/status"), &token, None, None).await?;
    assert_eq!(state["status"], "approved");
    for (suffix, body) in [
        ("?project_id=default", None),
        ("?unknown=1", None),
        ("", Some(json!({"key":secret}))),
    ] {
        let (status, error) = call(
            "POST",
            &format!("{url}{suffix}"),
            &token,
            body,
            Some(credential),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!error.to_string().contains(secret));
    }
    // 隔离库中只使密钥关联读取失败，不影响用户、项目或 CLI 鉴权。
    let request = |target: &str| Some(json!({"operation_id":"api_key_reveal","target_key":target}));
    assert_eq!(
        call(
            "POST",
            "/cli/v2/approvals",
            &token,
            request("missing"),
            None
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    let pool = gateway.sqlite_pool().unwrap();
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE api_key_spend RENAME TO unavailable_spend")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for (path, body, approval) in [
        ("/cli/v2/approvals", request(id), None),
        (url.as_str(), None, Some(credential)),
    ] {
        let (status, error) = call("POST", path, &token, body, approval).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["code"], "STORAGE_ERROR");
        assert_eq!(error["commit_state"], "none");
        assert!(
            !error.to_string().contains("api_key_spend") && !error.to_string().contains(secret)
        );
    }
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE unavailable_spend RENAME TO api_key_spend")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // 预检读取失败未消费凭据，恢复后仍只能执行一次。
    let (a, b) = tokio::join!(
        call("POST", &url, &token, None, Some(credential)),
        call("POST", &url, &token, None, Some(credential))
    );
    let mut responses = [a?, b?];
    responses.sort_by_key(|r| r.0);
    assert_eq!(responses[0].0, StatusCode::OK);
    assert!(responses[0].1["data"]["key"] == secret);
    assert_eq!(responses[1].0, StatusCode::FORBIDDEN);
    let audit = log.0.lock().unwrap();
    assert!(audit.contains("consumed") && audit.contains("rejected") && audit.contains(id));
    assert!(!audit.contains(secret) && !audit.contains(credential) && !audit.contains(&token));
    Ok(())
}

#[tokio::test]
async fn performance_export_requires_admin_and_clears_session_after_debug_is_disabled()
-> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    assert!(stravia_core::performance::init_metrics());
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway.clone(), auth.clone());

    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/performance/snapshot").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let denied_timeline = app
        .clone()
        .oneshot(Request::get("/api/v1/performance/timeline").body(Body::empty())?)
        .await?;
    assert_eq!(denied_timeline.status(), StatusCode::UNAUTHORIZED);
    let denied_archive = app
        .clone()
        .oneshot(Request::get("/api/v1/performance/export").body(Body::empty())?)
        .await?;
    assert_eq!(denied_archive.status(), StatusCode::UNAUTHORIZED);

    let _ = gateway.admin().set_performance_recording(true, None);
    let subscriber =
        tracing_subscriber::registry().with(stravia_core::performance::PerformanceLayer);
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::span!(
            target: "stravia::perf",
            tracing::Level::INFO,
            "test.admin_export",
            status = tracing::field::Empty,
            secret = "must not leak",
        );
        let guard = span.enter();
        span.record("status", "completed");
        drop(guard);
        drop(span);
    });
    let tokens = auth.login_native().await?;
    let request = |path| {
        Request::get(path)
            .header("authorization", format!("Bearer {}", tokens.access_token))
            .body(Body::empty())
    };
    let removed = app
        .clone()
        .oneshot(request("/api/v1/performance/metrics")?)
        .await?;
    assert_eq!(removed.status(), StatusCode::NOT_FOUND);
    let exported = app
        .clone()
        .oneshot(request("/api/v1/performance/snapshot")?)
        .await?;
    assert_eq!(exported.status(), StatusCode::OK);
    assert_eq!(exported.headers()["cache-control"], "no-store");
    assert_eq!(exported.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        exported.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = String::from_utf8(to_bytes(exported.into_body(), usize::MAX).await?.to_vec())?;
    assert!(body.contains("stravia_operation_duration_seconds_bucket{"));
    assert!(body.contains("operation=\"test.admin_export\""));

    let timeline = app
        .clone()
        .oneshot(request("/api/v1/performance/timeline")?)
        .await?;
    assert_eq!(timeline.status(), StatusCode::OK);
    assert_eq!(timeline.headers()["content-type"], "application/json");
    assert_eq!(timeline.headers()["cache-control"], "no-store");
    assert_eq!(timeline.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        timeline.headers()["content-disposition"],
        "attachment; filename=\"stravia-performance-trace.json\""
    );
    let timeline_body = to_bytes(timeline.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&timeline_body)?;
    assert!(json["traceEvents"].is_array());
    assert_eq!(json["displayTimeUnit"], "ms");
    assert!(json["metadata"]["capacity"]["completed"].is_number());
    let event = json["traceEvents"]
        .as_array()
        .and_then(|events| {
            events
                .iter()
                .find(|event| event["name"] == "test.admin_export")
        })
        .expect("finished span is downloadable during its Debug session");
    assert_eq!(event["ph"], "X");
    assert_eq!(event["args"]["status"], "completed");
    assert!(event["ts"].is_number());
    assert!(event["dur"].is_number());
    assert!(!String::from_utf8(timeline_body.to_vec())?.contains("must not leak"));

    let archive = app
        .clone()
        .oneshot(request("/api/v1/performance/export")?)
        .await?;
    assert_eq!(archive.status(), StatusCode::OK);
    assert_eq!(archive.headers()["content-type"], "application/zip");
    assert_eq!(archive.headers()["cache-control"], "no-store");
    assert_eq!(archive.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        archive.headers()["content-disposition"],
        "attachment; filename=\"stravia-performance.zip\""
    );
    let manifest = archive.headers()["x-stravia-archive-entries"]
        .to_str()?
        .to_owned();
    let archive_body = to_bytes(archive.into_body(), usize::MAX).await?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive_body.to_vec()))?;
    let mut names = archive
        .file_names()
        .map(|name| name.map(|name| name.into_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    assert_eq!(manifest, names.join(","));
    assert_eq!(
        names,
        [
            "stravia-performance-metrics.prom",
            "stravia-performance-trace.json"
        ]
    );
    let mut archived_metrics = String::new();
    let mut entry = archive.by_name("stravia-performance-metrics.prom")?;
    assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
    std::io::Read::read_to_string(&mut entry, &mut archived_metrics)?;
    drop(entry);
    assert!(archived_metrics.contains("operation=\"test.admin_export\""));
    let mut archived_timeline = String::new();
    let mut entry = archive.by_name("stravia-performance-trace.json")?;
    assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
    std::io::Read::read_to_string(&mut entry, &mut archived_timeline)?;
    drop(entry);
    assert!(!archived_timeline.contains("must not leak"));
    let archived_timeline: serde_json::Value = serde_json::from_str(&archived_timeline)?;
    assert_eq!(archived_timeline["displayTimeUnit"], "ms");
    assert!(
        archived_timeline["traceEvents"]
            .as_array()
            .is_some_and(|events| events
                .iter()
                .any(|event| event["name"] == "test.admin_export" && event["ph"] == "X"))
    );

    let disabled = app
        .clone()
        .oneshot(
            Request::put("/api/v1/performance/recording")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":false}"#))?,
        )
        .await?;
    assert_eq!(disabled.status(), StatusCode::OK);
    let cleared = app
        .clone()
        .oneshot(request("/api/v1/performance/timeline")?)
        .await?;
    assert_eq!(cleared.status(), StatusCode::OK);
    let cleared: serde_json::Value =
        serde_json::from_slice(&to_bytes(cleared.into_body(), usize::MAX).await?)?;
    assert_eq!(cleared["traceEvents"], serde_json::json!([]));
    assert_eq!(cleared["metadata"]["active_spans"], 0);
    assert_eq!(cleared["metadata"]["resource_sample_count"], 0);
    let metrics = app
        .oneshot(request("/api/v1/performance/snapshot")?)
        .await?;
    assert_eq!(metrics.status(), StatusCode::OK);
    let metrics = String::from_utf8(to_bytes(metrics.into_body(), usize::MAX).await?.to_vec())?;
    assert!(metrics.contains("operation=\"test.admin_export\""));
    for sample in [
        "stravia_rpm_reject_total{event=\"provider\"}",
        "stravia_rpm_queue_outcome_total{event=\"full\"}",
        "stravia_fresh_soft_waterline_spill_total",
        "stravia_affiliated_routing_total{event=\"hit\"}",
        "stravia_peak_ewma_switch_total",
        "stravia_peak_ewma_probe_total",
    ] {
        assert!(metrics.contains(&format!("{sample} 0\n")), "{sample}");
        assert!(
            archived_metrics.contains(&format!("{sample} 0\n")),
            "{sample}"
        );
    }
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn update_http_projects_cached_urls_and_preserves_markdown() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let app = create_unprotected_router(gateway.clone());
    // 无候选时 notes 返回空列表，不依赖更新源或调试构建中禁用的公网检查。
    let notes = app
        .clone()
        .oneshot(Request::get("/api/v1/updates/notes").body(Body::empty())?)
        .await?;
    assert_eq!(notes.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(notes.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"]["entries"], serde_json::json!([]));
    let markdown = "Support Bearer token forwarding. See https://docs.example.test/guide#usage";
    let state = serde_json::json!({"available_update":{
        "version":"999.0.0", "published_at":"2025-01-01T00:00:00Z", "notes":markdown,
        "release_url":"https://test:placeholder@updates.example.test//release?sig=placeholder#private", "manifest_url":"", "download_available":false,"download_error":"placeholder"
    }});
    gateway
        .storage
        .settings()
        .set("product_update_state", &state.to_string())
        .await?;
    let response = app
        .oneshot(Request::get("/api/v1/updates").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    let offer = &body["data"]["available_update"];
    assert_eq!(
        offer["release_url"],
        "https://updates.example.test//release"
    );
    assert_eq!(offer["download_error"], "Download unavailable.");
    assert_eq!(offer["notes"], markdown);
    Ok(())
}

#[tokio::test]
async fn update_routes_expose_instance_state_and_exact_skip_version() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let storage = gateway.storage.clone();
    let app = create_unprotected_router(gateway);

    let initial = app
        .clone()
        .oneshot(Request::get("/api/v1/updates").body(Body::empty())?)
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    let body = to_bytes(initial.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let expected_default_channel = if env!("CARGO_PKG_VERSION")
        .split('+')
        .next()
        .is_some_and(|version| version.contains('-'))
    {
        "beta"
    } else {
        "release"
    };
    assert_eq!(json["data"]["check_status"], "idle");
    assert_eq!(json["data"]["channel"], expected_default_channel);
    assert_eq!(json["data"]["download_supported"], false);

    let channel_changed = app
        .clone()
        .oneshot(
            Request::put("/api/v1/updates/channel")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"revision":0,"channel":"beta"}"#))?,
        )
        .await?;
    assert_eq!(channel_changed.status(), StatusCode::OK);
    let body = to_bytes(channel_changed.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["data"]["channel"], "beta");
    assert_eq!(
        storage.settings().get("product_update_channel").await?,
        Some("beta".to_string())
    );
    let sources_in_beta = app
        .clone()
        .oneshot(Request::get("/api/v1/plugin-sources").body(Body::empty())?)
        .await?;
    assert_eq!(sources_in_beta.status(), StatusCode::OK);
    let body = to_bytes(sources_in_beta.into_body(), usize::MAX).await?;
    let sources_json: serde_json::Value = serde_json::from_slice(&body)?;
    let official_source = sources_json["data"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["official"] == true))
        .expect("official plugin source should exist");
    let official_id = official_source["id"].as_str().unwrap().to_string();
    assert_eq!(official_source["include_prerelease"], true);

    let official_patch_denied = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/v1/plugin-sources/{official_id}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"include_prerelease":false}"#))?,
        )
        .await?;
    assert_eq!(official_patch_denied.status(), StatusCode::BAD_REQUEST);

    let invalid_channel = app
        .clone()
        .oneshot(
            Request::put("/api/v1/updates/channel")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"revision":0,"channel":"nightly"}"#))?,
        )
        .await?;
    assert_eq!(invalid_channel.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let direct_setting = app
        .clone()
        .oneshot(
            Request::put("/api/v1/settings/product_update_channel")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"value":"release"}"#))?,
        )
        .await?;
    assert_eq!(direct_setting.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        storage.settings().get("product_update_channel").await?,
        Some("beta".to_string())
    );

    let channel_restored = app
        .clone()
        .oneshot(
            Request::put("/api/v1/updates/channel")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"revision":1,"channel":"release"}"#))?,
        )
        .await?;
    assert_eq!(channel_restored.status(), StatusCode::OK);
    let body = to_bytes(channel_restored.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["data"]["channel"], "release");
    let sources_in_release = app
        .clone()
        .oneshot(Request::get("/api/v1/plugin-sources").body(Body::empty())?)
        .await?;
    assert_eq!(sources_in_release.status(), StatusCode::OK);
    let body = to_bytes(sources_in_release.into_body(), usize::MAX).await?;
    let sources_json: serde_json::Value = serde_json::from_slice(&body)?;
    let official_source = sources_json["data"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["official"] == true))
        .expect("official plugin source should exist");
    assert_eq!(official_source["include_prerelease"], false);

    for (revision, mode) in [(2, "automatic"), (3, "manual")] {
        let checked = app
            .clone()
            .oneshot(
                Request::post("/api/v1/updates/check")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":{revision},"mode":"{mode}"}}"#
                    )))?,
            )
            .await?;
        assert_eq!(checked.status(), StatusCode::OK);
        let body = to_bytes(checked.into_body(), usize::MAX).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(json["data"]["check_status"], "error");
        assert_eq!(
            json["data"]["last_failure"]["code"],
            "UPDATE_CHECK_DISABLED"
        );
    }

    let skipped = app
        .clone()
        .oneshot(
            Request::put("/api/v1/updates/skipped-version")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"revision":4,"version":"1.2.3"}"#))?,
        )
        .await?;
    assert_eq!(skipped.status(), StatusCode::OK);
    assert_eq!(
        storage
            .settings()
            .get("product_update_skipped_version")
            .await?,
        Some("1.2.3".to_string())
    );

    let other_data_dir = tempfile::tempdir()?;
    let other_gateway = memory_gateway(other_data_dir.path()).await?;
    assert_eq!(
        other_gateway
            .storage
            .settings()
            .get("product_update_skipped_version")
            .await?,
        None
    );

    let cleared = app
        .oneshot(
            Request::put("/api/v1/updates/skipped-version")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"revision":5,"version":null}"#))?,
        )
        .await?;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(
        storage
            .settings()
            .get("product_update_skipped_version")
            .await?,
        Some(String::new())
    );
    Ok(())
}

#[tokio::test]
async fn corrupt_proxy_is_a_server_failure_without_credentials() -> anyhow::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let gw = memory_gateway(dir.path()).await?;
    let marker = "proxy-fixture-placeholder";
    let value = json!({"proxies": [{
        "id": "local", "name": "fixture", "url": format!("http://example:{marker}@[invalid")
    }]});
    gw.storage()
        .settings()
        .set("outbound_proxy", &value.to_string())
        .await?;
    let app = create_unprotected_router(gw);
    let path = "/api/v1/settings/outbound_proxy";
    let change = json!({
        "revision": 0,
        "setting": {
            "key": "outbound_proxy",
            "value": {"proxies": [{
                "id": "local", "name": "fixture", "url": "http://localhost/", "keep_credentials": true
            }]}
        }
    });
    for request in [
        Request::get(path).body(Body::empty())?,
        Request::put(path)
            .header("content-type", "application/json")
            .body(Body::from(change.to_string()))?,
    ] {
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), 500);
        let body = to_bytes(response.into_body(), 4096).await?;
        assert!(!String::from_utf8_lossy(&body).contains(marker));
    }
    Ok(())
}

#[tokio::test]
async fn corrupt_setting_is_a_server_failure() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = memory_gateway(dir.path()).await?;
    gw.storage()
        .settings()
        .set("log_retention_days", "broken")
        .await?;
    let response = create_unprotected_router(gw)
        .oneshot(Request::get("/api/v1/settings/log_retention_days").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), 500);
    Ok(())
}

#[tokio::test]
async fn settings_typed_round_trip_and_reserved_keys() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    stravia_core::test_support::enable_shared_test_cache();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let app = create_unprotected_router(gateway.clone());
    for key in [
        "outbound_proxy",
        "rpm_admission",
        "artifact_settings",
        "log_retention_days",
        "reversible_redaction_enabled",
        "platform_tool_display",
        "update_proxy_mode",
    ] {
        let path = format!("/api/v1/settings/{key}");
        let response = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        let result: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        let mut current = result["data"].clone();
        assert_eq!(current["setting"]["key"], key, "{result}");
        if key == "outbound_proxy" {
            current["setting"]["value"] = serde_json::json!({"proxies":[{"id":"p","name":"local","url":"http://probeuser:probepass@localhost:1234"}]});
        }
        let put = |body: serde_json::Value| {
            app.clone().oneshot(
                Request::put(&path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        let response = put(current.clone()).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(status, StatusCode::OK, "{key}: {bytes:?}");
        assert!(!String::from_utf8_lossy(&bytes).contains("probeuser"));
        assert!(!String::from_utf8_lossy(&bytes).contains("probepass"));
        if key == "artifact_settings" {
            let mut body: serde_json::Value = serde_json::from_slice(&bytes)?;
            let value = &mut body["data"]["setting"]["value"];
            value["client_base_url"] = serde_json::json!("http://127.0.0.1:1234");
            value["s3"] = serde_json::json!({"endpoint":"https://OBJECTS.example:443","region":"local","bucket":"private","access_key_id":"fixture-id","secret_access_key":"fixture-secret","session_token":"fixture-session"});
            let response = put(body["data"].take()).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let mut body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 8192).await?)?;
            let value = &mut body["data"]["setting"]["value"];
            assert_eq!(value["client_base_url"], "http://127.0.0.1:1234");
            assert_eq!(value["s3"]["endpoint"], "https://objects.example");
            assert!(!value.to_string().contains("fixture-"));
            value["s3"]["credentials_expires_at"] = serde_json::json!(4102444800000i64);
            let revision = body["data"]["revision"].as_u64().unwrap();
            for endpoint in [
                "https://objects.example?x=1",
                "https://objects.example#frag",
                "https://user:pass@objects.example",
            ] {
                let mut invalid = body["data"].clone();
                invalid["setting"]["value"]["s3"]["endpoint"] = serde_json::json!(endpoint);
                assert_eq!(put(invalid).await?.status(), StatusCode::BAD_REQUEST);
                assert_eq!(gateway.admin().setting_revision(key).await?, revision);
            }
            let response = put(body["data"].take()).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let saved: serde_json::Value =
                serde_json::from_str(&gateway.admin().get_setting(key).await?.unwrap())?;
            assert_eq!(saved["s3"]["endpoint"], "https://OBJECTS.example:443");
            assert_eq!(saved["s3"]["credentials_expires_at"], 4102444800000i64);
            assert_eq!(saved["s3"]["session_token"], "fixture-session");
            let mut exact: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 8192).await?)?;
            exact["data"]["setting"]["value"]["s3"]["endpoint"] = saved["s3"]["endpoint"].clone();
            assert_eq!(put(exact["data"].take()).await?.status(), StatusCode::OK);
        }
        if current["setting"]["value"].is_object() {
            current["setting"]["value"] =
                serde_json::json!(current["setting"]["value"].to_string());
            assert_eq!(
                put(current).await?.status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }
    for key in [
        "web_search_config",
        "media_generation_config",
        "media-generation",
        "account_preferences",
        "custom_currency",
        "platform_llm_config",
        "product_update_channel",
        "%6futbound_proxy",
    ] {
        let result = app
            .clone()
            .oneshot(
                Request::put(format!("/api/v1/settings/{key}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"revision":0,"setting":{"key":"platform_tool_display","value":"off"}}"#,
                    ))?,
            )
            .await?;
        assert_eq!(result.status(), StatusCode::BAD_REQUEST);
    }
    let pool = gateway.sqlite_pool().unwrap();
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE settings RENAME TO unavailable_settings")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for (request, body) in [
        (
            Request::put("/api/v1/updates/channel"),
            r#"{"channel":"beta","revision":0}"#,
        ),
        (
            Request::post("/api/v1/settings/outbound-proxy/probe"),
            r#"{"proxy_mode":"missing"}"#,
        ),
    ] {
        let result = app
            .clone()
            .oneshot(
                request
                    .header("content-type", "application/json")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(result.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    let result = app
        .oneshot(Request::get("/api/v1/settings/log_retention_days").body(Body::empty())?)
        .await?;
    assert_eq!(result.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE unavailable_settings RENAME TO settings")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn desktop_cli_oauth_reads_status_but_cannot_access_console_only_routes() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let (gateway, app, native_token) = contents_fixture(dir.path()).await?;
    let cli_token = desktop_cli_token(&gateway, &native_token).await?;
    let cli_auth = format!("Bearer {cli_token}");
    let native_auth = format!("Bearer {native_token}");

    let anonymous = app
        .clone()
        .oneshot(Request::get("/api/v1/status").body(Body::empty())?)
        .await?;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let cli_status = app
        .clone()
        .oneshot(
            Request::get("/api/v1/status")
                .header("authorization", &cli_auth)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(cli_status.status(), StatusCode::OK);
    assert_eq!(cli_status.headers()["cache-control"], "no-store");
    let status_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(cli_status.into_body(), 4096).await?)?;
    assert_eq!(status_json["status"], "running");

    // 仅限控制台原生会话的设备与二次审批入口必须拒绝 CLI OAuth 令牌。
    for path in ["/api/v1/cli/devices", "/api/v1/cli/v2/approvals/pending"] {
        let cli_denied = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("authorization", &cli_auth)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(cli_denied.status(), StatusCode::UNAUTHORIZED, "{path}");

        let native_ok = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("authorization", &native_auth)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(native_ok.status(), StatusCode::OK, "{path}");
    }

    gateway.shutdown().await;
    Ok(())
}
