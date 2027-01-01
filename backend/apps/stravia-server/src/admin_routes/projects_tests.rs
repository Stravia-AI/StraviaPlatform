use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use stravia_admin::GatewayAdminExt;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_admin_test_support::{seed_credential_mapping, seed_observation_input};
use stravia_core::config::{GatewayConfig, StorageBackendKind};
use stravia_core::db::models::DEFAULT_PROJECT_ID;
use stravia_core::{Gateway, ProjectLifecycleHook, ResourceBlocker};
use tower::ServiceExt;

use super::*;
use crate::AdminMode;

async fn sqlite_app_fixture(
    hook: Option<Arc<dyn ProjectLifecycleHook>>,
) -> anyhow::Result<(tempfile::TempDir, Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut builder = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    });
    if let Some(hook) = hook {
        builder = builder.project_lifecycle_hook(hook);
    }
    let gateway = builder.build().await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth.clone(), AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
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
async fn cli_project_key_scopes_discovery_and_charges_file_call_once() -> anyhow::Result<()> {
    let (_dir, gw, app, native) = sqlite_app_fixture(None).await?;
    let cli = tests::desktop_cli_token(&gw, &native).await?;
    let (status, issued) = send_json(
        &app,
        &cli,
        Method::POST,
        "/api/v1/api-keys?project_id=default",
        Some(json!({"name":"cli-files","rpm_limit":1})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key = issued["data"]["key"].as_str().unwrap();
    let (status, preview) = send_json(
        &app,
        &cli,
        Method::POST,
        "/api/v1/connect-clients/preview",
        Some(json!({
            "tool":"codex-cli", "host":"http://example:sentinel@localhost:7331", "apiKey":key,
            "models":[{"modelId":"chat","displayName":"Chat"}]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!preview.to_string().contains(key));
    assert!(!preview.to_string().contains("sentinel"));
    assert!(
        preview
            .to_string()
            .contains(stravia_core::connect_client_apply::AGENT_KEY_PLACEHOLDER)
    );
    for path in ["commands", "tools", "tools/StraviaRead"] {
        let (status, body) = send_json(
            &app,
            key,
            Method::GET,
            &format!("/api/v1/cli/projects/default/{path}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["project_id"], "default");
        let entry = match path {
            "commands" => &body["commands"][0],
            "tools" => &body["tools"][0],
            _ => &body["tool"],
        };
        assert!(entry["timeout_hint_secs"].as_u64().unwrap() > 0);
        assert!(entry["response_mode"].is_string());
        let (status, denied) = send_json(
            &app,
            key,
            Method::GET,
            &format!("/api/v1/cli/projects/another/{path}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(denied["code"], "project_key_mismatch");
        assert_eq!(denied["retryable"], false);
        assert!(denied["hint"].is_string() && !denied.to_string().contains("default"));
    }
    let (status, denied) = send_json(
        &app,
        key,
        Method::GET,
        "/api/v1/cli/projects/default/tools?scope=missing",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(denied["code"], "scope_not_found");
    let path = "/api/v1/cli/projects/default/tools/StraviaRead";
    let header = serde_json::to_vec(
        &json!({"arguments":{"path":null},"files":[{"pointer":"/path","size":5,"mime_type":"text/plain"}]}),
    )?;
    let mut bytes = (header.len() as u32).to_be_bytes().to_vec();
    bytes.extend(header);
    bytes.extend(b"hello");
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/vnd.stravia.tool-files")
                .body(Body::from(bytes))?,
        )
        .await?;
    let status = response.status();
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(status, StatusCode::OK, "{}", body["code"]);
    assert_eq!(body["files"][0]["size"], 5);
    let (status, error) = send_json(
        &app,
        key,
        Method::POST,
        path,
        Some(json!({"arguments":{"path":body["files"][0]["path"]}})),
    )
    .await?;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error["code"], "api_key_rpm_limit");
    Ok(())
}

#[tokio::test]
async fn connect_prompt_is_project_scoped_and_rechecks_the_original_key_on_every_claim()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let (_, created) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({"name":"connect"})),
    )
    .await?;
    let key = &created["data"];
    let secret = key["key"].as_str().unwrap();
    let host = "http://localhost:7331";
    let issue = "/api/v1/connect-clients/prompts";
    let mut request = json!({
        "projectId": "another-project", "keyId": key["id"],
        "input": {"tool":"codex-cli", "host":host, "apiKey":secret,
                  "models":[{"modelId":"chat","displayName":"Chat"}]}
    });
    assert_eq!(
        send_json(&app, &token, Method::POST, issue, Some(request.clone()))
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    request["projectId"] = key["project_id"].clone();
    assert_eq!(
        send_json(&app, "invalid", Method::POST, issue, Some(request.clone()))
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    // 页面仍持有旧模型清单时，不得签发不可用的配置。
    assert_eq!(
        send_json(&app, &token, Method::POST, issue, Some(request.clone()))
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    super::project_features_tests::seed_chat_route(&gw, "chat").await?;
    let mut claims = Vec::new();
    for _ in 0..2 {
        let (status, body) =
            send_json(&app, &token, Method::POST, issue, Some(request.clone())).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.to_string().contains(secret));
        let link = body["data"]["url"]
            .as_str()
            .unwrap()
            .strip_prefix(host)
            .unwrap();
        let response = app
            .clone()
            .oneshot(Request::get(link).body(Body::empty())?)
            .await?;
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        let text = std::str::from_utf8(&bytes)?;
        assert!(!text.contains(secret));
        assert!(text.contains("experimental_bearer_token = \"__STRAVIA_API_KEY__\""));
        let claim = text
            .split('\'')
            .find(|s| s.ends_with("/key"))
            .unwrap()
            .strip_prefix(host)
            .unwrap();
        let head = app
            .clone()
            .oneshot(Request::head(claim).body(Body::empty())?)
            .await?;
        assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
        claims.push(claim.to_owned());
    }
    let claim = |path: &str| {
        app.clone()
            .oneshot(Request::post(path).body(Body::empty()).unwrap())
    };
    let (a, b) = tokio::try_join!(claim(&claims[0]), claim(&claims[0]))?;
    for ok in [a, b] {
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()[header::CACHE_CONTROL], "no-store");
        assert!(to_bytes(ok.into_body(), usize::MAX).await? == secret.as_bytes());
    }
    gw.admin()
        .update_api_key(
            key["id"].as_str().unwrap(),
            UpdateApiKey {
                key: Some("rotated-test-credential".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(claim(&claims[0]).await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(claim(&claims[1]).await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        send_json(&app, &token, Method::POST, issue, Some(request))
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn cli_history_requires_current_observation_body_access() -> anyhow::Result<()> {
    run_cli_history_body_access(StorageBackendKind::Sqlite).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_cli_history_requires_current_observation_body_access() -> anyhow::Result<()> {
    run_cli_history_body_access(StorageBackendKind::Postgres).await
}

async fn run_cli_history_body_access(backend: StorageBackendKind) -> anyhow::Result<()> {
    use futures::FutureExt;
    use std::panic::{AssertUnwindSafe, resume_unwind};
    use stravia_core_test_support::Pg18V2TestDb;

    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut config = GatewayConfig {
        data_dir: dir.path().to_owned(),
        ..Default::default()
    };
    config.storage.backend = backend;
    let mut isolated = None;
    let mut gateway = None;
    let mut server = None;
    // 资源由检查外层持有，初始化后任意一步出错或断言失败都先关服务再删本例数据库。
    let mut result = AssertUnwindSafe(async {
        if backend == StorageBackendKind::Postgres {
            let database = Pg18V2TestDb::clone_from_admin_url(
                &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
                &[],
            )
            .await?;
            config.storage.postgres.url = Some(isolated.insert(database).database_url().to_owned());
        }
        let gw = gateway.insert(Gateway::new(config).await?);
        let auth = AdminAuth::new(gw.storage.clone());
        auth.ensure_native_admin().await?;
        let token = auth.login_native().await?.access_token;
        check_cli_history_body_access(gw, &token, &mut server).await
    })
    .catch_unwind()
    .await;
    let mut cleanup = |resource: &str, closed: anyhow::Result<()>| {
        if let Err(error) = closed {
            if matches!(result, Ok(Ok(()))) {
                result = Ok(Err(error.context(format!("closing {resource}"))));
            } else {
                eprintln!("CLI history test also failed to close {resource}: {error:#}");
            }
        }
    };
    if let Some(server) = server {
        cleanup("HTTP server", server.shutdown().await);
    }
    if let Some(gw) = gateway {
        gw.shutdown().await;
    }
    if let Some(database) = isolated {
        cleanup("PostgreSQL database", database.cleanup().await);
    }
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

// 使用实际观测写入一份跨页转录，避免用伪造的游标把验签失败误当撤权成功。
async fn history_transcript(gw: &Gateway) -> anyhow::Result<String> {
    use stravia_core::interaction_observation::{
        AdmissionFacts, IngressStart, RunOutcome, RunStart,
    };
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};
    let mut ingress = gw.observation.observe_ingress(IngressStart {
        id: "history-run".into(),
        method: "POST".into(),
        path: "/v1/responses".into(),
        protocol: "responses".into(),
    });
    ingress.set_authenticated_project(DEFAULT_PROJECT_ID, DEFAULT_PROJECT_ID);
    let input = vec![AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new("line\n".repeat(210) + "body-on-next-page")),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }];
    let run = ingress.admit(
        RunStart {
            id: "history-run".into(),
            principal: "history-owner".into(),
            api_key_id: Some("history-owner".into()),
            api_key_name: None,
            route_id: "history-route".into(),
            model_display_name: None,
            ingress_protocol: "responses".into(),
        },
        AdmissionFacts {
            client_request: Arc::new(AiRequest::new("history-route", input.clone())),
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_root_id: None,
            generation_parent_id: None,
        },
    );
    run.capture_user_input(&input);
    run.publish_user_input();
    run.finish(RunOutcome {
        client_output_committed: true,
        delivery: None,
        delivery_completed_at: Some(chrono::Utc::now().timestamp_millis()),
        status: "completed".into(),
        terminal_reason: None,
        generation_node_id: None,
        generation_root_id: None,
    });
    gw.observation.flush().await?;
    const PATH: &str =
        "SELECT root_id, id FROM interaction_observations WHERE root_run_id='history-run'";
    let (root, id): (String, String) = if let Some(pool) = gw.postgres_pool() {
        sqlx::query_as(PATH).fetch_one(pool).await?
    } else {
        sqlx::query_as(PATH)
            .fetch_one(gw.sqlite_pool().unwrap())
            .await?
    };
    Ok(format!("stravia://history/{root}/{id}"))
}

async fn cli_history_counts(gw: &Gateway) -> anyhow::Result<(i64, i64)> {
    gw.observation.flush().await?;
    const RUNS: &str =
        "SELECT COUNT(*) FROM inference_run_observations WHERE ingress_protocol='cli'";
    let runs = if let Some(pool) = gw.postgres_pool() {
        sqlx::query_scalar(RUNS).fetch_one(pool).await?
    } else {
        sqlx::query_scalar(RUNS)
            .fetch_one(gw.sqlite_pool().unwrap())
            .await?
    };
    Ok((runs, gw.instance_window_status().await?.total))
}

async fn check_cli_history_body_access(
    gw: &Gateway,
    token: &str,
    server: &mut Option<crate::RunningHttpServer>,
) -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
        cli::CliAuth,
    };

    struct Restricted(AtomicBool);
    #[async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "http_route"
                && resource.id == Some("/observations/contents")
                && (action != AdminAction::Read || !self.0.load(Ordering::SeqCst))
            {
                return Err(AuthorizationDenied::forbidden("denied", "No body access"));
            }
            Ok(())
        }
    }
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    let access = Arc::new(Restricted(AtomicBool::new(false)));
    auth.authorizer = access.clone();
    let user = auth.auth_provider.authenticate(token).await?;
    let cli = CliAuth::new(
        gw.storage.clone(),
        auth.auth_provider.clone(),
        access.clone(),
    );
    let redirect = "http://127.0.0.1:8888/callback";
    let request = serde_json::from_value(json!({
        "client_id":"stravia-cli", "response_type":"code", "state":"login", "redirect_uri":redirect,
        "code_challenge_method":"S256", "code_challenge":"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    }))?;
    let callback = cli
        .decide(&user, request, true, Some(DEFAULT_PROJECT_ID.into()))
        .await?;
    let code = callback.query_pairs().find(|(k, _)| k == "code").unwrap().1;
    let token = cli
        .exchange(serde_json::from_value(json!({
            "client_id":"stravia-cli", "grant_type":"authorization_code", "code":code,
            "redirect_uri":redirect, "code_verifier":"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        }))?)
        .await?
        .access_token;
    let app = create_router(
        gw.clone(),
        auth,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let url = "/api/v1/cli/projects/default/tools/StraviaRead";
    for allowed in [false, true, false] {
        access.0.store(allowed, Ordering::SeqCst);
        let (status, catalog) = send_json(
            &app,
            &token,
            Method::GET,
            "/api/v1/cli/projects/default/commands",
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let commands = catalog["commands"].as_array().unwrap();
        assert_eq!(commands.iter().any(|cmd| cmd["path"] == "history"), allowed);
        assert_eq!(catalog.to_string().contains("stravia://history/"), allowed);
        let (_, info) = send_json(&app, &token, Method::GET, url, None).await?;
        assert_eq!(info.to_string().contains("stravia://history/"), allowed);
        let fields = &info["tool"]["input_schema"]["properties"]["body"]["properties"];
        assert!(fields.get("wait").is_some());
        assert_eq!(fields.get("question").is_some(), allowed);
        for args in [
            json!({"path":"stravia://history/"}),
            json!({"path":"stravia://history/", "body":{"question":"probe"}}),
        ] {
            let (status, body) = send_json(
                &app,
                &token,
                Method::POST,
                url,
                Some(json!({"arguments":args})),
            )
            .await?;
            if allowed {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(
                    body["structured_content"]["read_path"],
                    "stravia://history/"
                );
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert!(body.get("structured_content").is_none());
            }
        }
    }
    // CE 的单管理员没有细粒度权限开关。测试授权器只收回服务端正文权限，
    // 同一 OAuth 会话保留项目与工具权限，客户端始终发送同一个已签发的 next_path。
    let transcript = history_transcript(gw).await?;
    let server = server.insert(crate::start_http_server("127.0.0.1:0", app).await?);
    let endpoint = format!("http://{}{url}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;
    let read = async |path: &str| -> anyhow::Result<(StatusCode, Value)> {
        let response = client
            .post(&endpoint)
            .bearer_auth(&token)
            .header("content-type", "application/json")
            .body(json!({"arguments":{"path":path}}).to_string())
            .send()
            .await?;
        Ok((
            response.status(),
            serde_json::from_slice(&response.bytes().await?)?,
        ))
    };
    access.0.store(true, Ordering::SeqCst);
    let (status, first) = read(&transcript).await?;
    assert_eq!(status, StatusCode::OK);
    let link = first["structured_content"]["next_path"]
        .as_str()
        .expect("long transcript");
    let before = cli_history_counts(gw).await?;
    for allowed in [true, false, true] {
        access.0.store(allowed, Ordering::SeqCst);
        let (status, body) = read(link).await?;
        if allowed {
            assert_eq!(status, StatusCode::OK);
            assert!(
                body["structured_content"]["content"]
                    .as_str()
                    .unwrap()
                    .contains("body-on-next-page")
            );
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "authorization_failed");
            assert_eq!(body["code"], "authorization_failed");
            assert_eq!(body["retryable"], false);
            assert!(!body.to_string().contains("body-on-next-page"));
            assert!(!body.to_string().contains(link));
        }
        assert_eq!(cli_history_counts(gw).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn cli_daily_admin_on_desktop_checks_live_project_and_global_permissions()
-> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
        cli::CliAuth,
    };

    // 允许默认项目内的日常写入和单个上游的读取，但没有全局项目管理权或共享密钥管理权。
    struct ProjectAccess(AtomicBool, String);
    #[async_trait]
    impl AdminAuthorizer for ProjectAccess {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if action == AdminAction::ManageSecurity
                || (resource.kind == "provider"
                    && (action != AdminAction::Read || resource.id != Some(self.1.as_str())))
                || (resource.kind == "http_route"
                    && resource.id.is_some_and(|p| p.starts_with("/providers/"))
                    && action != AdminAction::Read)
                || (resource.kind == "project" && resource.project_id.is_none())
                || (resource.kind == "http_route" && resource.id == Some("/stats/api-keys"))
                || (resource.kind == "stats" && resource.project_id == Some(DEFAULT_PROJECT_ID))
                || (matches!(resource.kind, "stats" | "status" | "capabilities")
                    && !self.0.load(Ordering::SeqCst))
                || resource
                    .project_id
                    .is_some_and(|id| id != DEFAULT_PROJECT_ID || !self.0.load(Ordering::SeqCst))
            {
                return Err(AuthorizationDenied::forbidden(
                    "denied",
                    "Permission denied",
                ));
            }
            Ok(())
        }
    }
    let (_dir, gw, console, native) = sqlite_app_fixture(None).await?;
    let (status,provider)=send_json(&console,&native,Method::POST,"/api/v1/providers",Some(json!({
        "name":"readable","source":{"type":"custom","vendor":"custom","channel":"default","protocol":"openai-compatible","base_url":"http://127.0.0.1:1"},"credential":{"type":"none"}
    }))).await?;
    assert_eq!(status, StatusCode::OK);
    let readable = provider["data"]["id"].as_str().unwrap();
    let validation_app = create_router(
        gw.clone(),
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Server),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let policy = Arc::new(ProjectAccess(AtomicBool::new(true), readable.to_owned()));
    let mut state =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    state.authorizer = policy.clone();
    let cookie_app = create_router(
        gw.clone(),
        AdminHttpState {
            mode: AdminMode::Server,
            ..state.clone()
        },
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let user = state.auth_provider.authenticate(&native).await?;
    let auth = CliAuth::new(
        gw.storage.clone(),
        state.auth_provider.clone(),
        policy.clone(),
    );
    let app = create_router(
        gw,
        state,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let redirect = "http://127.0.0.1:41381/callback";
    let callback = auth
        .decide(
            &user,
            serde_json::from_value(json!({
                "client_id":"stravia-cli", "response_type":"code", "redirect_uri":redirect,
                "code_challenge_method":"S256", "state":"desktop",
                "code_challenge":"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
            }))?,
            true,
            Some(DEFAULT_PROJECT_ID.into()),
        )
        .await?;
    let code = callback
        .query_pairs()
        .find(|(name, _)| name == "code")
        .unwrap()
        .1;
    let token = auth
        .exchange(serde_json::from_value(json!({
            "client_id":"stravia-cli", "grant_type":"authorization_code", "code":code,
            "redirect_uri":redirect, "code_verifier":"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        }))?)
        .await?
        .access_token;
    let get = async |path: &str, expected: StatusCode| -> anyhow::Result<()> {
        let path = format!("/api/v1/{path}");
        for credential in [&native, &token] {
            assert_eq!(
                send_json(&app, credential, Method::GET, &path, None)
                    .await?
                    .0,
                expected,
                "{path}"
            );
        }
        let response = cookie_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&path)
                    .header(
                        "cookie",
                        format!("{}={native}", crate::http_auth::ACCESS_COOKIE),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected, "{path}");
        Ok(())
    };
    for view in ["overview", "models", "series", "sources", "api-keys"] {
        for id in ["default", "other"] {
            get(
                &format!("stats/{view}?project_id={id}"),
                StatusCode::FORBIDDEN,
            )
            .await?;
        }
    }
    {
        assert_eq!(
            send_json(
                &app,
                &native,
                Method::GET,
                "/api/v1/stats/overview?project_ids=default,other",
                None
            )
            .await?
            .0,
            StatusCode::FORBIDDEN
        );
    }
    get("stats/overview", StatusCode::FORBIDDEN).await?;
    for query in [
        "project_id=",
        "project_ids=",
        "project_id=default&project_ids=other",
        "start_at=900000",
        "end_at=900000",
        "start_at=1800000&end_at=900000",
    ] {
        let path = format!("/api/v1/stats/overview?{query}");
        let (status, body) = send_json(&console, &native, Method::GET, &path, None).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(body["code"], "invalid_stats_query", "{query}");
        let response = validation_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&path)
                    .header(
                        "cookie",
                        format!("{}={native}", crate::http_auth::ACCESS_COOKIE),
                    )
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(body["code"], "invalid_stats_query", "{query}");
    }
    let (_, global) = send_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/cli/v2/catalog?global=true",
        None,
    )
    .await?;
    assert!(
        !global["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["operation_id"] == "stats_overview")
    );
    assert_eq!(
        send_json(
            &app,
            &token,
            Method::GET,
            "/api/v1/cli/v2/catalog?global=true&project_id=default",
            None
        )
        .await?
        .0,
        StatusCode::BAD_REQUEST
    );
    let project = "/api/v1/projects/default";
    let keys = "/api/v1/api-keys?project_id=default";
    for (action, input) in [
        ("account-hold/links", None),
        ("model/prepare", Some(json!({"model_id":"example"}))),
    ] {
        let path = format!("/api/v1/providers/{readable}/{action}");
        let expected = send_json(&console, &native, Method::POST, &path, input.clone()).await?;
        assert_ne!(expected.0, StatusCode::FORBIDDEN);
        let actual = send_json(&app, &token, Method::POST, &path, input.clone()).await?;
        assert_eq!(actual, expected, "{action}");
        let path = format!("/api/v1/providers/denied/{action}");
        assert_eq!(
            send_json(&app, &token, Method::POST, &path, input).await?.0,
            StatusCode::FORBIDDEN
        );
    }
    let (status, catalog) =
        send_json(&app, &token, Method::GET, "/api/v1/cli/v2/catalog", None).await?;
    assert_eq!(status, StatusCode::OK);
    let commands = catalog["commands"].as_array().unwrap();
    for id in [
        "api_key_list",
        "api_key_create",
        "provider_get",
        "provider_account_links",
        "provider_model_prepare",
        "project_get",
        "project_set_web_fetch",
    ] {
        assert!(commands.iter().any(|e| e["operation_id"] == id), "{id}");
    }
    for id in [
        "api_key_reveal",
        "project_list",
        "project_create",
        "project_update",
        "project_delete",
        "project_reset_spend",
        "provider_list",
    ] {
        assert!(!commands.iter().any(|e| e["operation_id"] == id), "{id}");
    }
    let create = commands
        .iter()
        .find(|e| e["operation_id"] == "api_key_create")
        .unwrap();
    assert_eq!(create["shared_key_allowed"], false);
    assert_eq!(create["candidate_sources"], json!([]));
    assert!(
        catalog
            .pointer("/components/schemas/IssuedKeyResult")
            .is_some()
    );
    assert!(catalog.pointer("/components/schemas/IssuedKey").is_some());
    for hidden in [
        "ProjectsResult",
        "NewProject",
        "ApprovalIssued",
        "CheckInput",
    ] {
        assert!(
            catalog["components"]["schemas"].get(hidden).is_none(),
            "{hidden}"
        );
    }
    assert_eq!(
        send_json(&app, &native, Method::GET, "/api/v1/cli/v2/catalog", None)
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send_json(&app, &token, Method::GET, "/api/v1/projects", None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_json(&app, &token, Method::GET, project, None).await?.0,
        StatusCode::OK
    );
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        keys,
        Some(json!({"name":"personal"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    for (method, path, payload) in [
        (Method::GET, "/api/v1/providers", None),
        (Method::GET, "/api/v1/stats/api-keys", None),
        (
            Method::POST,
            keys,
            Some(json!({"name":"team", "ownership":"shared"})),
        ),
        (Method::PATCH, project, Some(json!({"is_enabled":false}))),
        (Method::POST, "/api/v1/projects/default/spend/reset", None),
        (Method::DELETE, project, None),
    ] {
        assert_eq!(
            send_json(&app, &token, method, path, payload).await?.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let (status, shared) = send_json(
        &console,
        &native,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({"name":"shared", "ownership":"shared"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key = format!("/api-keys/{}", shared["data"]["id"].as_str().unwrap());
    for (method, suffix) in [(Method::POST, "/spend/reset"), (Method::DELETE, "")] {
        let url = format!("/api/v1{key}{suffix}?project_id=default");
        assert_eq!(
            send_json(&app, &token, method, &url, None).await?.0,
            StatusCode::FORBIDDEN
        );
    }
    for (prefix, status) in [
        ("/api/v1", StatusCode::FORBIDDEN),
        ("/api/v1/cli/admin", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            send_json(
                &app,
                &token,
                Method::POST,
                &format!("{prefix}{key}/reveal"),
                None
            )
            .await?
            .0,
            status
        );
    }
    let url = format!("/api/v1{key}");
    let (status, key) = send_json(&console, &native, Method::GET, &url, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(key["data"]["spend"]["reset_at"], Value::Null);
    assert_eq!(
        send_json(&console, &native, Method::DELETE, &url, None)
            .await?
            .0,
        StatusCode::OK
    );
    let (_, current) = send_json(
        &console,
        &native,
        Method::GET,
        "/api/v1/projects/default",
        None,
    )
    .await?;
    assert_eq!(current["data"]["is_enabled"], true);
    for (method, path) in [
        (Method::PUT, "auth/credentials"),
        (Method::PUT, "settings/port"),
        (Method::POST, "connect-clients/preview"),
        (Method::GET, "workers"),
        (Method::GET, "updates"),
        (Method::DELETE, "observations/history"),
        (Method::PUT, "user-quota/other"),
    ] {
        let uri = format!("/api/v1/cli/admin/{path}");
        assert_eq!(
            send_json(&app, &token, method, &uri, None).await?.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    for auth in [&native, &token] {
        for name in ["project_id", "project_ids", "project", "scope"] {
            let path = format!("/api/v1/user-quota/rpm?{name}=default");
            assert_eq!(
                send_json(&app, auth, Method::GET, &path, None).await?.0,
                StatusCode::BAD_REQUEST
            );
        }
    }
    let rpm = "/api/v1/user-quota/rpm";
    let (status, quota) = send_json(&app, &token, Method::GET, rpm, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(quota["data"], json!({"rpm_limit":null}));
    let spend = "/api/v1/user-quota/spend";
    let (status, quota) = send_json(&app, &token, Method::GET, spend, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(quota["data"]["can_manage"], false);
    for (method, path, body) in [
        (Method::PUT, rpm, Some(json!({"rpm_limit": 2}))),
        (Method::PUT, spend, Some(json!({"spend_limit": "2"}))),
        (Method::POST, "/api/v1/user-quota/spend/reset", None),
    ] {
        assert_eq!(
            send_json(&app, &token, method, path, body).await?.0,
            StatusCode::FORBIDDEN
        );
    }
    let (_, unchanged) = send_json(
        &console,
        &native,
        Method::GET,
        "/api/v1/user-quota/spend",
        None,
    )
    .await?;
    assert_eq!(unchanged["data"]["spend_limit"], Value::Null);
    assert_eq!(unchanged["data"]["spend"]["reset_at"], Value::Null);
    let (_, unchanged) = send_json(
        &console,
        &native,
        Method::GET,
        "/api/v1/user-quota/rpm",
        None,
    )
    .await?;
    assert_eq!(unchanged["data"], json!({"rpm_limit":null}));
    let fetch = "/api/v1/projects/default/features/web-fetch";
    let enable = json!({"mode":"override", "config":{"enabled":true}});
    let (status, updated) = send_json(&app, &token, Method::PUT, fetch, Some(enable)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["web_fetch"]["effective"]["enabled"], true);
    policy.0.store(false, Ordering::SeqCst);
    for path in [
        "stats/overview",
        "stats/series",
        "stats/models",
        "stats/providers",
        "stats/workers",
        "stats/api-keys",
        "stats/projects",
        "stats/sources",
        "stats/runtime-resources",
        "status",
        "capabilities",
    ] {
        get(path, StatusCode::FORBIDDEN).await?;
    }
    let inherit = json!({"mode":"inherit"});
    let (status, _) = send_json(&app, &token, Method::PUT, fetch, Some(inherit)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, config) = send_json(
        &console,
        &native,
        Method::GET,
        "/api/v1/projects/default/capabilities",
        None,
    )
    .await?;
    assert_eq!(config["data"]["web_fetch"], updated["data"]["web_fetch"]);
    assert_eq!(
        send_json(&app, &token, Method::GET, project, None).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_json(
            &app,
            &token,
            Method::POST,
            keys,
            Some(json!({"name":"late"}))
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    let (_, list) = send_json(&console, &native, Method::GET, "/api/v1/api-keys", None).await?;
    assert_eq!(list["data"]["items"].as_array().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn own_key_lifecycle_keeps_project_ownership_and_limits() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Own(bool);
    #[async_trait]
    impl AdminAuthorizer for Own {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            let allowed = match resource.kind {
                "http_route" => {
                    action == AdminAction::Read || resource.project_id == Some(DEFAULT_PROJECT_ID)
                }
                "capabilities" => true,
                "project" | "stats" => {
                    action == AdminAction::Read && resource.project_id == Some(DEFAULT_PROJECT_ID)
                }
                "own_api_key" => {
                    resource.project_id == Some(DEFAULT_PROJECT_ID)
                        && (action != AdminAction::RevealCredentials || self.0)
                }
                _ => false,
            };
            if allowed {
                Ok(())
            } else {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            }
        }
    }
    let (_dir, gw, console, token) = sqlite_app_fixture(None).await?;
    let router = |reveal| {
        let mut auth =
            AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
        auth.authorizer = Arc::new(Own(reveal));
        create_router(
            gw.clone(),
            auth,
            Arc::new(CeCapabilityProvider),
            None,
            None,
            None,
        )
    };
    let app = router(true);
    let list = "/api/v1/api-keys";
    let (_, caps) = send_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/capabilities?project_id=default",
        None,
    )
    .await?;
    assert_eq!(caps["permissions"], json!(["own_api_key:read"]));
    for input in [
        json!({"ownership":"shared"}),
        json!({"history_recall_enabled":true}),
        json!({"project_id":"default","transparent_injection_enabled":true}),
    ] {
        let mut input = input;
        input["name"] = json!("Denied");
        assert_eq!(
            send_json(&app, &token, Method::POST, list, Some(input))
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    let (status, created) = send_json(
        &app,
        &token,
        Method::POST,
        list,
        Some(json!({"name":"Mine","project_id":"default", "rpm_limit":5, "spend_limit":"1"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let id = created["data"]["id"].as_str().unwrap();
    assert_eq!(
        created["data"]["owner_user_id"],
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop)
            .auth_provider
            .authenticate(&token)
            .await?
            .user_id
    );
    let own = format!("{list}/{id}");
    let bucket = chrono::Utc::now().timestamp_millis() / 900_000 * 900_000;
    let mut ids = vec![id.to_owned()];
    for (owner, name) in [(Some("colleague"), "Other"), (None, "Shared")] {
        let key = gw
            .storage
            .api_keys()
            .unwrap()
            .create(
                owner,
                serde_json::from_value(json!({"name":name, "project_id":"default"}))?,
            )
            .await?;
        let target = format!("{list}/{}", key.id);
        ids.push(key.id);
        for (method, suffix, body) in [
            (Method::GET, "", None),
            (Method::PATCH, "", Some(json!({"name":"Changed"}))),
            (
                Method::POST,
                "/rotate",
                Some(json!({"key":uuid::Uuid::new_v4().to_string()})),
            ),
            (Method::POST, "/reveal", None),
            (Method::DELETE, "", None),
        ] {
            assert_eq!(
                send_json(
                    &app,
                    &token,
                    method,
                    &format!("{target}{suffix}?project_id=default"),
                    body
                )
                .await?
                .0,
                StatusCode::NOT_FOUND,
                "{name} {suffix}"
            );
        }
    }
    let mut tx = gw.sqlite_pool().unwrap().begin_write().await?;
    for key in ids {
        sqlx::query("INSERT INTO stats_usage_buckets(scope, identity, bucket_start, entity_id, label, request_count, last_used_at)
            VALUES ('project_api_key:default', ?1, ?2, ?1, 'Key', 1, ?2)")
            .bind(key)
            .bind(bucket)
            .execute(&mut *tx)
            .await?;
    }
    for owner in [
        created["data"]["owner_user_id"].as_str().unwrap(),
        "colleague",
    ] {
        sqlx::query("INSERT INTO stats_usage_buckets(scope, identity, bucket_start, entity_id, label, request_count, last_used_at)
            VALUES ('project_cli:default', ?1, ?2, ?1, 'CLI', 1, ?2)")
            .bind(owner).bind(bucket).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    let sources = format!(
        "/api/v1/stats/sources?project_id=default&start_at={bucket}&end_at={}",
        bucket + 900_000
    );
    for (router, expected) in [(&console, 5), (&app, 2)] {
        let (status, report) = send_json(router, &token, Method::GET, &sources, None).await?;
        assert_eq!(status, StatusCode::OK);
        let rows = report["data"].as_array().unwrap();
        assert_eq!(rows.len(), expected);
        if expected == 2 {
            assert!(rows.iter().all(|row| row["owner_user_id"]
                == created["data"]["owner_user_id"]
                && row["usage_source"] != "shared_key"));
        }
    }
    let (status, stats) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/stats/api-keys?project_id=default&start_at={bucket}&end_at={}",
            bucket + 900_000
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stats["data"].as_array().unwrap().len(), 1);
    assert_eq!(stats["data"][0]["api_key_id"], id);
    for suffix in ["?limit=1", "?project_id=default&limit=1"] {
        let (_, page) =
            send_json(&app, &token, Method::GET, &format!("{list}{suffix}"), None).await?;
        assert_eq!(page["data"]["total"], 1);
        assert_eq!(page["data"]["items"][0]["id"], id);
    }
    for patch in [
        json!({"rpm_limit":null}),
        json!({"rpm_limit":10}),
        json!({"spend_limit":null}),
        json!({"history_recall_enabled":true}),
        json!({"expires_at":null}),
        json!({"is_enabled":true}),
    ] {
        assert_eq!(
            send_json(&app, &token, Method::PATCH, &own, Some(patch))
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    for (suffix, body) in [
        ("rebind", Some(json!({"project_id":"default"}))),
        ("spend/reset", None),
    ] {
        assert_eq!(
            send_json(&app, &token, Method::POST, &format!("{own}/{suffix}"), body)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        send_json(
            &router(false),
            &token,
            Method::POST,
            &format!("{own}/reveal"),
            None
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send_json(
            &app,
            &token,
            Method::PATCH,
            &format!("{own}?project_id=default"),
            Some(json!({"name":"Renamed"}))
        )
        .await?
        .0,
        StatusCode::OK
    );
    let (_, detail) = send_json(&app, &token, Method::GET, &own, None).await?;
    assert_eq!(detail["data"]["name"], "Renamed");
    assert_eq!(detail["data"]["rpm_limit"], 5);
    let replacement = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        send_json(
            &app,
            &token,
            Method::POST,
            &format!("{own}/rotate"),
            Some(json!({"key":replacement}))
        )
        .await?
        .0,
        StatusCode::OK
    );
    let (status, revealed) =
        send_json(&app, &token, Method::POST, &format!("{own}/reveal"), None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(revealed["data"]["key"] == replacement);
    assert_eq!(
        send_json(&app, &token, Method::DELETE, &own, None).await?.0,
        StatusCode::OK
    );
    assert_eq!(
        send_json(&console, &token, Method::GET, &own, None)
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn key_ownership_and_project_moves_require_project_authorization() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };

    // 允许访问管理路由和默认项目的个人密钥，但无权管理共享密钥或写入其他项目。
    struct Restricted;
    #[async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if action == AdminAction::ManageSecurity
                || resource
                    .project_id
                    .is_some_and(|id| id != DEFAULT_PROJECT_ID)
            {
                return Err(AuthorizationDenied::forbidden(
                    "denied",
                    "Permission denied",
                ));
            }
            Ok(())
        }
    }
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    auth.authorizer = Arc::new(Restricted);
    let restricted = create_router(
        gw,
        auth,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    // 具备普通写权限仍不能更改用户跨项目额度或清零。
    let spend = "/api/v1/user-quota/spend";
    let (status, quota) = send_json(&restricted, &token, Method::GET, spend, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(quota["data"]["can_manage"], false);
    for (method, path, body) in [
        (Method::PUT, spend, Some(json!({"spend_limit": "2"}))),
        (Method::POST, "/api/v1/user-quota/spend/reset", None),
    ] {
        let (status, _) = send_json(&restricted, &token, method, path, body).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (_, unchanged) = send_json(&app, &token, Method::GET, spend, None).await?;
    assert_eq!(unchanged["data"]["can_manage"], true);
    assert_eq!(unchanged["data"]["spend_limit"], Value::Null);
    assert_eq!(unchanged["data"]["spend"]["reset_at"], Value::Null);
    let path = "/api/v1/api-keys";
    let shared = json!({"name":"Team", "ownership":"shared"});
    let (status, _) = send_json(
        &restricted,
        &token,
        Method::POST,
        path,
        Some(shared.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = send_json(&app, &token, Method::POST, path, Some(shared)).await?;
    let id = body.pointer("/data/id").and_then(Value::as_str).unwrap();
    for (method, suffix) in [
        (Method::POST, "/reveal"),
        (Method::POST, "/spend/reset"),
        (Method::DELETE, ""),
    ] {
        let (denied, _) = send_json(
            &restricted,
            &token,
            method,
            &format!("{path}/{id}{suffix}"),
            None,
        )
        .await?;
        assert_eq!(denied, StatusCode::FORBIDDEN);
    }
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["ownership"], "shared");
    assert_eq!(body["data"].get("owner_user_id"), Some(&Value::Null));
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        path,
        Some(json!({"name":"Forged", "owner_user_id":"other"})),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = send_json(
        &restricted,
        &token,
        Method::POST,
        path,
        Some(json!({"name":"Personal", "history_recall_enabled":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let original = &body["data"];
    let key_path = format!("{path}/{}", original["id"].as_str().unwrap());
    for edit in [
        json!({"ownership":"shared"}),
        json!({"owner_user_id":"other"}),
        json!({"owner_user_id":null}),
    ] {
        let (status, _) = send_json(&app, &token, Method::PATCH, &key_path, Some(edit)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, project) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name":"Destination"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let destination = &project["data"]["id"];
    let change = json!({"project_id":destination});
    let (status, _) = send_json(
        &restricted,
        &token,
        Method::POST,
        &format!("{key_path}/rebind"),
        Some(change.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, detail) = send_json(&app, &token, Method::GET, &key_path, None).await?;
    assert_eq!(detail["data"]["project_id"], DEFAULT_PROJECT_ID);
    assert_eq!(detail["data"]["history_recall_enabled"], true);
    let (status, moved) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("{key_path}/rebind"),
        Some(change),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["data"]["project_id"], *destination);
    assert_eq!(moved["data"]["owner_user_id"], original["owner_user_id"]);
    for (method, suffix, body) in [
        (Method::PATCH, "", Some(json!({"name":"Rename"}))),
        (
            Method::POST,
            "/rotate",
            Some(json!({"key":uuid::Uuid::new_v4().to_string()})),
        ),
        (
            Method::POST,
            "/rebind",
            Some(json!({"project_id":DEFAULT_PROJECT_ID})),
        ),
        (Method::POST, "/spend/reset", None),
        (Method::POST, "/reveal", None),
        (Method::DELETE, "", None),
    ] {
        let absent = send_json(
            &restricted,
            &token,
            method.clone(),
            &format!("{path}/missing{suffix}"),
            body.clone(),
        )
        .await?;
        assert_eq!(absent.0, StatusCode::NOT_FOUND);
        let hidden = send_json(
            &restricted,
            &token,
            method,
            &format!("{key_path}{suffix}"),
            body,
        )
        .await?;
        assert_eq!(hidden.0, absent.0, "{suffix}");
        assert_eq!(hidden.1["code"], absent.1["code"]);
    }
    assert_eq!(
        send_json(&app, &token, Method::DELETE, &key_path, None)
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        send_json(&app, &token, Method::DELETE, &key_path, None)
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(moved["data"]["history_recall_enabled"], false);
    Ok(())
}

#[tokio::test]
async fn user_rpm_requires_global_security_management() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };

    struct ProjectSecurity;
    #[async_trait]
    impl AdminAuthorizer for ProjectSecurity {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if matches!(resource.kind, "currency" | "account_preferences" | "spend")
                || (action == AdminAction::ManageSecurity && resource.project_id.is_none())
            {
                return Err(AuthorizationDenied::forbidden("denied", "Project only"));
            }
            Ok(())
        }
    }
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    auth.authorizer = Arc::new(ProjectSecurity);
    let restricted = create_router(
        gw,
        auth,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    for path in [
        "/api/v1/currency",
        "/api/v1/account/preferences",
        "/api/v1/account/preferences/background",
    ] {
        assert_eq!(
            send_json(&restricted, &token, Method::GET, path, None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    for path in ["/api/v1/spend/preview", "/api/v1/user-quota/spend/reset"] {
        assert_eq!(
            send_json(&restricted, &token, Method::POST, path, None)
                .await?
                .0,
            StatusCode::FORBIDDEN
        );
    }
    let path = "/api/v1/user-quota/rpm";
    let (status, body) = send_json(&app, &token, Method::GET, path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({"rpm_limit":null}));
    let update = json!({"rpm_limit": 3});
    let (status, _) = send_json(&app, &token, Method::PUT, path, Some(update.clone())).await?;
    assert_eq!(status, StatusCode::OK);
    let clear = json!({"rpm_limit":null});
    let (status, _) =
        send_json(&restricted, &token, Method::PUT, path, Some(clear.clone())).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for invalid in [
        json!({}),
        json!({"rpm_limit":0}),
        json!({"rpm_limit":-1}),
        json!({"rpm_limit":null,"user_id":"someone-else"}),
    ] {
        let (status, _) = send_json(&app, &token, Method::PUT, path, Some(invalid)).await?;
        assert!(status.is_client_error(), "{status}");
    }
    let (_, body) = send_json(&app, &token, Method::GET, path, None).await?;
    assert_eq!(body["data"], update);
    let (status, body) = send_json(&app, &token, Method::PUT, path, Some(clear.clone())).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], clear);
    Ok(())
}

#[tokio::test]
async fn spend_reset_preview_and_independent_project_and_key_schedules() -> anyhow::Result<()> {
    let (_dir, _gw, app, token) = sqlite_app_fixture(None).await?;
    let interval = json!({
        "type": "interval_days", "days": 7, "first_reset_date": "2099-01-01",
        "time": "00:15", "timezone": "Asia/Shanghai"
    });
    let monthly = json!({
        "type": "monthly", "day": 31, "time": "11:30", "timezone": "Asia/Shanghai"
    });
    let preview = "/api/v1/spend/preview";
    let (status, _) = send_json(
        &app,
        "invalid",
        Method::POST,
        preview,
        Some(interval.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) =
        send_json(&app, &token, Method::POST, preview, Some(interval.clone())).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = "2098-12-31T16:15:00Z";
    assert_eq!(body["data"]["next_reset_at"], next);

    let (status, project) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name": "Team", "spend_limit": "50", "spend_reset_policy": monthly})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{project}");
    let id = project["data"]["id"].as_str().unwrap();
    let path = format!("/api/v1/projects/{id}");
    assert_eq!(project["data"]["spend_reset_policy"], monthly);
    assert!(project["data"]["spend"]["next_reset_at"].is_string());

    let (status, key) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/api-keys?project_id={id}"),
        Some(json!({"name": "Member", "spend_limit": "5.5", "spend_reset_policy": interval})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{key}");
    assert_eq!(key["data"]["spend"]["next_reset_at"], next);
    assert_eq!(key["data"]["spend_available"], "5.5");
    let key_path = format!("/api/v1/api-keys/{}", key["data"]["id"].as_str().unwrap());
    let (status, reset) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("{key_path}/spend/reset"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{reset}");
    assert!(reset["data"]["reset_at"].is_string());
    assert_eq!(reset["data"]["next_reset_at"], next);

    let (status, edited) = send_json(
        &app,
        &token,
        Method::PATCH,
        &key_path,
        Some(json!({"spend_limit": "6"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["data"]["spend_reset_policy"], interval);
    assert_eq!(edited["data"]["spend"]["next_reset_at"], next);
    let (status, disabled) = send_json(
        &app,
        &token,
        Method::PATCH,
        &key_path,
        Some(json!({"spend_reset_policy": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["data"]["spend_limit"], "6");
    assert_eq!(
        disabled["data"].get("spend_reset_policy"),
        Some(&Value::Null)
    );
    assert_eq!(
        disabled["data"]["spend"].get("next_reset_at"),
        Some(&Value::Null)
    );

    let (status, unchanged) = send_json(&app, &token, Method::GET, &path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unchanged["data"]["spend_reset_policy"], monthly);
    let (status, cleared) = send_json(
        &app,
        &token,
        Method::PATCH,
        &path,
        Some(json!({"spend_limit": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(cleared["data"].get("spend_available"), Some(&Value::Null));
    assert_eq!(
        cleared["data"].get("spend_reset_policy"),
        Some(&Value::Null)
    );
    assert_eq!(
        cleared["data"]["spend"].get("next_reset_at"),
        Some(&Value::Null)
    );
    Ok(())
}

#[tokio::test]
async fn spend_reset_rejects_invalid_calendar_and_missing_limit() -> anyhow::Result<()> {
    let (_dir, _gw, app, token) = sqlite_app_fixture(None).await?;
    let policy = json!({
        "type": "monthly", "day": 1, "time": "00:00", "timezone": "Asia/Shanghai"
    });
    let mut invalid = policy.clone();
    invalid["time"] = json!("24:00");
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/spend/preview",
        Some(invalid.clone()),
    )
    .await?;
    assert!(status.is_client_error());
    for collection in ["/api/v1/projects", "/api/v1/api-keys"] {
        for input in [
            json!({"name": "No limit", "spend_reset_policy": policy}),
            json!({"name": "Invalid time", "spend_limit": "1", "spend_reset_policy": invalid}),
        ] {
            let (status, body) =
                send_json(&app, &token, Method::POST, collection, Some(input)).await?;
            assert!(status.is_client_error(), "{collection}: {status} {body}");
        }
    }
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{DEFAULT_PROJECT_ID}"),
        Some(json!({"spend_reset_policy": policy})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[derive(Default)]
struct RecordingProjectLifecycleHook {
    block_delete: AtomicBool,
    fail_after_delete: AtomicBool,
    before_calls: Mutex<Vec<String>>,
    deleted_calls: Mutex<Vec<String>>,
}

#[async_trait]
impl ProjectLifecycleHook for RecordingProjectLifecycleHook {
    async fn before_delete_project(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Vec<ResourceBlocker>> {
        self.before_calls
            .lock()
            .unwrap()
            .push(project_id.to_owned());
        if self.block_delete.load(Ordering::SeqCst) {
            return Ok(vec![ResourceBlocker {
                kind: "extension_resource".to_owned(),
                id: "ext-1".to_owned(),
                label: "Active extension resource".to_owned(),
                detail: None,
            }]);
        }
        Ok(Vec::new())
    }

    async fn on_project_deleted(&self, project_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.fail_after_delete.load(Ordering::SeqCst),
            "notification failed"
        );
        self.deleted_calls
            .lock()
            .unwrap()
            .push(project_id.to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn project_entry_and_storage_rejections_are_safe_envelopes() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;
    let entry = crate::AdminEntryPolicy::new(&["https://allowed.example".into()], &[])?
        .protect(app.clone());
    let (status, denied) = send_json(&entry, &token, Method::GET, "/api/v1/projects", None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(denied["code"], "admin_entry_forbidden");
    assert_eq!(denied["commit_state"], "none");
    assert_eq!(denied["retryable"], false);
    let pool = gw.sqlite_pool().unwrap();
    let mut tx = pool.begin_write().await?;
    sqlx::query("CREATE TRIGGER reject_project BEFORE INSERT ON projects BEGIN SELECT RAISE(ABORT, 'internal storage diagnostic'); END").execute(&mut *tx).await?;
    tx.commit().await?;
    let (status, failure) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name":"Write"})),
    )
    .await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure["code"], "STORAGE_ERROR");
    assert_eq!(failure["message"], "Storage operation failed.");
    assert_eq!(failure["retryable"], false);
    assert!(!failure.to_string().contains("internal storage diagnostic"));
    Ok(())
}

#[tokio::test]
async fn project_post_commit_failure_does_not_invite_replay() -> anyhow::Result<()> {
    let hook = Arc::new(RecordingProjectLifecycleHook::default());
    hook.fail_after_delete.store(true, Ordering::SeqCst);
    let (_dir, _gw, app, token) = sqlite_app_fixture(Some(hook)).await?;
    let (status, created) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name":"Release"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let path = format!(
        "/api/v1/projects/{}",
        created["data"]["id"].as_str().unwrap()
    );
    let (status, failure) = send_json(&app, &token, Method::DELETE, &path, None).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure["commit_state"], "committed");
    assert_eq!(failure["retryable"], false);
    assert_eq!(
        send_json(&app, &token, Method::GET, &path, None).await?.0,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn default_project_exists_can_be_renamed_and_cannot_be_deleted() -> anyhow::Result<()> {
    let (_dir, _gw, app, token) = sqlite_app_fixture(None).await?;

    // List starts with the single built-in protected default project.
    let (status, body) = send_json(&app, &token, Method::GET, "/api/v1/projects", None).await?;
    assert_eq!(status, StatusCode::OK);
    let list = body["data"]["items"].as_array().expect("projects array");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], DEFAULT_PROJECT_ID);
    assert_eq!(list[0]["is_default"], true);
    assert_eq!(list[0]["name"], "Default");

    // Default project can be renamed and edited.
    let (status, updated) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{DEFAULT_PROJECT_ID}"),
        Some(json!({
            "name": "Primary Workspace",
            "description": "Default container for new keys"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["name"], "Primary Workspace");
    assert_eq!(
        updated["data"]["description"],
        "Default container for new keys"
    );
    assert_eq!(updated["data"]["is_default"], true);

    // Deleting the default project is rejected with 409 Conflict.
    let (status, err_body) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{DEFAULT_PROJECT_ID}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err_body["code"], "PROJECT_DEFAULT_PROTECTED_CONFLICT");
    assert_eq!(err_body["commit_state"], "none");
    assert_eq!(err_body["retryable"], false);
    assert!(err_body["message"].is_string());

    Ok(())
}

#[tokio::test]
async fn project_crud_delete_guards_and_lifecycle_hook_contract() -> anyhow::Result<()> {
    let hook = Arc::new(RecordingProjectLifecycleHook::default());
    let (_dir, _gw, app, token) = sqlite_app_fixture(Some(hook.clone())).await?;

    // Create a non-default project.
    let (status, created) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "name": "Project Alpha",
            "description": "Alpha workload",
            "rpm_limit": 120
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let alpha_id = created["data"]["id"].as_str().expect("alpha id").to_owned();
    assert_eq!(created["data"]["is_default"], false);
    assert_eq!(created["data"]["rpm_limit"], 120);

    // Duplicate project name is rejected with 409.
    let (status, dup) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "project alpha" })),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(dup["code"], "PROJECT_NAME_CONFLICT");

    // Default project stays pinned first in list.
    let (status, listed) = send_json(&app, &token, Method::GET, "/api/v1/projects", None).await?;
    assert_eq!(status, StatusCode::OK);
    let items = listed["data"]["items"].as_array().expect("list");
    assert_eq!(listed["data"]["total"], 2);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], DEFAULT_PROJECT_ID);
    assert_eq!(items[1]["id"], alpha_id);

    // Assign an API key to Project Alpha; deleting Project Alpha must be blocked (409).
    let (status, key_resp) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({
            "name": "Alpha Key",
            "project_id": alpha_id
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key_id = key_resp["data"]["id"].as_str().expect("key id").to_owned();
    assert_eq!(key_resp["data"]["project_id"], alpha_id);
    assert_eq!(key_resp["data"]["project_name"], "Project Alpha");

    let (status, blocked) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{alpha_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["code"], "resource_in_use");
    assert_eq!(blocked["blockers"][0]["kind"], "api_key");
    assert_eq!(blocked["blockers"][0]["id"], key_id);

    // Move the key to the default project; now Project Alpha is empty.
    let (status, moved) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/api-keys/{key_id}/rebind"),
        Some(json!({ "project_id": DEFAULT_PROJECT_ID })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["data"]["project_id"], DEFAULT_PROJECT_ID);

    // Extension hook can still block deletion before delete.
    hook.block_delete.store(true, Ordering::SeqCst);
    let (status, hook_blocked) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{alpha_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(hook_blocked["code"], "resource_in_use");
    assert_eq!(hook_blocked["blockers"][0]["kind"], "extension_resource");
    assert!(hook.deleted_calls.lock().unwrap().is_empty());

    // Once unblocked, deletion succeeds and invokes on_project_deleted.
    hook.block_delete.store(false, Ordering::SeqCst);
    let (status, deleted) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{alpha_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["ok"], true);
    assert_eq!(
        hook.deleted_calls.lock().unwrap().as_slice(),
        &[alpha_id.as_str()]
    );

    let (status, _) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/projects/{alpha_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn api_key_disclosure_requires_explicit_actions() -> anyhow::Result<()> {
    let (_dir, _, app, token) = sqlite_app_fixture(None).await?;
    let collection = "/api/v1/api-keys";
    let (status, created) = send_json(
        &app,
        &token,
        Method::POST,
        collection,
        Some(json!({"name":"client"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let id = created.pointer("/data/id").and_then(Value::as_str).unwrap();
    let original = created
        .pointer("/data/key")
        .and_then(Value::as_str)
        .unwrap();
    let path = format!("{collection}/{id}");
    for suffix in ["", "?limit=1"] {
        let (status, page) = send_json(
            &app,
            &token,
            Method::GET,
            &format!("{collection}{suffix}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page.pointer("/data/total"), Some(&json!(1)));
        assert!(page.pointer("/data/items/0/key_preview").is_some());
        assert!(page.pointer("/data/items/0/key").is_none());
        assert!(!page.to_string().contains(original));
    }
    for (method, body) in [
        (Method::GET, None),
        (Method::PATCH, Some(json!({"name":"edited"}))),
    ] {
        let (status, view) = send_json(&app, &token, method, &path, body).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(view.pointer("/data/key_preview").is_some());
        assert!(view.pointer("/data/key").is_none());
    }
    for invalid in [
        json!({"key":null}),
        json!({"project_id":"default"}),
        json!({"name":null}),
        json!({"is_enabled":null}),
        json!({"history_recall_enabled":null}),
        json!({"transparent_injection_enabled":null}),
    ] {
        assert_eq!(
            send_json(&app, &token, Method::PATCH, &path, Some(invalid))
                .await?
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let reveal = format!("{path}/reveal");
    assert_eq!(
        send_json(
            &app,
            &token,
            Method::POST,
            &format!("{reveal}?project_id=other"),
            None
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send_json(&app, &token, Method::POST, &reveal, None)
            .await?
            .1
            .pointer("/data/key"),
        Some(&json!(original))
    );
    let replacement = uuid::Uuid::new_v4().to_string();
    let (status, rotated) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("{path}/rotate"),
        Some(json!({"key":replacement})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rotated.pointer("/data/key"), Some(&json!(replacement)));
    assert_eq!(
        send_json(&app, &token, Method::POST, &reveal, None)
            .await?
            .1,
        rotated
    );
    Ok(())
}

#[tokio::test]
async fn api_key_defaults_to_default_project_supports_rebind_and_filter() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;

    let (status, p2) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Project Beta" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let beta_id = p2["data"]["id"].as_str().expect("beta id").to_owned();

    // Creating API key without project_id assigns it to the default project.
    let (status, k1) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Default Bound Key" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let k1_id = k1["data"]["id"].as_str().expect("k1 id").to_owned();
    let k1_token = k1["data"]["key"].as_str().expect("k1 token").to_owned();
    assert_eq!(k1["data"]["project_id"], DEFAULT_PROJECT_ID);

    // AuthAccessStore propagates project_id on lookup.
    let auth_record = gw
        .storage
        .auth()
        .expect("auth store")
        .find_api_key(&k1_token)
        .await?
        .expect("auth record");
    assert_eq!(auth_record.project_id, DEFAULT_PROJECT_ID);

    // Nonexistent project rejected on create and update.
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Bad Project Key", "project_id": "does-not-exist" })),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/api-keys/{k1_id}/rebind"),
        Some(json!({ "project_id": "does-not-exist" })),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Rebind k1 to Project Beta and verify AuthAccessStore cache invalidates.
    let (status, updated) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/api-keys/{k1_id}/rebind"),
        Some(json!({ "project_id": beta_id })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["project_id"], beta_id);
    assert_eq!(updated["data"]["project_name"], "Project Beta");

    let refreshed_record = gw
        .storage
        .auth()
        .expect("auth store")
        .find_api_key(&k1_token)
        .await?
        .expect("refreshed auth record");
    assert_eq!(refreshed_record.project_id, beta_id);

    // Filter GET /api/v1/api-keys?project_id=...
    let (status, filtered_beta) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/api-keys?project_id={beta_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered_beta["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_beta["data"]["items"][0]["id"], k1_id);

    let (status, filtered_default) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/api-keys?project_id={DEFAULT_PROJECT_ID}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        filtered_default["data"]["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    Ok(())
}

#[tokio::test]
async fn principals_in_same_project_remain_strictly_isolated() -> anyhow::Result<()> {
    let (_dir, gw, app, token) = sqlite_app_fixture(None).await?;

    let (status, proj) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Shared Project" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let project_id = proj["data"]["id"].as_str().unwrap().to_owned();

    // Two distinct API keys sharing the exact same Project.
    let (status, k1) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Key A", "project_id": project_id })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key_a_id = k1["data"]["id"].as_str().unwrap().to_owned();

    let (status, k2) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Key B", "project_id": project_id })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key_b_id = k2["data"]["id"].as_str().unwrap().to_owned();

    // Seed observation content & redaction mapping for Key A only; Key B must remain isolated.
    let secret = "sk-live-sharedprojectsecret1234567890";
    let text = format!("token is {secret}");
    let obs_a = seed_observation_input(&gw, &key_a_id, &text).await?;
    let obs_b = seed_observation_input(&gw, &key_b_id, &text).await?;
    seed_credential_mapping(&gw, &key_a_id, secret).await?;

    assert_ne!(
        obs_a.input_content_ids[0], obs_b.input_content_ids[0],
        "principals in the same project must not share content rows"
    );

    let (status, body) = send_json(
        &app,
        &token,
        Method::GET,
        &format!(
            "/api/v1/observations/contents?ids={},{}&interaction_ids={},{}",
            obs_a.input_content_ids[0],
            obs_b.input_content_ids[0],
            obs_a.interaction_id,
            obs_b.interaction_id
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let contents = body["data"]["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 2);
    // Key A's content is masked by Key A's redaction mapping; Key B's is unmasked because
    // redaction mappings are strictly Principal-scoped, not Project-scoped.
    assert_ne!(contents[0]["body"].as_str().unwrap(), text);
    assert_eq!(contents[1]["body"].as_str().unwrap(), text);

    Ok(())
}

async fn full_app_fixture() -> anyhow::Result<(tempfile::TempDir, Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let admin_router = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth.clone(), AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let proxy_router = stravia_core::proxy::server::create_router(gateway.clone());
    let app = proxy_router.merge(admin_router);
    let tokens = auth.login_native().await?;
    Ok((dir, gateway, app, tokens.access_token))
}

async fn start_mock_openai_upstream() -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
    use axum::{Router, routing::post};
    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            axum::Json(json!({
                "id": "chatcmpl-mock",
                "object": "chat.completion",
                "created": 1_700_000_000,
                "model": "upstream-model",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                    "total_tokens": 15
                }
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });
    Ok((format!("http://{addr}/v1"), handle))
}

async fn send_proxy_json(
    app: &axum::Router,
    api_key: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, axum::http::HeaderMap, Value)> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {api_key}"));
    let body = if let Some(payload) = body {
        req = req.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&payload)?)
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(req.body(body)?).await?;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }))
    };
    Ok((status, headers, json))
}

#[tokio::test]
async fn admin_api_removes_per_key_model_whitelist_from_create_update_and_read()
-> anyhow::Result<()> {
    let (_dir, _gw, app, token) = full_app_fixture().await?;

    // Creating an API key with allow_all_models or model_ids is rejected.
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({
            "name": "Bad Key",
            "allow_all_models": false,
            "model_ids": []
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Creating a valid API key succeeds and its JSON omits allow_all_models & model_ids.
    let (status, created) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Clean Key" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key_id = created["data"]["id"].as_str().unwrap().to_owned();
    assert!(created["data"].get("allow_all_models").is_none());
    assert!(created["data"].get("model_ids").is_none());

    // Updating an API key with allow_all_models is rejected.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/api-keys/{key_id}"),
        Some(json!({ "allow_all_models": false })),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    Ok(())
}

#[tokio::test]
async fn project_route_allowlist_and_dual_layer_quotas_enforce_distinguishable_errors()
-> anyhow::Result<()> {
    let (_dir, gw, app, token) = full_app_fixture().await?;
    let (upstream_url, upstream_handle) = start_mock_openai_upstream().await?;

    // Create provider + two inference routes: route-a and route-b.
    let provider = gw
        .storage
        .providers()
        .create(stravia_core::db::models::CreateProviderRecord {
            name: "mock-openai".into(),
            vendor: Some("openai".into()),
            protocol: "openai-compatible".into(),
            base_url: upstream_url,
            preset_key: Some("openai".into()),
            channel: Some("default".into()),
            models_source: Some("catalog".into()),
            static_models: None,
            api_key: "sk-upstream-test".into(),
            adapter_credentials: r#"{"apiKey":"sk-upstream-test"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let provider_id = provider.id;

    for upstream_model in ["upstream-a", "upstream-b"] {
        let (status, pm) = send_json(
            &app,
            &token,
            Method::POST,
            &format!("/api/v1/providers/{provider_id}/models"),
            Some(json!({
                "model_id": upstream_model,
                "metadata": {
                    "id": upstream_model,
                    "name": upstream_model,
                    "modalities": { "input": ["text"], "output": ["text"] }
                }
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "create provider model {upstream_model}: {pm}"
        );
    }

    let (status, route_a) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/models",
        Some(json!({
            "purpose": "inference",
            "model_id": "route-a",
            "targets": [{ "backend_kind": "provider", "provider_id": provider_id, "model": "upstream-a" }]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "create route-a: {route_a}");
    let route_a_id = route_a["data"]["id"].as_str().unwrap().to_owned();

    let (status, route_b) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/models",
        Some(json!({
            "purpose": "inference",
            "model_id": "route-b",
            "targets": [{ "backend_kind": "provider", "provider_id": provider_id, "model": "upstream-b" }]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "create route-b: {route_b}");

    // Create a project restricted to route-a.
    let (status, proj) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "name": "Restricted Project",
            "allow_all_models": false,
            "model_ids": [route_a_id]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "create project: {proj}");
    let project_id = proj["data"]["id"].as_str().unwrap().to_owned();

    // Create two API keys in this project.
    let (status, k1) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Key 1", "project_id": project_id, "rpm_limit": 10 })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key1_id = k1["data"]["id"].as_str().unwrap().to_owned();
    let key1_secret = k1["data"]["key"].as_str().unwrap().to_owned();

    let (status, k2) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/api-keys",
        Some(json!({ "name": "Key 2", "project_id": project_id, "rpm_limit": 10 })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let key2_secret = k2["data"]["key"].as_str().unwrap().to_owned();

    // 1. /v1/models only exposes route-a.
    let (status, _, models_body) =
        send_proxy_json(&app, &key1_secret, Method::GET, "/v1/models", None).await?;
    assert_eq!(status, StatusCode::OK);
    let model_ids: Vec<&str> = models_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(model_ids, vec!["route-a"]);

    // 2. Requesting route-b is rejected with 403 before upstream.
    let chat_req = |model: &str| {
        json!({
            "model": model,
            "messages": [{ "role": "user", "content": "hi" }]
        })
    };
    let (status, _, denied) = send_proxy_json(
        &app,
        &key1_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-b")),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "route-b denied: {denied}");

    // 3. Project RPM = 2 shared across Key 1 and Key 2: first 2 pass admission (reaching
    // upstream/vendor dispatch), 3rd hits project RPM with 429 STRAVIA_PROJECT_RPM_LIMIT.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{project_id}"),
        Some(json!({ "rpm_limit": 2 })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (s1, _, b1) = send_proxy_json(
        &app,
        &key1_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert!(
        !matches!(
            s1,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        ),
        "req 1 should pass admission: {s1} {b1}"
    );
    let (s2, _, b2) = send_proxy_json(
        &app,
        &key2_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert!(
        !matches!(
            s2,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        ),
        "req 2 should pass admission: {s2} {b2}"
    );
    let (s3, h3, b3) = send_proxy_json(
        &app,
        &key2_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert_eq!(
        s3,
        StatusCode::TOO_MANY_REQUESTS,
        "req 3 should hit project RPM: {b3}"
    );
    assert!(h3.contains_key("retry-after"));
    assert_eq!(b3["error"]["type"], "STRAVIA_PROJECT_RPM_LIMIT");

    // 4. Disable project -> 403 with project-specific message (distinguishable from key disabled).
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{project_id}"),
        Some(json!({ "is_enabled": false, "rpm_limit": null })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send_proxy_json(
        &app,
        &key1_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "disabled project: {body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("project"),
        "expected project message: {body}"
    );

    // 5. Projects do not support expiration: unknown field `expires_at` is rejected,
    // and re-enabling the project restores access.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{project_id}"),
        Some(json!({ "is_enabled": true, "expires_at": "2020-01-01T00:00:00Z" })),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Re-enable project & verify project spend reset endpoint works independently of key spend.
    let (status, restored) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/projects/{project_id}"),
        Some(json!({ "is_enabled": true })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(restored["data"].get("expires_at").is_none());

    // Reset project spend via admin endpoint.
    let (status, reset_body) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/projects/{project_id}/spend/reset"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "reset project spend: {reset_body}");
    assert_eq!(reset_body["data"]["spent"], "0");
    assert!(reset_body["data"]["reset_at"].is_string());

    // Disable Key 1 while project is active -> 403 with key-specific message (distinct from project disabled).
    let (status, _) = send_json(
        &app,
        &token,
        Method::PATCH,
        &format!("/api/v1/api-keys/{key1_id}"),
        Some(json!({ "is_enabled": false })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send_proxy_json(
        &app,
        &key1_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "disabled key: {body}");
    assert!(
        !body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("project"),
        "expected key message, not project: {body}"
    );

    // Key 2 in the same project still passes auth/policy/quota admission!
    let (status, _, body) = send_proxy_json(
        &app,
        &key2_secret,
        Method::POST,
        "/v1/chat/completions",
        Some(chat_req("route-a")),
    )
    .await?;
    assert!(
        !matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
        ),
        "key 2 still passes admission: {status} {body}"
    );

    let _ = gw;
    upstream_handle.abort();
    Ok(())
}

#[tokio::test]
async fn project_reads_filter_before_paging_and_delete_requires_global_permission()
-> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Policy(Option<String>);
    #[async_trait]
    impl AdminAuthorizer for Policy {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if self.0.is_some()
                && ((resource.project_id == self.0.as_deref() && resource.kind != "http_route")
                    || (resource.kind == "project"
                        && action == AdminAction::Write
                        && resource.project_id.is_none()))
            {
                return Err(AuthorizationDenied::forbidden("denied", "Access denied"));
            }
            Ok(())
        }
    }
    let (_dir, gw, console, token) = sqlite_app_fixture(None).await?;
    let (_, created) = send_json(
        &console,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name":"Other"})),
    )
    .await?;
    let other = created["data"]["id"].as_str().unwrap();
    let mut keys = Vec::new();
    for project in [DEFAULT_PROJECT_ID, other] {
        let (status, key) = send_json(
            &console,
            &token,
            Method::POST,
            "/api/v1/api-keys",
            Some(json!({"name":"Test", "project_id":project})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        keys.push(format!(
            "/api/v1/api-keys/{}",
            key["data"]["id"].as_str().unwrap()
        ));
    }
    let projects = "/api/v1/projects";
    let list = "/api/v1/api-keys?limit=1";
    for path in [projects, list] {
        let (_, page) = send_json(&console, &token, Method::GET, path, None).await?;
        assert_eq!(page["data"]["total"], 2);
    }
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    auth.authorizer = Arc::new(Policy(Some(other.into())));
    let principal = auth.auth_provider.authenticate(&token).await?;
    let restricted = create_router(
        gw.clone(),
        auth,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let scoped = |ids| {
        let user = AdminPrincipal {
            project_scopes: Some(ids),
            ..principal.clone()
        };
        create_router_inner(
            gw.clone(),
            None,
            Arc::new(crate::CeCapabilityProvider),
            None,
            None,
            None,
        )
        .layer(Extension(user.to_session()))
        .layer(Extension(user))
        .layer(Extension(Arc::new(Policy(None)) as Arc<dyn AdminAuthorizer>))
    };
    for (method, suffix) in [
        (Method::GET, ""),
        (Method::PATCH, ""),
        (Method::POST, "/spend/reset"),
        (Method::GET, "/models"),
        (Method::GET, "/capabilities"),
        (Method::PUT, "/features/web-fetch"),
        (Method::GET, "/redaction/custom-rules"),
        (Method::POST, "/redaction/custom-rules"),
    ] {
        let path = format!("{projects}/{other}{suffix}");
        assert_eq!(
            send_json(&restricted, &token, method, &path, None).await?.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        send_json(&restricted, &token, Method::POST, projects, None)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    for (method, suffix, input) in [
        (Method::GET, "", None),
        (Method::GET, "/capabilities", None),
        (
            Method::PUT,
            "/features/web-fetch",
            Some(json!({"mode":"inherit"})),
        ),
    ] {
        let path = format!("{projects}/def%61ult{suffix}");
        assert_eq!(
            send_json(&restricted, &token, method, &path, input)
                .await?
                .0,
            StatusCode::OK,
            "{path}"
        );
    }
    let empty = scoped(vec![]);
    for project in [other, " missing "] {
        let (status, _) = send_json(
            &empty,
            &token,
            Method::POST,
            "/api/v1/api-keys",
            Some(json!({"name":"Denied", "project_id":project})),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    for key in &keys {
        assert_eq!(
            send_json(&empty, &token, Method::POST, &format!("{key}/reveal"), None)
                .await?
                .0,
            StatusCode::NOT_FOUND
        );
    }
    for app in [&restricted, &scoped(vec![DEFAULT_PROJECT_ID.into()])] {
        for path in [projects, list] {
            let (status, page) = send_json(app, &token, Method::GET, path, None).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(page["data"]["total"], 1);
            assert_eq!(
                page["data"]["items"][0][if path == projects { "id" } else { "project_id" }],
                DEFAULT_PROJECT_ID
            );
        }
        assert_eq!(
            send_json(app, &token, Method::GET, &keys[0], None).await?.0,
            StatusCode::OK
        );
        let missing = "/api/v1/api-keys/missing";
        let absent = send_json(app, &token, Method::GET, missing, None).await?;
        assert_eq!(absent.0, StatusCode::NOT_FOUND);
        assert_eq!(
            send_json(app, &token, Method::GET, &keys[1], None).await?,
            absent
        );
        assert_eq!(
            send_json(
                app,
                &token,
                Method::GET,
                &format!("{}?project_id=", keys[0]),
                None
            )
            .await?
            .0,
            StatusCode::BAD_REQUEST
        );
        for path in [&keys[0][..], &keys[1], missing, "/api/v1/api-keys"] {
            let path = format!("{path}?project_id={other}");
            assert_eq!(
                send_json(app, &token, Method::GET, &path, None).await?.0,
                StatusCode::FORBIDDEN
            );
        }
    }
    for path in [projects, list] {
        let (_, page) = send_json(&scoped(vec![]), &token, Method::GET, path, None).await?;
        assert_eq!(page["data"], json!({"items":[], "total":0}));
    }
    assert_eq!(
        send_json(
            &scoped(vec![other.into()]),
            &token,
            Method::DELETE,
            &format!("{projects}/{other}"),
            None
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    for path in ["stats/overview", "observations/interactions"] {
        for suffix in [String::new(), format!("?project_id={other}")] {
            let (status, _) = send_json(
                &restricted,
                &token,
                Method::GET,
                &format!("/api/v1/{path}{suffix}"),
                None,
            )
            .await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

#[tokio::test]
async fn project_key_queries_and_mutations_share_the_same_scope() -> anyhow::Result<()> {
    let (_dir, _gw, app, token) = sqlite_app_fixture(None).await?;
    let (_, project) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"name":"Scoped"})),
    )
    .await?;
    let project_id = project["data"]["id"].as_str().unwrap();
    let collection = format!("/api/v1/api-keys?project_id={project_id}");
    for (path, name) in [
        ("/api/v1/api-keys", "Same"),
        (&collection, "Other"),
        (&collection, "Same"),
    ] {
        let (status, _) = send_json(
            &app,
            &token,
            Method::POST,
            path,
            Some(json!({"name":name, "history_recall_enabled":true})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, result) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("{collection}&search=SAM&limit=1"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["data"]["total"], 1);
    let key = &result["data"]["items"][0];
    assert_eq!(key["name"], "Same");
    assert_eq!(key["project_id"], project_id);
    let path = format!("/api/v1/api-keys/{}", key["id"].as_str().unwrap());
    let wrong = format!("{path}?project_id={DEFAULT_PROJECT_ID}");
    for (method, input) in [
        (Method::GET, None),
        (Method::PATCH, Some(json!({"name":"Changed"}))),
        (Method::DELETE, None),
    ] {
        let (status, _) = send_json(&app, &token, method, &wrong, input).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, _) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("{path}/spend/reset?project_id={DEFAULT_PROJECT_ID}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let scoped = format!("{path}?project_id={project_id}");
    for (method, url) in [(Method::PATCH, &scoped), (Method::POST, &collection)] {
        let (status, _) = send_json(
            &app,
            &token,
            method,
            url,
            Some(json!({"name":"Move", "project_id": DEFAULT_PROJECT_ID})),
        )
        .await?;
        assert!(status.is_client_error());
    }
    let (_, result) = send_json(&app, &token, Method::GET, &scoped, None).await?;
    assert_eq!(result["data"]["name"], "Same");
    let (status, updated) = send_json(
        &app,
        &token,
        Method::PATCH,
        &scoped,
        Some(json!({"name":"Updated"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["history_recall_enabled"], true);
    Ok(())
}
