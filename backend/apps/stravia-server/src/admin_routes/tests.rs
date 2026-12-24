use std::path::Path;
use std::sync::Arc;
use stravia_admin::GatewayAdminExt;

use super::*;
use crate::AdminMode;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use stravia_admin::identity::AdminAuth;
use stravia_core::config::GatewayConfig;
use stravia_core::storage::MemoryStorage;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

async fn memory_gateway(data_dir: &Path) -> anyhow::Result<Gateway> {
    stravia_core::test_support::enable_shared_test_cache();
    Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await
}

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

/// 内容端点测试夹具：带管理员令牌的路由与同一个 Gateway。
fn desktop_admin_router(gateway: Gateway, auth: AdminAuth) -> axum::Router {
    create_router(
        gateway,
        AdminHttpState::single_admin(auth, AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    )
}

async fn contents_fixture(directory: &Path) -> anyhow::Result<(Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway.clone(), auth.clone());
    let tokens = auth.login_native().await?;
    Ok((gateway, app, tokens.access_token))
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
async fn desktop_cli_tools_require_oauth_and_read_the_current_project() -> anyhow::Result<()> {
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
                assert_eq!(response.headers()["cache-control"], "no-store");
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

pub(super) async fn desktop_cli_token(gateway: &Gateway, native: &str) -> anyhow::Result<String> {
    use serde_json::{from_value, json};
    use stravia_admin::identity::cli::CliAuth;
    let state =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Desktop);
    let user = state.auth_provider.authenticate(native).await?;
    let cli = CliAuth::new(
        gateway.storage.clone(),
        state.auth_provider,
        state.authorizer,
    );
    let redirect = "http://127.0.0.1:8888/callback";
    let callback=cli.decide(&user,from_value(json!({
        "client_id":"stravia-cli","response_type":"code","redirect_uri":redirect,"state":"login","code_challenge_method":"S256",
        "code_challenge":"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    }))?,true,Some("default".into())).await?;
    let code = callback
        .query_pairs()
        .find(|(key, _)| key == "code")
        .unwrap()
        .1;
    Ok(cli.exchange(from_value(json!({
        "client_id":"stravia-cli","grant_type":"authorization_code","code":code,"redirect_uri":redirect,
        "code_verifier":"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
    }))?).await?.access_token)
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
            assert_eq!(response.headers()["cache-control"], "no-store");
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
async fn observation_scope_is_identical_for_cookie_and_oauth() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Scoped;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Scoped {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if action != AdminAction::Read
                || (resource.kind == "observation"
                    && (resource.project_id != Some("default") || resource.id == Some("denied")))
            {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            } else {
                Ok(())
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, _, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Server);
    auth.authorizer = Arc::new(Scoped);
    let app = crate::admin_entry::AdminEntryPolicy::new(&[], &[])?.protect(create_router(
        gateway,
        auth,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    ));
    for cli in [true, false] {
        for path in [
            "interactions",
            "contents?ids=1",
            "interactions/denied?project_id=default",
            "interactions/denied/events?project_id=default",
            "interactions/denied/live?project_id=default",
            "events",
            "client-errors/run/denied?project_id=default",
            "upstream-errors/denied?project_id=default",
            "rejections/denied?project_id=default",
            "client-errors",
            "client-error-groups",
            "upstream-errors",
            "rejections",
        ] {
            let req =
                Request::get(format!("/api/v1/observations/{path}")).header("host", "localhost");
            let req = if cli {
                req.header("authorization", format!("Bearer {token}"))
            } else {
                req.header("cookie", format!("stravia_access={native}"))
            };
            let response = app.clone().oneshot(req.body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{cli} {path}");
        }
        for (filters, csrf, status) in [
            ("{}", true, 403),
            (r#"{"project_id":"default"}"#, true, 200),
            (
                r#"{"project_id":"default"}"#,
                false,
                if cli { 200 } else { 403 },
            ),
        ] {
            let req = Request::post("/api/v1/observations/interactions/changes")
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json");
            let req = if cli {
                req.header("authorization", format!("Bearer {token}"))
            } else {
                req.header("cookie", format!("stravia_access={native}"))
            };
            let req = if csrf {
                req.header("x-stravia-csrf", "1")
            } else {
                req
            };
            let response = app
                .clone()
                .oneshot(req.body(Body::from(format!(r#"{{"filters":{filters},"roots":[]}}"#)))?)
                .await?;
            assert_eq!(response.status().as_u16(), status, "{cli} {filters} {csrf}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn observation_oauth_reads_registered_project_and_global_targets() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    for project in [None, Some("default")] {
        for (path, expected) in [
            ("interactions", 200),
            ("contents?ids=1", 200),
            ("interactions/missing", 404),
            ("interactions/missing/events", 404),
            // 全局订阅允许监听尚未落库的交互；项目订阅必须先验证历史归属。
            (
                "interactions/missing/live",
                if project.is_some() { 404 } else { 200 },
            ),
            ("events", 200),
            ("client-errors/run/missing", 404),
            ("upstream-errors/missing", 404),
            ("rejections/missing", 404),
            ("client-errors", 200),
            (
                "client-error-groups",
                if project.is_some() { 200 } else { 400 },
            ),
            ("upstream-errors", 200),
            ("rejections", 200),
        ] {
            let mut uri = format!("/api/v1/observations/{path}");
            if let Some(id) = project {
                uri.push(if path.contains('?') { '&' } else { '?' });
                uri.push_str(&format!("project_id={id}"));
            }
            let response = app
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status().as_u16(), expected, "{project:?} {path}");
            if path == "events" || (path.ends_with("/live") && expected == 200) {
                assert_eq!(response.headers()["content-type"], "text/event-stream");
            }
            if path.starts_with("contents") {
                assert_eq!(response.headers()["cache-control"], "private, no-cache");
                let url = if project.is_some() {
                    "/api/v1/observations/contents?ids=1&project_id=default"
                } else {
                    "/api/v1/observations/contents?ids=1"
                };
                let cached = app
                    .clone()
                    .oneshot(
                        Request::get(url)
                            .header("authorization", format!("Bearer {token}"))
                            .header("if-none-match", &response.headers()["etag"])
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(cached.status(), 304);
                assert_eq!(cached.headers()["cache-control"], "private, no-cache");
                assert_eq!(cached.headers()["etag"], response.headers()["etag"]);
            }
        }
        let body = serde_json::json!({"filters":{"project_id":project},"roots":[]});
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/observations/interactions/changes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), 200);
    }
    Ok(())
}

async fn get_contents(
    app: &axum::Router,
    token: &str,
    ids: &[i64],
    if_none_match: Option<&str>,
) -> anyhow::Result<(StatusCode, Option<String>, serde_json::Value)> {
    let joined = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let mut request = Request::get(format!("/api/v1/observations/contents?ids={joined}"))
        .header("authorization", format!("Bearer {token}"));
    if let Some(value) = if_none_match {
        request = request.header("if-none-match", value);
    }
    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
    let status = response.status();
    let etag = response
        .headers()
        .get("etag")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?;
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, etag, body))
}

#[tokio::test]
async fn project_observation_requests_exclude_unattributed_history() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let seeded = gateway
        .admin()
        .seed_observation_input("unknown", "unassigned")
        .await?;
    let id = seeded.interaction_id;
    for (path, status) in [
        (
            format!("interactions/{id}?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("interactions/{id}/events?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("interactions/{id}/live?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "contents?ids={}&project_id=default",
                seeded.input_content_ids[0]
            ),
            StatusCode::OK,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/observations/{path}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
        if status == StatusCode::OK {
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            assert_eq!(body["data"]["contents"], serde_json::json!([]));
        }
    }
    Ok(())
}

const CONTENT_SECRET: &str = "sk-live-abcdefghijklmnopqrstuvwxyz";
const CONTENT_SECRET_ROTATED: &str = "sk-live-0123456789abcdefghijklmnop";

#[tokio::test]
async fn observation_contents_scope_visibility_and_mask_per_owner() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let admin = gateway.admin();
    let text = format!("use {CONTENT_SECRET} for the call");
    let owner = admin.seed_observation_input("owner-a", &text).await?;
    let other = admin.seed_observation_input("owner-b", &text).await?;
    admin
        .seed_credential_mapping("owner-a", CONTENT_SECRET)
        .await?;
    let owner_id = owner.input_content_ids[0];
    let other_id = other.input_content_ids[0];
    assert_ne!(owner_id, other_id, "不同主体的相同正文不共享内容行");

    // 未知 id 被静默省略，顺序遵循请求，且不泄露存在性。
    let (status, _, body) =
        get_contents(&app, &token, &[other_id, 9_000_000_000, owner_id], None).await?;
    assert_eq!(status, StatusCode::OK);
    let contents = body["data"]["contents"].as_array().expect("contents");
    let ids: Vec<i64> = contents
        .iter()
        .map(|content| content["content_id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, vec![other_id, owner_id]);
    assert_eq!(contents[0]["body"], text, "没有映射的主体不遮蔽");
    assert_eq!(contents[0]["format"], "text");
    assert_eq!(contents[0]["raw_len"], text.len());
    let masked = contents[1]["body"].as_str().expect("masked text");
    assert!(!masked.contains(CONTENT_SECRET), "{masked}");
    assert!(masked.contains("***"), "{masked}");
    assert!(
        contents[1].get("digest").is_none(),
        "digest 只用于 ETag，不进入响应"
    );

    // 全部不可见时返回空集合而不是 404。
    let (status, _, body) = get_contents(&app, &token, &[9_000_000_001], None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["contents"], serde_json::json!([]));
    Ok(())
}

#[tokio::test]
async fn observation_contents_enforce_owner_before_cache_validation() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Deny(String);
    #[async_trait::async_trait]
    impl AdminAuthorizer for Deny {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            _: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "observation" && resource.id == Some(&self.0) {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            } else {
                Ok(())
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    let admin = gateway.admin();
    let denied = admin
        .seed_observation_input("a", "X-Auth-Token private")
        .await?;
    let other = admin.seed_observation_input("b", "public").await?;
    let ids = denied.input_content_ids;
    let old = format!("\"{}\"", admin.observation_contents(&ids, None).await?.etag);
    let (status, etag, body) = get_contents(&app, &token, &ids, Some(&old)).await?;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["contents"][0]["body"], "[redacted]");
    assert_eq!(
        get_contents(&app, &token, &ids, etag.as_deref()).await?.0,
        304
    );
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Server);
    auth.authorizer = Arc::new(Deny(denied.interaction_id));
    let restricted = create_router(
        gateway,
        auth,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    );
    assert_eq!(
        get_contents(&restricted, &token, &other.input_content_ids, None)
            .await?
            .0,
        200
    );
    assert_eq!(
        get_contents(&restricted, &token, &ids, etag.as_deref())
            .await?
            .0,
        403
    );
    assert_eq!(
        get_contents(
            &restricted,
            &token,
            &[other.input_content_ids[0], ids[0]],
            None
        )
        .await?
        .0,
        403
    );
    Ok(())
}

#[tokio::test]
async fn observation_contents_etag_tracks_bodies_and_mapping_version() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let admin = gateway.admin();
    let seeded = admin
        .seed_observation_input("owner-a", &format!("use {CONTENT_SECRET}"))
        .await?;
    admin
        .seed_credential_mapping("owner-a", CONTENT_SECRET)
        .await?;
    let ids = seeded.input_content_ids;

    let (status, etag, first) = get_contents(&app, &token, &ids, None).await?;
    assert_eq!(status, StatusCode::OK);
    let etag = etag.expect("etag header");
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    let stale = etag.replace("obs-v3-", "obs-v2-");
    assert_eq!(
        get_contents(&app, &token, &ids, Some(&stale)).await?.0,
        StatusCode::OK
    );

    // 同样的正文与映射：重复请求得到同一 ETag，带 If-None-Match 时 304 且无正文。
    let (status, again, repeated) = get_contents(&app, &token, &ids, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again.as_deref(), Some(etag.as_str()));
    assert_eq!(repeated, first);
    let (status, _, empty) = get_contents(&app, &token, &ids, Some(&etag)).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(empty.is_null());
    let (status, _, _) = get_contents(&app, &token, &ids, Some("\"stale\"")).await?;
    assert_eq!(status, StatusCode::OK, "不匹配的 ETag 必须返回完整响应");
    let listed = format!("\"other\", {etag}");
    let (status, _, _) = get_contents(&app, &token, &ids, Some(&listed)).await?;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "If-None-Match 列表中任一命中即 304"
    );
    let weak = format!("W/{etag}");
    let (status, _, empty) = get_contents(&app, &token, &ids, Some(&weak)).await?;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "反向代理压缩生成的弱 ETag 必须按 RFC 9110 弱比较命中 304"
    );
    assert!(empty.is_null());
    let weak_listed = format!("W/\"other\", W/{etag}");
    let (status, _, _) = get_contents(&app, &token, &ids, Some(&weak_listed)).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let (status, _, _) = get_contents(&app, &token, &ids, Some("W/\"stale\"")).await?;
    assert_eq!(status, StatusCode::OK, "不匹配的弱 ETag 必须返回完整响应");
    let (status, _, _) = get_contents(&app, &token, &ids, Some("*")).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    // 映射版本变化后，旧 ETag 失效，客户端必须重新拉取遮蔽后的正文。
    admin
        .seed_credential_mapping("owner-a", CONTENT_SECRET_ROTATED)
        .await?;
    let (status, changed, _) = get_contents(&app, &token, &ids, Some(&etag)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(changed.as_deref(), Some(etag.as_str()));
    Ok(())
}

#[tokio::test]
async fn observation_contents_responses_require_revalidation_before_reuse() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let seeded = gateway
        .admin()
        .seed_observation_input("owner-a", "cacheable body")
        .await?;
    let uri = format!(
        "/api/v1/observations/contents?ids={}",
        seeded.input_content_ids[0]
    );
    let request = |if_none_match: Option<&str>| -> anyhow::Result<Request<Body>> {
        let mut request = Request::get(&uri).header("authorization", format!("Bearer {token}"));
        if let Some(etag) = if_none_match {
            request = request.header("if-none-match", etag);
        }
        Ok(request.body(Body::empty())?)
    };

    let full = app.clone().oneshot(request(None)?).await?;
    assert_eq!(full.status(), StatusCode::OK);
    let etag = full
        .headers()
        .get("etag")
        .expect("etag header")
        .to_str()?
        .to_owned();
    assert_eq!(
        full.headers().get("cache-control").expect("cache-control"),
        "private, no-cache",
        "正文随凭据映射变化，必须每次重新验证"
    );

    let not_modified = app.clone().oneshot(request(Some(&etag))?).await?;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        not_modified
            .headers()
            .get("etag")
            .expect("304 必须回带 ETag"),
        etag.as_str()
    );
    assert_eq!(
        not_modified
            .headers()
            .get("cache-control")
            .expect("cache-control"),
        "private, no-cache"
    );
    Ok(())
}

#[tokio::test]
async fn observation_contents_accepts_the_id_cap_and_requires_admin() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let at_cap: Vec<i64> = (1..=256).collect();
    let (status, _, body) = get_contents(&app, &token, &at_cap, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["contents"], serde_json::json!([]));

    let denied = app
        .oneshot(Request::get("/api/v1/observations/contents?ids=1").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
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
    let archive_body = to_bytes(archive.into_body(), usize::MAX).await?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive_body.to_vec()))?;
    let mut names = archive
        .file_names()
        .map(|name| name.map(|name| name.into_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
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
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn platform_errors_and_debug_routes_enforce_auth_and_contract() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway.clone(), auth.clone());
    let tokens = auth.login_native().await?;

    // 未鉴权访问平台错误列表必须返回 401。
    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/observations/platform-errors").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // 鉴权后可查询常驻飞行记录器状态。
    let debug_state = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/debug")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(debug_state.status(), StatusCode::OK);
    let debug_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(debug_state.into_body(), usize::MAX).await?)?;
    assert_eq!(debug_json["data"]["always_on"], true);

    // 平台错误列表与过滤参数可正常响应，未知 op_id 返回 404。
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/platform-errors?domain=mcp")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(list.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(list.into_body(), usize::MAX).await?)?;
    assert!(list_json["data"]["items"].is_array());

    let missing = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/platform-errors/nonexistent-op")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 清空调试数据端点正常工作。
    let cleared = app
        .oneshot(
            Request::delete("/api/v1/observations/debug")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(cleared.status(), StatusCode::OK);

    gateway.shutdown().await;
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
async fn provider_allowance_routes_share_the_core_contract() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/provider-allowances").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json, serde_json::json!({ "data": {"items":[],"total":0} }));

    for request in [
        Request::get("/api/v1/provider-allowances/missing").body(Body::empty())?,
        Request::post("/api/v1/provider-allowances/missing/refresh").body(Body::empty())?,
    ] {
        let missing = app.clone().oneshot(request).await?;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(missing.into_body(), usize::MAX).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(json["message"], "provider allowance is unavailable");
        assert_eq!(json["code"], "PROVIDER_ALLOWANCE_UNAVAILABLE");
    }
    Ok(())
}

#[tokio::test]
async fn provider_allowance_reset_requires_admin_and_complete_request() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let path = "/api/v1/provider-allowances/missing/reset";

    let denied = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"grant_id":"grant","request_id":"00000000-0000-4000-8000-000000000000"}"#,
                ))?,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let unknown=app.clone().oneshot(Request::post(path).header("authorization",format!("Bearer {token}")).header("content-type","application/json").body(Body::from(r#"{"grant_id":"grant","request_id":"00000000-0000-4000-8000-000000000000","retry":true}"#))?).await?;
    assert_eq!(unknown.status(), StatusCode::CONFLICT);
    let result: serde_json::Value =
        serde_json::from_slice(&to_bytes(unknown.into_body(), usize::MAX).await?)?;
    assert_eq!(result["commit_state"], "unknown");
    assert_eq!(result["retryable"], false);
    assert_eq!(result["code"], "PROVIDER_ALLOWANCE_RESET_UNKNOWN_REQUEST");
    let incomplete = app
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"grant_id":"grant"}"#))?,
        )
        .await?;
    assert_eq!(incomplete.status(), StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

async fn model_allowance_provider(gateway: &Gateway, name: &str) -> anyhow::Result<Provider> {
    gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: name.into(),
            vendor: Some("custom".into()),
            protocol: "openai-compatible".into(),
            base_url: "http://127.0.0.1:9".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "none".into(),
            proxy_mode: "none".into(),
        })
        .await
}

#[tokio::test]
async fn model_allowance_summaries_require_an_available_unsuspended_model() -> anyhow::Result<()> {
    use stravia_core::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    let directory = tempfile::tempdir()?;
    let gateway = memory_gateway(directory.path()).await?;
    let now = chrono::Utc::now();
    let until_ms = now.timestamp_millis() + 3_600_000;
    let mut expected = Vec::new();
    for (name, healthy, expired, summary) in [
        ("partial", true, false, serde_json::json!("partial")),
        ("all", false, false, serde_json::json!("all")),
        ("expired", true, true, serde_json::Value::Null),
    ] {
        let provider = model_allowance_provider(&gateway, name).await?;
        for (id, presence, policy, status) in [
            (
                "blocked",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                None,
            ),
            (
                "missing",
                ProviderModelPresence::Missing,
                ProviderModelSelectionPolicy::Auto,
                None,
            ),
            (
                "disabled",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::ForceDisabled,
                None,
            ),
            (
                "deprecated",
                ProviderModelPresence::Present,
                ProviderModelSelectionPolicy::Auto,
                Some("deprecated"),
            ),
        ]
        .into_iter()
        .chain(healthy.then_some((
            "healthy",
            ProviderModelPresence::Present,
            ProviderModelSelectionPolicy::Auto,
            None,
        ))) {
            gateway
                .storage
                .provider_models()
                .create(
                    NewProviderModelRecord {
                        provider_id: provider.id.clone(),
                        model_id: id.into(),
                        source_kind: ProviderModelSourceKind::Discovered,
                        snapshot_state: SnapshotState::Unregistered,
                        source_metadata: None,
                        metadata_source_provider_id: None,
                        presence,
                        selection_policy: policy,
                        metadata: ProviderModelMetadata {
                            status: status.map(str::to_owned),
                            ..ProviderModelMetadata::bare(id)
                        },
                    },
                    None,
                )
                .await?;
        }
        gateway
            .storage
            .providers()
            .record_model_allowance_suspension(
                &provider.id,
                "blocked",
                now.timestamp_micros(),
                if expired {
                    now.timestamp_millis() - 1
                } else {
                    until_ms
                },
            )
            .await?;
        expected.push((provider.id, expired, summary));
    }
    let empty = model_allowance_provider(&gateway, "empty").await?;
    expected.push((empty.id, true, serde_json::Value::Null));
    let app = create_unprotected_router(gateway);
    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let list: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    for (id, expired, summary) in expected {
        let listed = list["data"]["items"]
            .as_array()
            .expect("provider list")
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("listed provider");
        assert_eq!(listed["model_allowance_suspension"], summary);
        let detail = app
            .clone()
            .oneshot(Request::get(format!("/api/v1/providers/{id}")).body(Body::empty())?)
            .await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let detail: serde_json::Value =
            serde_json::from_slice(&to_bytes(detail.into_body(), usize::MAX).await?)?;
        assert_eq!(detail["data"]["model_allowance_suspension"], summary);
        let models = app
            .clone()
            .oneshot(Request::get(format!("/api/v1/providers/{id}/models")).body(Body::empty())?)
            .await?;
        assert_eq!(models.status(), StatusCode::OK);
        let models: serde_json::Value =
            serde_json::from_slice(&to_bytes(models.into_body(), usize::MAX).await?)?;
        assert_eq!(
            models["data"]["allowance_suspensions"],
            if expired {
                serde_json::json!({})
            } else {
                serde_json::json!({"blocked": until_ms})
            }
        );
        if let Some(blocked) = models["data"]["items"]
            .as_array()
            .expect("model list")
            .iter()
            .find(|model| model["id"] == "blocked")
        {
            assert_eq!(
                blocked["available"], true,
                "suspension must not rewrite inventory availability"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn model_allowance_resume_is_exact_and_preserves_newer_evidence_and_other_gates()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = memory_gateway(directory.path()).await?;
    let provider = model_allowance_provider(&gateway, "resume-models").await?;
    let now = chrono::Utc::now();
    let until_ms = now.timestamp_millis() + 3_600_000;
    for (id, observed_at) in [
        ("team/model+V1", now.timestamp_micros() - 1),
        ("model+v1", now.timestamp_micros() - 1),
        ("later", now.timestamp_micros() + 3_600_000_000),
    ] {
        gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                id,
                stravia_core::provider_models::CreateManualProviderModel {
                    template_id: None,
                    metadata: serde_json::json!({"name": id}),
                },
            )
            .await?;
        gateway
            .storage
            .providers()
            .record_model_allowance_suspension(&provider.id, id, observed_at, until_ms)
            .await?;
    }
    let providers = gateway.storage.providers();
    let current = providers.get(&provider.id).await?.expect("provider");
    let expected_version = ProviderCredentialVersion {
        provider_revision: current.revision,
        oauth_status_version: None,
    };
    let guards = vec!["credits".to_owned()];
    providers
        .replace_guarded_allowance_keys(&provider.id, &guards)
        .await?;
    let guard_state = AllowanceSuspensionState {
        suspended: true,
        suspended_at: Some(now.to_rfc3339()),
        triggered_keys: guards.clone(),
        earliest_reset_at: None,
        evidence_completed_at: now.timestamp_micros(),
    };
    assert!(
        providers
            .write_allowance_suspension(&provider.id, expected_version, &guard_state, &guards)
            .await?
    );
    assert!(
        providers
            .mark_credential_invalid(&provider.id, expected_version)
            .await?
    );
    let current = providers.get(&provider.id).await?.expect("provider");
    assert!(
        providers
            .record_account_hold(
                &provider.id,
                &ProviderAccountHoldEvidence {
                    provider_revision: current.revision,
                    oauth_connection_id: None,
                    started_at_micros: now.timestamp_micros(),
                    reason: AccountHoldReason::VerificationRequired,
                    source_operation: "infer".into(),
                    account_label: None,
                    action_url: None,
                    learn_more_url: None,
                }
            )
            .await?
    );
    let hold_before = providers.account_hold(&provider.id).await?;
    let provider_before = serde_json::to_value(providers.get(&provider.id).await?)?;
    let app = create_unprotected_router(gateway.clone());
    let path = format!(
        "/api/v1/providers/{}/model-allowance-suspension",
        provider.id
    );
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::delete(format!("{path}?model_id=team%2Fmodel%2BV1")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(to_bytes(response.into_body(), usize::MAX).await?.is_empty());
    }
    let remaining = providers.model_allowance_suspensions().await?;
    assert!(!remaining[&provider.id].contains_key("team/model+V1"));
    assert_eq!(
        remaining[&provider.id]["model+v1"], until_ms,
        "no segment/case normalization"
    );
    let response = app
        .clone()
        .oneshot(Request::delete(&path).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(providers.model_allowance_suspensions().await?, remaining);
    let response = app
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/models/actions/unpause-all",
                provider.id
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let remaining = providers.model_allowance_suspensions().await?;
    assert_eq!(
        remaining[&provider.id],
        std::collections::HashMap::from([("later".into(), until_ms)])
    );
    assert_eq!(
        providers.allowance_suspension(&provider.id).await?,
        Some(guard_state)
    );
    assert_eq!(
        providers.guarded_allowance_keys(&provider.id).await?,
        guards
    );
    assert_eq!(providers.account_hold(&provider.id).await?, hold_before);
    assert_eq!(
        serde_json::to_value(providers.get(&provider.id).await?)?,
        provider_before
    );
    Ok(())
}

#[tokio::test]
async fn model_allowance_resume_requires_admin_and_reports_missing_provider() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let path = "/api/v1/providers/missing/model-allowance-suspension?model_id=x";
    let denied = app
        .clone()
        .oneshot(Request::delete(path).body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let missing = app
        .oneshot(
            Request::delete(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn provider_account_hold_routes_expose_hold_and_support_manual_reset() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .storage
        .providers()
        .create(stravia_core::db::models::CreateProviderRecord {
            name: "held-provider".into(),
            vendor: Some("antigravity".into()),
            protocol: "google-gemini".into(),
            base_url: "https://cloudcode-pa.googleapis.com".into(),
            preset_key: Some("antigravity".into()),
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "sk-test".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    let recorded = gateway
        .storage
        .providers()
        .record_account_hold(
            &provider.id,
            &stravia_core::db::models::ProviderAccountHoldEvidence {
                provider_revision: provider.revision,
                oauth_connection_id: None,
                started_at_micros: chrono::Utc::now().timestamp_micros(),
                reason: stravia_core::db::models::AccountHoldReason::VerificationRequired,
                source_operation: "infer".into(),
                account_label: Some("user@example.com".into()),
                action_url: Some("https://accounts.google.com/signin/continue?plt=abc".into()),
                learn_more_url: Some("https://support.google.com/accounts/answer/40039".into()),
            },
        )
        .await?;
    assert!(recorded);

    let app = create_unprotected_router(gateway);

    // GET /api/v1/providers exposes account_hold
    let list_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(list_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(
        list_json["data"]["items"][0]["account_hold"]["reason"],
        "verification_required"
    );
    assert_eq!(
        list_json["data"]["items"][0]["account_hold"]["action_url"],
        "https://accounts.google.com/signin/continue?plt=abc"
    );

    // No current proof: never expose stored URLs or interpret even a forced body as a reset.
    let links = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/account-hold/links",
                provider.id
            ))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(links.status(), StatusCode::OK);
    let links: serde_json::Value =
        serde_json::from_slice(&to_bytes(links.into_body(), usize::MAX).await?)?;
    assert_eq!(links["data"], serde_json::json!({}));
    let missing = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers/missing-id/account-hold/links").body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // POST /api/v1/providers/{id}/account-hold/resume with force=true clears hold
    let resume_resp = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{}/account-hold/resume",
                provider.id
            ))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(resume_resp.status(), StatusCode::OK);
    let resume_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(resume_resp.into_body(), usize::MAX).await?)?;
    assert_eq!(resume_json["data"]["status"], "resumed");
    assert_eq!(resume_json["data"]["forced"], true);

    // Subsequent GET /api/v1/providers shows account_hold = null
    let after_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    let after_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(after_resp.into_body(), usize::MAX).await?)?;
    assert!(after_json["data"]["items"][0]["account_hold"].is_null());

    // Unknown provider returns 404
    let missing_resp = app
        .oneshot(
            Request::post("/api/v1/providers/missing-id/account-hold/resume")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"force":true}"#))?,
        )
        .await?;
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    Ok(())
}

async fn automatic_callback_failure_body(locale: &str) -> anyhow::Result<String> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "devin").await?;
    let app = create_unprotected_router(gateway);
    let init_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/oauth/sessions/init")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "vendor_id": "devin",
                    "channel": "devin",
                    "base_url": "https://server.codeium.com",
                    "proxy_mode": "none",
                    "callback_mode": "auto",
                    "locale": locale,
                }))?))?,
        )
        .await?;
    let init_body = to_bytes(init_response.into_body(), usize::MAX).await?;
    let init: serde_json::Value = serde_json::from_slice(&init_body)?;
    let port = init["data"]["listener_port"].as_u64().unwrap() as u16;
    let state = reqwest::Url::parse(init["data"]["auth_url"].as_str().unwrap())?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .expect("authorization URL should contain state");

    let callback = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!(
            "http://127.0.0.1:{port}/callback?error=access_denied&state={state}"
        ))
        .send()
        .await?;
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    Ok(callback.text().await?)
}

#[tokio::test]
async fn automatic_callback_accepts_english_and_falls_back_for_an_invalid_locale()
-> anyhow::Result<()> {
    for locale in ["en-US", "zh-TW"] {
        let body = automatic_callback_failure_body(locale).await?;
        assert!(body.contains("<html lang=\"en-US\">"));
        assert!(body.contains("Sign-in failed"));
        assert!(body.contains(
            "Authorization could not be completed. Return to Stravia for details and try again."
        ));
    }
    Ok(())
}

#[tokio::test]
async fn manual_oauth_init_exposes_the_effective_callback_contract() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "openai-codex")
        .await?;
    let app = create_unprotected_router(gateway);
    let response = app
        .oneshot(
            Request::post("/api/v1/oauth/sessions/init")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"openai-codex","channel":"codex","base_url":"https://chatgpt.com/backend-api/codex","proxy_mode":"none","callback_mode":"manual"}"#,
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["data"]["callback_mode"], "manual");
    assert_eq!(json["data"]["listener_state"], "not_started");
    assert_eq!(
        json["data"]["redirect_uri"],
        "http://localhost:1457/auth/callback"
    );
    assert_eq!(json["data"]["listener_port"], serde_json::Value::Null);

    Ok(())
}

#[tokio::test]
async fn general_provider_endpoint_rejects_oauth_channels_without_a_session() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "openai-codex")
        .await?;
    let catalog = gateway.admin().catalog_choices().await;
    let fingerprint = catalog
        .providers
        .iter()
        .find(|provider| provider.id == "openai-codex")
        .and_then(|provider| {
            provider
                .channels
                .iter()
                .find(|channel| channel.id == "codex")
        })
        .expect("OpenAI Codex Catalog channel")
        .fingerprint
        .clone();
    let request_body = serde_json::to_vec(&serde_json::json!({
        "name": "invalid",
        "source": {
            "type": "catalog",
            "provider_id": "openai-codex",
            "channel_id": "codex",
            "fingerprint": fingerprint
        },
        "credential": { "type": "none" },
        "proxy_mode": "none"
    }))?;
    let response = create_unprotected_router(gateway)
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(request_body))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    assert!(String::from_utf8_lossy(&body).contains("AUTH_SESSION_REQUIRED"));

    Ok(())
}

#[tokio::test]
async fn mid_conversation_system_is_a_custom_only_provider_option() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let directory = tempfile::tempdir()?;
    let app = create_unprotected_router(memory_gateway(directory.path()).await?);
    let save = async |builder: axum::http::request::Builder, body: Value| {
        let response = app
            .clone()
            .oneshot(
                builder
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    for vendor in ["custom", "openai"] {
        let mut create = json!({
            "name": vendor,
            "source": {"type":"custom", "vendor":vendor, "channel":"default", "base_url":"https://example.test/v1"},
            "vendor_options":{"mid_conversation_system":"native"}
        });
        if vendor != "custom" {
            let (status, body) = save(Request::post("/api/v1/providers"), create.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body.to_string().contains("mid_conversation_system"),
                "{body}"
            );
            create.as_object_mut().unwrap().remove("vendor_options");
        }
        let (status, body) = save(Request::post("/api/v1/providers"), create).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if vendor == "custom" {
            assert_eq!(
                body["data"]["vendor_options"]["mid_conversation_system"],
                "native"
            );
        }
        let path = format!("/api/v1/providers/{}", body["data"]["id"].as_str().unwrap());
        for value in ["native", "user_reminder", "auto", "invalid"] {
            let (status, body) = save(
                Request::patch(&path),
                json!({"vendor_options":{"mid_conversation_system":value}}),
            )
            .await;
            if vendor == "custom" && value != "invalid" {
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(
                    body["data"]["vendor_options"]["mid_conversation_system"],
                    value
                );
            } else {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn provider_endpoints_keep_unavailable_profiles_visible_without_echoing_secrets()
-> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let available = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "available-provider".into(),
            vendor: Some("openai".into()),
            protocol: "openai-compatible".into(),
            base_url: "https://api.openai.com/v1".into(),
            preset_key: Some("openai".into()),
            channel: Some("default".into()),
            models_source: Some("catalog".into()),
            static_models: None,
            api_key: "available-secret".into(),
            adapter_credentials: r#"{"apiKey":"available-secret"}"#.into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    let unavailable = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "unavailable-provider".into(),
            vendor: Some("removed-profile".into()),
            protocol: "removed-protocol".into(),
            base_url: "https://unavailable.example.test".into(),
            preset_key: Some("removed-profile".into()),
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: r#"{"privateToken":"unavailable-secret"}"#.into(),
            vendor_options: r#"{"workspace":"retained"}"#.into(),
            auth_mode: "apikey".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    let storage = gateway.storage.clone();
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let available_value = providers
        .iter()
        .find(|provider| provider["id"] == available.id)
        .expect("available provider remains visible");
    assert_eq!(
        available_value["configured_credential_fields"],
        serde_json::json!(["apiKey"])
    );
    let unavailable_value = providers
        .iter()
        .find(|provider| provider["id"] == unavailable.id)
        .expect("unavailable provider remains visible");
    assert_eq!(
        unavailable_value["configured_credential_fields"],
        serde_json::json!([])
    );
    assert_eq!(unavailable_value["vendor_options"]["workspace"], "retained");
    assert!(unavailable_value.get("adapter_credentials").is_none());
    assert!(unavailable_value.get("api_key").is_none());
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains("available-secret"));
    assert!(!body.contains("unavailable-secret"));

    let response = app
        .oneshot(Request::get(format!("/api/v1/providers/{}", unavailable.id)).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let retained = storage
        .providers()
        .get(&unavailable.id)
        .await?
        .expect("unavailable provider remains stored");
    assert_eq!(
        retained.adapter_credentials,
        r#"{"privateToken":"unavailable-secret"}"#
    );
    assert_eq!(retained.vendor_options, r#"{"workspace":"retained"}"#);
    Ok(())
}

#[tokio::test]
async fn provider_list_reports_model_inventory_with_the_effective_availability_rule()
-> anyhow::Result<()> {
    use stravia_core::provider_models::{
        NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let create_provider = |name: &str| CreateProviderRecord {
        name: name.into(),
        vendor: Some("openai".into()),
        protocol: "openai-compatible".into(),
        base_url: "https://api.openai.com/v1".into(),
        preset_key: Some("openai".into()),
        channel: Some("default".into()),
        models_source: Some("catalog".into()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: "{}".into(),
        auth_mode: "apikey".into(),
        proxy_mode: "none".into(),
    };
    let stocked = gateway
        .storage
        .providers()
        .create(create_provider("stocked"))
        .await?;
    let empty = gateway
        .storage
        .providers()
        .create(create_provider("empty"))
        .await?;
    let model = |model_id: &str,
                 source_kind: ProviderModelSourceKind,
                 presence: ProviderModelPresence,
                 selection_policy: ProviderModelSelectionPolicy,
                 status: Option<&str>| NewProviderModelRecord {
        provider_id: stocked.id.clone(),
        model_id: model_id.into(),
        source_kind,
        snapshot_state: SnapshotState::Unregistered,
        source_metadata: None,
        metadata_source_provider_id: None,
        presence,
        selection_policy,
        metadata: ProviderModelMetadata {
            status: status.map(str::to_owned),
            ..ProviderModelMetadata::bare(model_id)
        },
    };
    use ProviderModelPresence::{Missing, Present};
    use ProviderModelSelectionPolicy::{Auto, ForceDisabled, ForceEnabled};
    use ProviderModelSourceKind::{Discovered, Manual};
    for record in [
        // 可用：上游在列且未弃用。
        model("present", Discovered, Present, Auto, None),
        // 不可用：上游已不再列出。
        model("missing", Discovered, Missing, Auto, None),
        // 不可用：上游标记为弃用。
        model("deprecated", Discovered, Present, Auto, Some("deprecated")),
        // 可用：人工强制启用覆盖「上游已不再列出」。
        model("forced-on", Discovered, Missing, ForceEnabled, None),
        // 不可用：人工强制停用覆盖「上游在列」。
        model("forced-off", Discovered, Present, ForceDisabled, None),
        // 可用：手动模型没有上游清单可对照。
        model("manual", Manual, Missing, Auto, None),
    ] {
        gateway
            .storage
            .provider_models()
            .create(record, None)
            .await?;
    }
    let app = create_unprotected_router(gateway);

    let response = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let inventory = |id: &str| {
        providers
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("provider listed")["model_inventory"]
            .clone()
    };
    assert_eq!(
        inventory(&stocked.id),
        serde_json::json!({
            "total": 6,
            "available": 3,
            "route_purposes": [],
            "in_progress": false,
            "last_check": null
        })
    );
    assert_eq!(
        inventory(&empty.id),
        serde_json::json!({
            "total": 0,
            "available": 0,
            "route_purposes": [],
            "in_progress": false,
            "last_check": null
        })
    );
    Ok(())
}

#[tokio::test]
async fn provider_list_reports_supported_route_purposes_by_available_models_and_channel()
-> anyhow::Result<()> {
    use stravia_core::provider_models::{
        ModelModalities, NewProviderModelRecord, ProviderModelMetadata, ProviderModelPresence,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "antigravity").await?;
    let create_provider = |name: &str, vendor: &str, channel: &str| CreateProviderRecord {
        name: name.into(),
        vendor: Some(vendor.into()),
        protocol: "openai-compatible".into(),
        base_url: "https://api.example.com/v1".into(),
        preset_key: Some(vendor.into()),
        channel: Some(channel.into()),
        models_source: Some("catalog".into()),
        static_models: None,
        api_key: String::new(),
        adapter_credentials: "{}".into(),
        vendor_options: "{}".into(),
        auth_mode: "apikey".into(),
        proxy_mode: "none".into(),
    };
    let inference_only = gateway
        .storage
        .providers()
        .create(create_provider("Devin-like", "openai", "default"))
        .await?;
    let search_capable = gateway
        .storage
        .providers()
        .create(create_provider("Antigravity", "antigravity", "oauth"))
        .await?;
    let image_only = gateway
        .storage
        .providers()
        .create(create_provider("Image", "openai", "default"))
        .await?;

    let add_model = |provider_id: &str,
                     model_id: &str,
                     selection_policy: ProviderModelSelectionPolicy,
                     output: Vec<&str>,
                     capabilities: Option<Vec<&str>>| {
        let mut metadata = ProviderModelMetadata::bare(model_id);
        metadata.modalities = Some(ModelModalities {
            input: vec!["text".into()],
            output: output.into_iter().map(str::to_owned).collect(),
        });
        if let Some(values) = capabilities {
            metadata
                .extensions
                .insert("capabilities".into(), serde_json::json!(values));
        }
        NewProviderModelRecord {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            source_kind: ProviderModelSourceKind::Discovered,
            snapshot_state: SnapshotState::Unregistered,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy,
            metadata,
        }
    };
    for record in [
        // Non-search provider: available text model + disabled image model -> only inference.
        add_model(
            &inference_only.id,
            "chat",
            ProviderModelSelectionPolicy::Auto,
            vec!["text"],
            None,
        ),
        add_model(
            &inference_only.id,
            "disabled-img",
            ProviderModelSelectionPolicy::ForceDisabled,
            vec!["image"],
            None,
        ),
        // Search-capable channel with search-only model -> only web_search.
        add_model(
            &search_capable.id,
            "grounding",
            ProviderModelSelectionPolicy::Auto,
            vec!["text"],
            Some(vec!["search"]),
        ),
        // Image-only model -> only image_generation.
        add_model(
            &image_only.id,
            "painter",
            ProviderModelSelectionPolicy::Auto,
            vec!["image"],
            None,
        ),
    ] {
        gateway
            .storage
            .provider_models()
            .create(record, None)
            .await?;
    }

    let app = create_unprotected_router(gateway);
    let response = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let providers = json["data"]["items"].as_array().expect("provider list");
    let purposes = |id: &str| {
        providers
            .iter()
            .find(|provider| provider["id"] == id)
            .expect("provider listed")["model_inventory"]["route_purposes"]
            .clone()
    };
    assert_eq!(
        purposes(&inference_only.id),
        serde_json::json!(["inference"])
    );
    assert_eq!(
        purposes(&search_capable.id),
        serde_json::json!(["web_search"])
    );
    assert_eq!(
        purposes(&image_only.id),
        serde_json::json!(["image_generation"])
    );
    Ok(())
}

#[tokio::test]
async fn terminal_manual_completion_releases_the_auto_listener() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "devin").await?;
    let app = create_unprotected_router(gateway);
    let init_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/oauth/sessions/init")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"devin","channel":"devin","base_url":"https://server.codeium.com","proxy_mode":"none","callback_mode":"auto"}"#,
                ))?,
        )
        .await?;
    let init_body = to_bytes(init_response.into_body(), usize::MAX).await?;
    let init: serde_json::Value = serde_json::from_slice(&init_body)?;
    let session_id = init["data"]["session_id"].as_str().unwrap();
    let port = init["data"]["listener_port"].as_u64().unwrap() as u16;
    let redirect_uri = init["data"]["redirect_uri"].as_str().unwrap();
    let state = reqwest::Url::parse(init["data"]["auth_url"].as_str().unwrap())?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .expect("authorization URL should contain state");
    let response = app
        .oneshot(
            Request::post(format!("/api/v1/oauth/sessions/{session_id}/complete"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "input": {
                        "type": "callback_url",
                        "value": format!("{redirect_uri}?error=access_denied&state={state}")
                    }
                }))?))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let listener = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        // Completion signals graceful shutdown; the listener runs in a detached task.
        let mut rebind = tokio::time::interval(std::time::Duration::from_millis(10));
        loop {
            rebind.tick().await;
            match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
                result => break result,
            }
        }
    })
    .await??;
    drop(listener);

    Ok(())
}

#[tokio::test]
async fn automatic_callback_listener_is_loopback_only_and_returns_safe_html() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "devin").await?;
    let app = create_unprotected_router(gateway);
    let init_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/oauth/sessions/init")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"devin","channel":"devin","base_url":"https://server.codeium.com","proxy_mode":"none","callback_mode":"auto"}"#,
                ))?,
        )
        .await?;
    assert_eq!(init_response.status(), StatusCode::OK);
    let init_body = to_bytes(init_response.into_body(), usize::MAX).await?;
    let init: serde_json::Value = serde_json::from_slice(&init_body)?;
    let session_id = init["data"]["session_id"].as_str().unwrap();
    let port = init["data"]["listener_port"].as_u64().unwrap() as u16;
    let state = reqwest::Url::parse(init["data"]["auth_url"].as_str().unwrap())?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .expect("authorization URL should contain state");
    assert_eq!(init["data"]["callback_mode"], "auto");
    assert_eq!(init["data"]["listener_state"], "listening");
    assert_eq!(
        init["data"]["redirect_uri"],
        format!("http://127.0.0.1:{port}/callback")
    );

    let callback = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .get(format!(
                "http://127.0.0.1:{port}/callback?error=access_denied&error_description=secret-value&state={state}"
            ))
            .send()
            .await?;
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        callback
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store, max-age=0")
    );
    assert!(callback.headers().contains_key("content-security-policy"));
    let callback_body = callback.text().await?;
    assert!(!callback_body.contains("secret-value"));
    assert!(!callback_body.contains(session_id));
    assert!(callback_body.contains("<html lang=\"en-US\">"));
    assert!(callback_body.contains("Sign-in failed"));
    assert!(callback_body.contains(
        "Authorization could not be completed. Return to Stravia for details and try again."
    ));

    let status_response = app
        .oneshot(
            Request::get(format!("/api/v1/oauth/sessions/{session_id}/status"))
                .body(Body::empty())?,
        )
        .await?;
    let status_body = to_bytes(status_response.into_body(), usize::MAX).await?;
    let status: serde_json::Value = serde_json::from_slice(&status_body)?;
    assert_eq!(status["data"]["status"], "error");
    assert_eq!(status["data"]["code"], "AUTH_ACCESS_DENIED");

    Ok(())
}

#[tokio::test]
async fn automatic_callback_uses_the_requested_simplified_chinese_locale() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "devin").await?;
    let app = create_unprotected_router(gateway);
    let init_response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/oauth/sessions/init")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"vendor_id":"devin","channel":"devin","base_url":"https://server.codeium.com","proxy_mode":"none","callback_mode":"auto","locale":"zh-CN"}"#,
                    ))?,
            )
            .await?;
    assert_eq!(init_response.status(), StatusCode::OK);
    let init_body = to_bytes(init_response.into_body(), usize::MAX).await?;
    let init: serde_json::Value = serde_json::from_slice(&init_body)?;
    let port = init["data"]["listener_port"].as_u64().unwrap() as u16;
    let state = reqwest::Url::parse(init["data"]["auth_url"].as_str().unwrap())?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .expect("authorization URL should contain state");

    let callback = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!(
            "http://127.0.0.1:{port}/callback?error=access_denied&state={state}"
        ))
        .send()
        .await?;
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    let callback_body = callback.text().await?;
    assert!(callback_body.contains("<html lang=\"zh-CN\">"));
    assert!(callback_body.contains("登录授权失败"));
    assert!(callback_body.contains("未能完成授权。请返回 Stravia 查看原因并重试。"));

    Ok(())
}

#[tokio::test]
async fn oauth_init_rejects_the_removed_claude_code_channel() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);
    let response = app
        .oneshot(
            Request::post("/api/v1/oauth/sessions/init")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"anthropic","channel":"claude-code","base_url":"https://api.anthropic.com","proxy_mode":"none","callback_mode":"auto"}"#,
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(json["message"].is_string());
    assert_eq!(json["commit_state"], "none");

    Ok(())
}

#[tokio::test]
async fn oauth_refresh_token_route_rejects_missing_token_and_unsupported_channel()
-> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "kiro").await?;
    let app = create_unprotected_router(gateway);

    let missing = app
        .clone()
        .oneshot(
            Request::post("/api/v1/oauth/sessions/refresh-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"kiro","channel":"oauth","base_url":"https://runtime.us-east-1.kiro.dev","proxy_mode":"none","refresh_token":"  "}"#,
                ))?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let missing_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(missing.into_body(), usize::MAX).await?)?;
    assert_eq!(missing_body["code"], "AUTH_REFRESH_TOKEN_REQUIRED");

    let unsupported = app
        .oneshot(
            Request::post("/api/v1/oauth/sessions/refresh-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"vendor_id":"kiro","channel":"oauth","base_url":"https://runtime.us-east-1.kiro.dev","proxy_mode":"none","refresh_token":"rt-kiro"}"#,
                ))?,
        )
        .await?;
    assert_eq!(unsupported.status(), StatusCode::BAD_REQUEST);
    let unsupported_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(unsupported.into_body(), usize::MAX).await?)?;
    assert_eq!(unsupported_body["code"], "AUTH_REFRESH_TOKEN_NOT_SUPPORTED");

    Ok(())
}

#[tokio::test]
async fn catalog_pages_support_conditional_reads() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);

    let response = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("catalog response must include an ETag")
        .to_string();
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(
        json["data"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(
        json["data"]["revision"].as_str(),
        Some(etag.trim_matches('"'))
    );

    let not_modified = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/providers")
                .header("if-none-match", etag)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);

    let canonical = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/models").body(Body::empty())?)
        .await?;
    assert_eq!(canonical.status(), StatusCode::OK);
    let canonical_etag = canonical
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("canonical catalog response must include an ETag")
        .to_string();
    let canonical_body = to_bytes(canonical.into_body(), usize::MAX).await?;
    let canonical_json: serde_json::Value = serde_json::from_slice(&canonical_body)?;
    assert!(
        canonical_json["data"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(
        canonical_json["data"]["revision"].as_str(),
        Some(canonical_etag.trim_matches('"'))
    );

    let canonical_not_modified = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/models")
                .header("if-none-match", canonical_etag)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(canonical_not_modified.status(), StatusCode::NOT_MODIFIED);

    Ok(())
}

#[tokio::test]
async fn prepare_provider_model_uses_the_post_template_contract() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Template Provider".to_string()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".to_string(),
                channel: "default".to_string(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".to_string(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await?;
    let app = create_unprotected_router(gateway);

    let prepared = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model_id":"provider-gpt-3.5","template_id":"openai/gpt-3.5-turbo"}"#,
                ))?,
        )
        .await?;
    assert_eq!(prepared.status(), StatusCode::OK);
    let prepared_body = to_bytes(prepared.into_body(), usize::MAX).await?;
    let prepared: serde_json::Value = serde_json::from_slice(&prepared_body)?;
    assert_eq!(prepared["data"]["id"], "provider-gpt-3.5");
    assert_eq!(prepared["data"]["metadata"]["id"], "provider-gpt-3.5");
    assert_eq!(prepared["data"]["metadata"]["family"], "gpt");
    assert!(
        prepared["data"]["extensions"]["benchmarks"]
            .as_array()
            .is_some_and(|benchmarks| !benchmarks.is_empty())
    );

    let bare = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model_id":"private/model"}"#))?,
        )
        .await?;
    assert_eq!(bare.status(), StatusCode::OK);
    let bare_body = to_bytes(bare.into_body(), usize::MAX).await?;
    let bare: serde_json::Value = serde_json::from_slice(&bare_body)?;
    assert_eq!(bare["data"]["metadata"]["id"], "private/model");
    assert!(bare["data"]["metadata"]["description"].is_null());

    let missing = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model_id":"private/missing","template_id":"openai/not-in-catalog"}"#,
                ))?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_body = to_bytes(missing.into_body(), usize::MAX).await?;
    let missing: serde_json::Value = serde_json::from_slice(&missing_body)?;
    assert_eq!(missing["code"], "CATALOG_MODEL_NOT_FOUND");

    let legacy = app
        .oneshot(
            Request::get(format!("/api/v1/providers/{}/model/prepare", provider.id))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(legacy.status(), StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}

#[tokio::test]
async fn web_search_routes_replace_the_legacy_web_research_routes() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let app = create_unprotected_router(gateway);

    let current = app
        .clone()
        .oneshot(Request::get("/api/v1/web-search/config").body(Body::empty())?)
        .await?;
    assert_eq!(current.status(), StatusCode::OK);

    let legacy = app
        .clone()
        .oneshot(Request::get("/api/v1/web-research/config").body(Body::empty())?)
        .await?;
    assert_eq!(legacy.status(), StatusCode::NOT_FOUND);

    let removed_eligible = app
        .oneshot(Request::get("/api/v1/web-search/eligible-models").body(Body::empty())?)
        .await?;
    assert_eq!(removed_eligible.status(), StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn provider_model_routes_support_slash_ids_and_exact_decimal_costs() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("HTTP Provider Model".to_string()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".to_string(),
                channel: "default".to_string(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".to_string(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await?;
    let app = create_unprotected_router(gateway);

    let created = app
            .clone()
            .oneshot(
                Request::post(format!("/api/v1/providers/{}/models", provider.id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model_id":"private/model","metadata":{"id":"private/model","name":"Private Model","limit":{"output":128000},"cost":{"input":"0.123456789012345678"}}}"#,
                    ))?,
            )
            .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    assert!(
        String::from_utf8_lossy(&created_body).contains("0.123456789012345678"),
        "Admin JSON must preserve arbitrary-precision decimal text"
    );
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["metadata"]["limit"]["output"], 128000);
    let revision = created_json["data"]["revision"]
        .as_i64()
        .expect("Provider Model revision");

    let loaded = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{}/model?model_id=private%2Fmodel",
                provider.id
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(loaded.status(), StatusCode::OK);

    let updated = app
            .oneshot(
                Request::patch(format!("/api/v1/providers/{}/model", provider.id))
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"model_id":"private/model","revision":{revision},"changes":{{"limit.output":null,"cost.input":{{"amount":"0.987654321098765432","currency":"usd"}}}}}}"#
                    )))?,
            )
            .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated_body = to_bytes(updated.into_body(), usize::MAX).await?;
    assert!(String::from_utf8_lossy(&updated_body).contains("0.987654321098765432"));
    let updated: serde_json::Value = serde_json::from_slice(&updated_body)?;
    assert!(updated["data"]["metadata"]["limit"]["output"].is_null());
    Ok(())
}

#[tokio::test]
async fn model_target_statuses_stay_behind_admin_auth() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Target Status Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "upstream-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "upstream-model",
                    "name": "Upstream Model",
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    gateway
        .admin()
        .create_model(CreateRoute {
            model_id: "statused-model".into(),
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "upstream-model".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway, auth.clone());

    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/models/statused-model/target-statuses").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let tokens = auth.login_native().await?;
    let allowed = app
        .clone()
        .oneshot(
            Request::get("/api/v1/models/statused-model/target-statuses")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(allowed.status(), StatusCode::OK);

    let missing = app
        .oneshot(
            Request::get("/api/v1/models/no-such-model/target-statuses")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    let body = to_bytes(missing.into_body(), usize::MAX).await?;
    let payload: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(payload["message"].is_string());
    assert!(payload.get("data").is_none());
    Ok(())
}

#[tokio::test]
async fn route_purpose_http_contract_rejects_invalid_and_mismatched_writes() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Modality contract".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "vision",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "vision",
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway);
    let base = serde_json::json!({
        "model_id": "modality-contract",
        "targets": [{"backend_kind": "provider", "provider_id": provider.id, "model": "vision"}]
    });
    for modality in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!("audio")),
        Some(serde_json::json!("text")),
        Some(serde_json::json!("image")),
    ] {
        let mut input = base.clone();
        if let Some(modality) = modality {
            input["purpose"] = modality;
        }
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&input)?))?,
            )
            .await?;
        assert!(response.status().is_client_error());
    }

    let mut input = base;
    input["purpose"] = serde_json::json!("image_generation");
    let mismatch = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&input)?))?,
        )
        .await?;
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    let envelope: serde_json::Value =
        serde_json::from_slice(&to_bytes(mismatch.into_body(), usize::MAX).await?)?;
    assert_eq!(envelope["code"], "ROUTE_PURPOSE_MISMATCH");
    assert_eq!(envelope["params"]["provider_id"], provider.id);
    assert_eq!(envelope["params"]["model_id"], "vision");
    assert_eq!(envelope["params"]["purpose"], "image_generation");

    let listed = app
        .clone()
        .oneshot(Request::get("/api/v1/models").body(Body::empty())?)
        .await?;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed: serde_json::Value =
        serde_json::from_slice(&to_bytes(listed.into_body(), usize::MAX).await?)?;
    assert!(
        listed["data"]["items"]
            .as_array()
            .expect("Route list")
            .iter()
            .all(|route| route["model_id"] != "modality-contract")
    );

    input["purpose"] = serde_json::json!("inference");
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&input)?))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let route: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    let route_id = route["data"]["model_id"].as_str().unwrap();
    let read = app
        .clone()
        .oneshot(Request::get(format!("/api/v1/models/{route_id}")).body(Body::empty())?)
        .await?;
    assert_eq!(read.status(), StatusCode::OK);
    let read: serde_json::Value =
        serde_json::from_slice(&to_bytes(read.into_body(), usize::MAX).await?)?;
    assert_eq!(read["data"]["purpose"], "inference");
    assert!(read["data"].get("image_generation_bound").is_none());
    assert!(read["data"].get("speech_generation_bound").is_none());
    assert_eq!(read["data"]["targets"][0]["purpose_mismatch"], false);

    let null_update = app
        .oneshot(
            Request::patch(format!("/api/v1/models/{route_id}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"purpose":null}"#))?,
        )
        .await?;
    assert!(null_update.status().is_client_error());
    Ok(())
}

#[tokio::test]
async fn route_atomic_snapshot_create_disabled_patch_and_id_boundary() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway.clone());
    let input = |name: &str| json!({"model_id":"Public","purpose":"inference","is_enabled":false,"snapshots":[{"provider_id":provider.id,"model":name}],"targets":[{"backend_kind":"provider","provider_id":provider.id,"model":name}]});
    let send = |body: Value| {
        app.clone().oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let mut invalid = input("new");
    invalid["is_enabled"] = Value::Null;
    assert!(send(invalid).await?.status().is_client_error());
    let created = send(input("new")).await?;
    let status = created.status();
    let created: Value = serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["data"]["is_enabled"], false);
    assert!(
        !gateway
            .storage
            .routes()
            .get("Public")
            .await?
            .unwrap()
            .is_enabled
    );
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "new")
            .await?
            .is_some()
    );
    let duplicate = send(input("rollback")).await?;
    assert!(duplicate.status().is_client_error());
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "rollback")
            .await?
            .is_none()
    );
    let record_id = created["data"]["id"].as_str().unwrap();
    for path in [
        format!("/api/v1/models/{record_id}"),
        "/api/v1/models/public".into(),
        "/api/v1/routes".into(),
        "/api/v1/routes/Public".into(),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let patch = app
        .oneshot(
            Request::patch("/api/v1/models/Public")
                .header("content-type", "application/json")
                .body(Body::from(input("next").to_string()))?,
        )
        .await?;
    assert_eq!(patch.status(), StatusCode::OK);
    let route = gateway.admin().get_model("Public").await?;
    assert_eq!(route.targets[0].model_str(), "next");
    assert!(!route.is_enabled);
    Ok(())
}

#[tokio::test]
async fn route_snapshot_requires_separate_model_permission() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Restricted;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            _: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "provider_model" {
                return Err(AuthorizationDenied::forbidden("denied", "Denied"));
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let provider = route_bind_provider(&gateway).await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let token = auth.login_native().await?;
    let mut state = AdminHttpState::single_admin(auth, AdminMode::Desktop);
    state.authorizer = Arc::new(Restricted);
    let app = create_router(
        gateway.clone(),
        state,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    );
    let response=app.oneshot(Request::post("/api/v1/models").header("authorization",format!("Bearer {}",token.access_token)).header("content-type","application/json").body(Body::from(serde_json::json!({"model_id":"denied","purpose":"inference","snapshots":[{"provider_id":provider.id,"model":"new"}],"targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"new"}]}).to_string()))?).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(gateway.storage.routes().get("denied").await?.is_none());
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "new")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn route_unknown_fields_are_rejected_before_writing() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway.clone());
    let create = json!({"model_id":"strict","purpose":"inference",
        "snapshots":[{"provider_id":provider.id,"model":"chat"}],
        "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":"chat"}]});
    let submit = |request: axum::http::request::Builder, body: Value| {
        app.clone().oneshot(
            request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    async fn rejected(response: axum::response::Response) -> anyhow::Result<()> {
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["code"], "HTTP_422");
        assert_eq!(body["commit_state"], "none");
        assert_eq!(body["retryable"], false);
        Ok(())
    }
    for field in ["enabled", "typo"] {
        let mut body = create.clone();
        body[field] = json!(false);
        rejected(submit(Request::post("/api/v1/models"), body).await?).await?;
    }
    assert!(gateway.storage.routes().get("strict").await?.is_none());
    assert!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "chat")
            .await?
            .is_none()
    );
    assert_eq!(
        submit(Request::post("/api/v1/models"), create)
            .await?
            .status(),
        StatusCode::OK
    );
    rejected(
        submit(
            Request::patch("/api/v1/models/strict"),
            json!({"is_enabld":false,"display_name":"ignored"}),
        )
        .await?,
    )
    .await?;
    assert!(
        gateway
            .admin()
            .get_model("strict")
            .await?
            .display_name
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn route_action_names_remain_addressable() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir()?;
    let gateway = memory_gateway(dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    let app = create_unprotected_router(gateway);
    for id in ["bind", "bind-batch", "unbind"] {
        let path = format!("/api/v1/models/{id}");
        let input = json!({"model_id":id,"purpose":"inference","is_enabled":false,
            "snapshots":[{"provider_id":provider.id,"model":id}],
            "targets":[{"backend_kind":"provider","provider_id":provider.id,"model":id}]});
        let created = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models")
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))?,
            )
            .await?;
        assert_eq!(created.status(), StatusCode::OK);
        let patch = app
            .clone()
            .oneshot(
                Request::patch(&path)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"display_name":"Edited"}"#))?,
            )
            .await?;
        assert_eq!(patch.status(), StatusCode::OK);
        let response = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["data"]["model_id"], id);
        assert_eq!(body["data"]["display_name"], "Edited");
        assert_eq!(body["data"]["is_enabled"], false);
        assert_eq!(
            app.clone()
                .oneshot(Request::delete(&path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    Ok(())
}

async fn route_bind_provider(gateway: &Gateway) -> anyhow::Result<Provider> {
    gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Route Bind Provider".to_string()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".to_string(),
                channel: "default".to_string(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".to_string(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
}

#[tokio::test]
async fn route_bind_endpoint_owns_one_click_target_creation() -> anyhow::Result<()> {
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = route_bind_provider(&gateway).await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "route-model",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "route-model",
                    "name": "Route Model",
                    "modalities": {"input": ["text"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway);
    let body = serde_json::to_vec(&serde_json::json!({
        "backend_kind": "provider",
        "provider_id": provider.id,
        "model": "route-model"
    }))?;

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models/actions/bind")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let response = app
        .oneshot(Request::get("/api/v1/models").body(Body::empty())?)
        .await?;
    let response_body = to_bytes(response.into_body(), usize::MAX).await?;
    let routes: serde_json::Value = serde_json::from_slice(&response_body)?;
    assert_eq!(routes["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(routes["data"]["items"][0]["model_id"], "route-model");
    assert_eq!(routes["data"]["items"][0]["purpose"], "inference");
    assert_eq!(
        routes["data"]["items"][0]["targets"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn batch_bind_http_distinguishes_item_errors_storage_and_committed_refresh_failure()
-> anyhow::Result<()> {
    use serde_json::{Value, json};
    use stravia_core::storage::SqliteStorage;

    async fn post(app: &Router, items: Value) -> anyhow::Result<(StatusCode, Value)> {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/models/actions/bind-batch")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&json!({"items":items}))?))?,
            )
            .await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        Ok((
            status,
            if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body)?
            },
        ))
    }

    let directory = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(SqliteStorage::from_pool(pool.clone())),
    )
    .await?;
    let provider = route_bind_provider(&gateway).await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "chat",
            CreateManualProviderModel {
                metadata: json!({"id":"chat", "modalities":{"input":["text"],"output":["text"]}}),
                template_id: None,
            },
        )
        .await?;
    let app = create_unprotected_router(gateway.clone());
    let item = json!({"backend_kind":"provider", "provider_id":provider.id, "model":"chat"});
    for items in [json!([]), json!(vec![item.clone(); 1025])] {
        let (status, body) = post(&app, items).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "BATCH_BIND_INVALID_SIZE");
        assert_eq!(body["params"], json!({"min":1,"max":1024}));
    }
    for (field, value, status, code) in [
        (
            "route_id",
            " ",
            StatusCode::BAD_REQUEST,
            "ROUTE_BIND_FAILED",
        ),
        (
            "model",
            "missing",
            StatusCode::NOT_FOUND,
            "PROVIDER_MODEL_NOT_FOUND",
        ),
        (
            "provider_id",
            "unknown",
            StatusCode::NOT_FOUND,
            "PROVIDER_NOT_FOUND",
        ),
    ] {
        let mut invalid = item.clone();
        invalid[field] = json!(value);
        let (actual, body) = post(&app, json!([item, invalid])).await?;
        assert_eq!(actual, status, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["params"]["item_index"], 1);
        assert!(gateway.storage.routes().get("chat").await?.is_none());
    }
    let (status, body) = post(&app, json!([item])).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_null());
    assert!(gateway.storage.routes().get("chat").await?.is_some());

    // epoch 与路由同事务写入；拒绝更新应回滚整批，不是提交后刷新失败。
    let mut tx = pool.begin_write().await?;
    sqlx::query("CREATE TRIGGER reject_epoch BEFORE INSERT ON settings WHEN NEW.name = 'config_epoch' BEGIN SELECT RAISE(ABORT, 'epoch update failed'); END")
        .execute(&mut *tx).await?;
    tx.commit().await?;
    let mut next = item.clone();
    next["route_id"] = json!("committed");
    next["purpose"] = json!("inference");
    let (status, body) = post(&app, json!([next])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "STORAGE_ERROR");
    assert!(!body.to_string().contains("epoch update failed"));
    assert!(gateway.storage.routes().get("committed").await?.is_none());

    // 旧路由的映射无法解码，只让提交后的全量刷新失败，不影响新路由写入和读取。
    let mut tx = pool.begin_write().await?;
    sqlx::query("DROP TRIGGER reject_epoch")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE model_backends SET thinking_level_map = '[null]' \
         WHERE model_id = (SELECT id FROM models WHERE model_id = 'chat')",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let (status, body) = post(&app, json!([next])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "BATCH_BIND_REFRESH_FAILED", "{body}");
    assert!(body["params"]["item_index"].is_null());
    assert_eq!(body["commit_state"], "committed");
    assert_eq!(body["retryable"], false);
    assert!(gateway.storage.routes().get("committed").await?.is_some());
    let response = app
        .clone()
        .oneshot(
            Request::patch("/api/v1/models/committed")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"is_enabled":false}"#))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["code"], "OPERATION_COMMITTED");
    assert_eq!(body["commit_state"], "committed");
    assert_eq!(body["retryable"], false);
    assert!(
        !gateway
            .storage
            .routes()
            .get("committed")
            .await?
            .unwrap()
            .is_enabled
    );

    pool.close().await;
    let (status, body) = post(&app, json!([item])).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body["params"]["item_index"].is_null());
    assert_eq!(body["code"], "STORAGE_ERROR");
    Ok(())
}

struct TestHttpWebProviderFactory {
    descriptor: stravia_web_access_contract::WebProviderKindDescriptor,
    available: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct TestHttpWebAdapter {
    id: String,
    capabilities: stravia_web_access_contract::WebProviderCapabilities,
}

#[async_trait::async_trait]
impl stravia_web_access_contract::WebProviderAdapter for TestHttpWebAdapter {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn supports_search(&self) -> bool {
        self.capabilities.search
    }

    fn supports_fetch(&self) -> bool {
        self.capabilities.fetch
    }

    async fn search(
        &self,
        request: &stravia_web_access_contract::SearchRequest,
    ) -> Result<
        stravia_web_access_contract::AdapterSuccess<stravia_web_access_contract::SearchResponse>,
        stravia_web_access_contract::ProviderFailure,
    > {
        Ok(stravia_web_access_contract::AdapterSuccess::new(
            stravia_web_access_contract::SearchResponse {
                mode: stravia_web_access_contract::SearchMode::Index,
                query: request.query.clone(),
                results: vec![],
                answer: None,
                citations: None,
            },
            None,
        ))
    }

    async fn fetch(
        &self,
        request: &stravia_web_access_contract::FetchRequest,
    ) -> Result<
        stravia_web_access_contract::AdapterSuccess<Vec<stravia_web_access_contract::FetchResult>>,
        stravia_web_access_contract::ProviderFailure,
    > {
        Ok(stravia_web_access_contract::AdapterSuccess::new(
            request
                .urls
                .iter()
                .map(|url| stravia_web_access_contract::FetchResult {
                    url: url.clone(),
                    status: stravia_web_access_contract::FetchStatus::Success,
                    content: Some("ok".into()),
                    format: Some("markdown".into()),
                    title: None,
                    truncated: false,
                    limitations: Vec::new(),
                    error: None,
                })
                .collect(),
            None,
        ))
    }
}

#[async_trait::async_trait]
impl stravia_web_access_contract::WebProviderFactory for TestHttpWebProviderFactory {
    fn descriptor(&self) -> stravia_web_access_contract::WebProviderKindDescriptor {
        self.descriptor.clone()
    }

    async fn is_available(&self) -> bool {
        self.available.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn build(
        &self,
        config: &stravia_web_access_contract::WebProviderConfig,
        _outbound: stravia_web_access_contract::OutboundProxyMode,
    ) -> Result<
        std::sync::Arc<dyn stravia_web_access_contract::WebProviderAdapter>,
        stravia_web_access_contract::ProviderFailure,
    > {
        Ok(std::sync::Arc::new(TestHttpWebAdapter {
            id: config.id.clone(),
            capabilities: self.descriptor.capabilities,
        }))
    }
}

#[tokio::test]
async fn web_provider_kinds_and_factory_availability_http_flow() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let available = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let factory = std::sync::Arc::new(TestHttpWebProviderFactory {
        descriptor: stravia_web_access_contract::WebProviderKindDescriptor {
            kind: "worker-web".into(),
            capabilities: stravia_web_access_contract::WebProviderCapabilities {
                search: true,
                fetch: true,
            },
            requires_api_key: false,
            singleton: true,
            allow_delete: false,
        },
        available: available.clone(),
    });
    let gateway = stravia_core::GatewayBuilder::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .web_provider_factory(factory)
    .build()
    .await?;
    let app = create_unprotected_router(gateway.clone());

    let kinds_response = app
        .clone()
        .oneshot(Request::get("/api/v1/web-provider-kinds").body(Body::empty())?)
        .await?;
    assert_eq!(kinds_response.status(), StatusCode::OK);
    let kinds_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(kinds_response.into_body(), usize::MAX).await?)?;
    assert_eq!(kinds_body["data"].as_array().unwrap().len(), 1);
    assert_eq!(kinds_body["data"][0]["kind"], "worker-web");

    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/web-providers")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"Worker","kind":"worker-web"}"#))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    assert_eq!(created_json["data"]["registered"], true);
    assert_eq!(created_json["data"]["available"], false);
    assert_eq!(created_json["data"]["allow_delete"], false);
    let worker_id = created_json["data"]["id"].as_str().unwrap().to_owned();
    let tested = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/web-providers/{worker_id}/test")).body(Body::empty())?,
        )
        .await?;
    assert_eq!(tested.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(tested.into_body(), usize::MAX).await?)?;
    assert_eq!(
        body["data"]["error"],
        "Web provider connectivity test failed."
    );
    let view = app
        .clone()
        .oneshot(Request::get(format!("/api/v1/web-providers/{worker_id}")).body(Body::empty())?)
        .await?;
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(view.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"]["last_test_success"], false);
    assert!(body["data"]["last_test_at"].is_string());
    let conflict = app
        .clone()
        .oneshot(
            Request::post("/api/v1/web-providers")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"Worker 2","kind":"worker-web"}"#))?,
        )
        .await?;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    let settings = stravia_core::db::models::WebAccessSettings {
        search_provider_ids: vec![worker_id.clone()],
        fetch_provider_ids: vec![worker_id],
        ..Default::default()
    };
    let rejected = app
        .clone()
        .oneshot(
            Request::put("/api/v1/web-access/settings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&settings)?))?,
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(rejected.into_body(), usize::MAX).await?)?;
    assert_eq!(rejected_body["code"], "WEB_PROVIDER_UNAVAILABLE");

    available.store(true, std::sync::atomic::Ordering::SeqCst);
    let accepted = app
        .clone()
        .oneshot(
            Request::put("/api/v1/web-access/settings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&settings)?))?,
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let persisted = app
        .oneshot(Request::get("/api/v1/web-access/settings").body(Body::empty())?)
        .await?;
    assert_eq!(persisted.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(persisted.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"], serde_json::to_value(&settings)?);
    Ok(())
}

#[tokio::test]
async fn web_access_settings_routes_validate_and_persist_fetch_proxy_mode() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let app = create_unprotected_router(gateway);

    for field in ["search_provider_ids", "fetch_provider_ids"] {
        let mut input = serde_json::json!({"search_provider_ids":[],"fetch_provider_ids":[]});
        input[field] = serde_json::json!(["repeat", "repeat"]);
        let response = app
            .clone()
            .oneshot(
                Request::put("/api/v1/web-access/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let initial = app
        .clone()
        .oneshot(Request::get("/api/v1/web-access/settings").body(Body::empty())?)
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    let initial_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(initial.into_body(), usize::MAX).await?)?;
    assert_eq!(initial_body["data"]["fetch_proxy_mode"], "system");

    let proxy_res = app
        .clone()
        .oneshot(
            Request::put("/api/v1/settings/outbound_proxy")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "revision":0,"setting":{"key":"outbound_proxy","value":{"proxies":[{"id":"p1","name":"Edge","url":"http://127.0.0.1:8888"}]}}
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(proxy_res.status(), StatusCode::OK);

    let invalid = app
        .clone()
        .oneshot(
            Request::put("/api/v1/web-access/settings")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "search_provider_ids": [],
                        "fetch_provider_ids": [],
                        "fetch_proxy_mode": "unknown-proxy"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let updated = app
        .clone()
        .oneshot(
            Request::put("/api/v1/web-access/settings")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "search_provider_ids": [],
                        "fetch_provider_ids": [],
                        "fetch_proxy_mode": "p1"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);

    let reloaded = app
        .oneshot(Request::get("/api/v1/web-access/settings").body(Body::empty())?)
        .await?;
    assert_eq!(reloaded.status(), StatusCode::OK);
    let reloaded_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(reloaded.into_body(), usize::MAX).await?)?;
    assert_eq!(reloaded_body["data"]["fetch_proxy_mode"], "p1");
    Ok(())
}

#[tokio::test]
async fn web_provider_object_denial_matches_cookie_desktop_and_cli() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Restricted;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "web_provider"
                && matches!(
                    (resource.id, action),
                    (Some("read"), AdminAction::Read)
                        | (Some("write"), AdminAction::Write)
                        | (Some("delete"), AdminAction::Delete)
                )
            {
                return Err(AuthorizationDenied::forbidden("denied", "Denied"));
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, _, native) = contents_fixture(dir.path()).await?;
    let cli = desktop_cli_token(&gateway, &native).await?;
    for (mode, token) in [
        (AdminMode::Server, None),
        (AdminMode::Desktop, Some(&native)),
        (AdminMode::Server, Some(&cli)),
    ] {
        let mut state = AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), mode);
        state.authorizer = Arc::new(Restricted);
        let app = crate::AdminEntryPolicy::default().protect(create_router(
            gateway.clone(),
            state,
            Arc::new(CeCapabilityProvider),
            None,
            None,
            None,
        ));
        for (method, target, suffix) in [
            ("GET", "read", ""),
            ("PUT", "write", ""),
            ("DELETE", "delete", ""),
            ("POST", "write", "/test"),
        ] {
            for (id, status) in [
                (target, StatusCode::FORBIDDEN),
                ("allowed", StatusCode::NOT_FOUND),
            ] {
                let request = Request::builder()
                    .method(method)
                    .uri(format!("/api/v1/web-providers/{id}{suffix}"))
                    .header("host", "localhost")
                    .header("origin", "http://localhost")
                    .header(crate::http_auth::CSRF_HEADER, "1")
                    .header("content-type", "application/json");
                let request = if let Some(value) = token {
                    request.header("authorization", format!("Bearer {value}"))
                } else {
                    request.header(
                        "cookie",
                        format!("{}={native}", crate::http_auth::ACCESS_COOKIE),
                    )
                };
                let response = app.clone().oneshot(request.body(Body::from("{}"))?).await?;
                assert_eq!(response.status(), status, "{mode:?} {method} {id}{suffix}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn media_single_kind_denial_matches_cookie_desktop_and_cli() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Restricted;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Restricted {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "media_understanding"
                && (resource.id != Some("audio") || action != AdminAction::Write)
            {
                return Err(AuthorizationDenied::forbidden("denied", "Denied"));
            }
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, _, native) = contents_fixture(dir.path()).await?;
    let cli = desktop_cli_token(&gateway, &native).await?;
    for (mode, token) in [
        (AdminMode::Server, None),
        (AdminMode::Desktop, Some(&native)),
        (AdminMode::Server, Some(&cli)),
    ] {
        let mut state = AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), mode);
        state.authorizer = Arc::new(Restricted);
        let app = crate::AdminEntryPolicy::default().protect(create_router(
            gateway.clone(),
            state,
            Arc::new(CeCapabilityProvider),
            None,
            None,
            None,
        ));
        let request = Request::put("/api/v1/media-understanding/audio")
            .header("host", "localhost")
            .header("origin", "http://localhost")
            .header(crate::http_auth::CSRF_HEADER, "1")
            .header("content-type", "application/json");
        let request = if let Some(value) = token {
            request.header("authorization", format!("Bearer {value}"))
        } else {
            request.header(
                "cookie",
                format!("{}={native}", crate::http_auth::ACCESS_COOKIE),
            )
        };
        let response = app
            .oneshot(request.body(Body::from(r#"{"enabled":false,"revision":0}"#))?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{mode:?}");
    }
    Ok(())
}
#[tokio::test]
async fn media_sqlite_concurrent_revision() -> anyhow::Result<()> {
    media_concurrent_revision(None).await
}
#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn media_postgres_concurrent_revision() -> anyhow::Result<()> {
    use futures::FutureExt;
    let schema = stravia_core::test_support::IsolatedPostgresSchema::connect_latest(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        "media_cas",
        4,
    )
    .await?;
    let result =
        std::panic::AssertUnwindSafe(media_concurrent_revision(Some(schema.isolated_url()?)))
            .catch_unwind()
            .await;
    schema.close().await?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
async fn media_concurrent_revision(postgres: Option<String>) -> anyhow::Result<()> {
    use serde_json::json;
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut config = GatewayConfig {
        data_dir: dir.path().join("media"),
        ..Default::default()
    };
    if let Some(url) = postgres {
        config.storage.backend = stravia_core::config::StorageBackendKind::Postgres;
        config.storage.postgres.url = Some(url);
        config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
    }
    let first = Gateway::new(config.clone()).await?;
    let second = Gateway::new(config).await?;
    let a = create_unprotected_router(first.clone());
    let b = create_unprotected_router(second.clone());
    for (path, left, right) in [
        (
            "media-generation/config",
            json!({"image":{"enabled":true},"speech":{"enabled":false}}),
            json!({"image":{"enabled":false},"speech":{"enabled":true}}),
        ),
        (
            "platform-llm",
            json!({"route_id":null}),
            json!({"route_id":null}),
        ),
        (
            "media-understanding/audio",
            json!({"enabled":false,"default_language":"en"}),
            json!({"enabled":false,"default_language":"zh"}),
        ),
    ] {
        let send = |router: Router, input: serde_json::Value| {
            router.oneshot(
                Request::put(format!("/api/v1/{path}"))
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
        };
        let read = |router: Router| {
            router.oneshot(
                Request::get(format!(
                    "/api/v1/{}",
                    path.strip_suffix("/audio").unwrap_or(path)
                ))
                .body(Body::empty())
                .unwrap(),
            )
        };
        let snapshot = |router: Router| {
            let response = read(router);
            async move {
                let response = response.await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["data"].take()
            }
        };
        let version = |data: &serde_json::Value| {
            if path.ends_with("/audio") {
                data["audio"]["revision"].as_u64().unwrap()
            } else {
                data["revision"].as_u64().unwrap()
            }
        };
        for bad in [json!({}), json!({"revision":0}), left.clone()] {
            assert_eq!(
                send(a.clone(), bad).await?.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}"
            );
        }
        for concurrent in [false, true] {
            let (one, two) = tokio::join!(snapshot(a.clone()), snapshot(b.clone()));
            assert_eq!(one, two);
            let mut left = left.clone();
            let mut right = right.clone();
            left["revision"] = json!(version(&one));
            right["revision"] = json!(version(&two));
            if concurrent {
                let barrier = tokio::sync::Barrier::new(2);
                let (x, y) = tokio::try_join!(
                    async {
                        barrier.wait().await;
                        send(a.clone(), left).await
                    },
                    async {
                        barrier.wait().await;
                        send(b.clone(), right).await
                    }
                )?;
                let mut statuses = [x.status(), y.status()];
                statuses.sort();
                assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{path}");
            } else {
                assert_eq!(
                    send(a.clone(), left).await?.status(),
                    StatusCode::OK,
                    "{path}"
                );
                let winner = snapshot(a.clone()).await;
                assert_eq!(
                    send(b.clone(), right).await?.status(),
                    StatusCode::CONFLICT,
                    "{path}"
                );
                assert_eq!(snapshot(b.clone()).await, winner);
            }
            let current = snapshot(b.clone()).await;
            assert!(version(&current) > version(&one));
            assert_eq!(snapshot(a.clone()).await, current, "{path}");
        }
    }
    second.shutdown().await;
    first.shutdown().await;
    Ok(())
}
#[tokio::test]
async fn web_search_sqlite_concurrent_revision() -> anyhow::Result<()> {
    web_search_concurrent_revision(None).await
}
#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn web_search_postgres_concurrent_revision() -> anyhow::Result<()> {
    use futures::FutureExt;
    let schema = stravia_core::test_support::IsolatedPostgresSchema::connect_latest(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        "web_search_cas",
        4,
    )
    .await?;
    let result =
        std::panic::AssertUnwindSafe(web_search_concurrent_revision(Some(schema.isolated_url()?)))
            .catch_unwind()
            .await;
    schema.close().await?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
async fn web_search_concurrent_revision(postgres: Option<String>) -> anyhow::Result<()> {
    use serde_json::{Value, json};
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir()?;
    let mut config = GatewayConfig {
        data_dir: dir.path().join("first"),
        ..Default::default()
    };
    if let Some(url) = postgres {
        config.storage.backend = stravia_core::config::StorageBackendKind::Postgres;
        config.storage.postgres.url = Some(url);
        config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
    }
    // 两个 Gateway 共享数据库，但连接池和 route_media_mutation 彼此独立。
    let first = Gateway::new(config.clone()).await?;
    let second = Gateway::new(config).await?;
    let a = create_unprotected_router(first.clone());
    let b = create_unprotected_router(second.clone());
    for (path, method, body) in [
        (
            "settings/platform_tool_display",
            "PUT",
            json!({"revision":0,"setting":{"key":"platform_tool_display","value":"off"}}),
        ),
        (
            "updates/channel",
            "PUT",
            json!({"revision":0,"channel":"beta"}),
        ),
        (
            "updates/skipped-version",
            "PUT",
            json!({"revision":1,"version":"1.2.3"}),
        ),
        (
            "updates/check",
            "POST",
            json!({"revision":2,"mode":"manual"}),
        ),
    ] {
        let send = |app: axum::Router| {
            app.oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/v1/{path}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        let (one, two) = tokio::try_join!(send(a.clone()), send(b.clone()))?;
        let mut results = [one.status(), two.status()];
        results.sort();
        assert_eq!(results, [StatusCode::OK, StatusCode::CONFLICT], "{path}");
    }
    // 两个实例分别从同一版本开始：删除和选用必须恰有一个成功。
    let admin = first.admin();
    admin
        .set_setting(
            "outbound_proxy",
            r#"{"proxies":[{"id":"race","name":"local","url":"http://localhost:1234"}]}"#,
        )
        .await?;
    let barrier = tokio::sync::Barrier::new(2);
    let change = |app: axum::Router, key: &'static str, value: Value| {
        let ready = &barrier;
        async move {
            let snapshot = app
                .clone()
                .oneshot(
                    Request::get(format!("/api/v1/settings/{key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let snapshot: Value =
                serde_json::from_slice(&to_bytes(snapshot.into_body(), 4096).await.unwrap())
                    .unwrap();
            ready.wait().await;
            app.oneshot(Request::put(format!("/api/v1/settings/{key}")).header("content-type","application/json").body(Body::from(json!({"revision":snapshot["data"]["revision"],"setting":{"key":key,"value":value}}).to_string())).unwrap()).await.unwrap().status()
        }
    };
    let (deleted, selected) = tokio::join!(
        change(a.clone(), "outbound_proxy", json!({"proxies":[]})),
        change(b.clone(), "update_proxy_mode", json!("race"))
    );
    assert!(
        matches!(
            (deleted, selected),
            (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
        ),
        "{deleted} {selected}"
    );
    let proxies = admin.get_setting("outbound_proxy").await?.unwrap();
    let mode = second
        .admin()
        .get_setting("update_proxy_mode")
        .await?
        .unwrap();
    assert_eq!(mode == "race", proxies.contains("race"));
    let path = "/api/v1/web-search/config";
    for revision in 0..2 {
        let put = |app: axum::Router, backend: Value| {
            let input =
                json!({"enabled":false,"backend":backend,"revision":revision,"updated_at":""});
            app.oneshot(
                Request::put(path)
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
        };
        let (a_result, b_result) = tokio::join!(
            put(a.clone(), Value::Null),
            put(b.clone(), json!({"kind":"external","route_id":null}))
        );
        let (a_result, b_result) = (a_result?, b_result?);
        let (success, conflict) = if a_result.status() == StatusCode::OK {
            (a_result, b_result)
        } else {
            (b_result, a_result)
        };
        assert_eq!(success.status(), StatusCode::OK);
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let conflict: Value = serde_json::from_slice(&to_bytes(conflict.into_body(), 4096).await?)?;
        assert_eq!(conflict["code"], "WEB_SEARCH_CONFIG_CONFLICT");
        assert_eq!(conflict["commit_state"], "none");
        let saved: Value = serde_json::from_slice(&to_bytes(success.into_body(), 4096).await?)?;
        assert_eq!(saved["data"]["revision"], revision + 1);
        let loaded = first.admin().get_web_search_config().await?;
        assert_eq!(saved["data"], serde_json::to_value(loaded)?);
    }
    second.shutdown().await;
    first.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn web_provider_kinds_route_requires_admin_auth() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway, auth.clone());
    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/web-provider-kinds").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let tokens = auth.login_native().await?;
    let allowed = app
        .oneshot(
            Request::get("/api/v1/web-provider-kinds")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(allowed.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(allowed.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"], serde_json::json!([]));
    Ok(())
}

#[tokio::test]
async fn web_access_admin_routes_persist_masked_providers_and_atomic_priority() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let factory = std::sync::Arc::new(TestHttpWebProviderFactory {
        descriptor: stravia_web_access_contract::WebProviderKindDescriptor {
            kind: "remote-search".into(),
            capabilities: stravia_web_access_contract::WebProviderCapabilities {
                search: true,
                fetch: true,
            },
            requires_api_key: true,
            singleton: false,
            allow_delete: true,
        },
        available: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let gateway = stravia_core::GatewayBuilder::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .web_provider_factory(factory)
    .build()
    .await?;
    let app = create_unprotected_router(gateway);

    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/web-providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"name":"Remote primary","kind":"remote-search","api_key":"secret-key"}"#,
                ))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert!(created_json["data"].get("api_key").is_none());
    assert_eq!(created_json["data"]["api_key_configured"], true);
    assert_eq!(
        created_json["data"]["capabilities"],
        serde_json::json!({ "search": true, "fetch": true })
    );
    let id = created_json["data"]["id"]
        .as_str()
        .expect("Web Provider ID");

    let updated = app
        .clone()
        .oneshot(
            Request::put("/api/v1/web-access/settings")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "search_provider_ids": [id],
                    "fetch_provider_ids": [id]
                }))?))?,
        )
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);

    let deleted = app
        .clone()
        .oneshot(Request::delete(format!("/api/v1/web-providers/{id}")).body(Body::empty())?)
        .await?;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let settings = app
        .oneshot(Request::get("/api/v1/web-access/settings").body(Body::empty())?)
        .await?;
    assert_eq!(settings.status(), StatusCode::OK);
    let settings_body = to_bytes(settings.into_body(), usize::MAX).await?;
    let settings_json: serde_json::Value = serde_json::from_slice(&settings_body)?;
    assert_eq!(
        settings_json["data"]["search_provider_ids"],
        serde_json::json!([])
    );
    assert_eq!(
        settings_json["data"]["fetch_provider_ids"],
        serde_json::json!([])
    );
    Ok(())
}

// 安装的专属 Vendor 必须能通过标准 catalog 流程创建；
// 目录解析失败要返回结构化错误码,而不是 200 + 裸错误串。
#[tokio::test]
async fn provider_create_accepts_builtin_vendors_and_codes_catalog_mismatches() -> anyhow::Result<()>
{
    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, "command-code")
        .await?;
    let app = create_unprotected_router(gateway);

    let catalog_response = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(catalog_response.status(), StatusCode::OK);
    let catalog_body = to_bytes(catalog_response.into_body(), usize::MAX).await?;
    let catalog: serde_json::Value = serde_json::from_slice(&catalog_body)?;
    let channel = catalog["data"]["items"]
        .as_array()
        .expect("provider list")
        .iter()
        .find(|provider| provider["id"] == "command-code")
        .and_then(|provider| provider["channels"].as_array())
        .and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel["id"] == "default")
                .cloned()
        })
        .expect("command-code must be exposed as a catalog provider");
    assert_eq!(channel["protocol"], "command-code");
    assert_eq!(channel["base_url"], "https://api.commandcode.ai");
    let fingerprint = channel["fingerprint"].as_str().expect("fingerprint");

    // 发现必须同时验证账号订阅与客户端目录；所有端点均由本地夹具提供。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let mock_models = axum::routing::get(|| async {
        axum::Json(serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "deepseek/deepseek-v4-pro",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "DeepSeek V4 Pro (latest)",
                    "minimumPlan": "individual-pro",
                    "context_length": 1000000
                },
                {
                    "id": "claude-fable-5",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "Claude Fable 5",
                    "minimumPlan": "individual-pro",
                    "context_length": 1000000
                },
                {
                    "id": "commandcode/ccc-private-1",
                    "object": "model",
                    "owned_by": "command-code",
                    "name": "CCC Private 1",
                    "minimumPlan": "individual-pro",
                    "context_length": 64000
                }
            ]
        }))
    });
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .route("/provider/v1/models", mock_models)
                .route(
                    "/alpha/whoami",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({"org": {"id": "test-org"}}))
                    }),
                )
                .route(
                    "/alpha/billing/subscriptions",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({
                            "success": true,
                            "data": {"planId": "individual-pro", "status": "active"}
                        }))
                    }),
                ),
        )
        .await
    });

    let create = |source: serde_json::Value| {
        app.clone().oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Command Code",
                        "source": source,
                        "credential": { "type": "api_key", "value": "sk-commandcode" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
    };

    let created = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "command-code",
        "channel_id": "default",
        "fingerprint": fingerprint,
        "base_url_override": format!("http://{address}"),
    }))
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["vendor"], "command-code");
    assert_eq!(created_json["data"]["protocol"], "command-code");
    assert_eq!(
        created_json["data"]["base_url"],
        format!("http://{address}")
    );
    let provider_id = created_json["data"]["id"].as_str().expect("provider id");

    // 模型清单经 HTTP 发现自 mock 端点;同步后持久化,id 在 canonical 目录
    // 命中时补齐缺少的元数据,未命中时保留上游规格,不依赖远端目录 scope。
    let synced = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models/sync"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(synced.status(), StatusCode::OK);
    let synced_body = to_bytes(synced.into_body(), usize::MAX).await?;
    let synced_json: serde_json::Value = serde_json::from_slice(&synced_body)?;
    assert_eq!(synced_json["data"]["added"], 3);

    let models = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/providers/{provider_id}/models")).body(Body::empty())?,
        )
        .await?;
    assert_eq!(models.status(), StatusCode::OK);
    let models_body = to_bytes(models.into_body(), usize::MAX).await?;
    let models_json: serde_json::Value = serde_json::from_slice(&models_body)?;
    let mut entries: Vec<serde_json::Value> = models_json["data"]["items"]
        .as_array()
        .expect("persisted models")
        .clone();
    // 发现结果没有顺序契约，按 ID 检查对应的元数据。
    entries.sort_unstable_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let model_ids: Vec<&str> = entries
        .iter()
        .map(|model| model["id"].as_str().expect("model id"))
        .collect();
    assert_eq!(
        model_ids,
        vec![
            "claude-fable-5",
            "commandcode/ccc-private-1",
            "deepseek/deepseek-v4-pro",
        ]
    );

    // canonical 目录补齐上游未提供的上下文。
    let deepseek = &entries[2];
    assert_eq!(deepseek["specification"]["limit"]["context"], 1000000);

    // 发现来源的模型默认没有固定字段，也没有可恢复字段。
    let detail = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{provider_id}/model?model_id=deepseek%2Fdeepseek-v4-pro"
            ))
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body = to_bytes(detail.into_body(), usize::MAX).await?;
    let detail_json: serde_json::Value = serde_json::from_slice(&detail_body)?;
    assert_eq!(detail_json["data"]["pinned_fields"], serde_json::json!([]));
    assert_eq!(
        detail_json["data"]["restorable_fields"],
        serde_json::json!([])
    );
    let revision = detail_json["data"]["revision"]
        .as_i64()
        .expect("model revision");
    let source_description = detail_json["data"]["metadata"]["description"].clone();

    // 只固定本次明确修改的字段。
    let updated = app
        .clone()
        .oneshot(
            Request::patch(format!("/api/v1/providers/{provider_id}/model"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "deepseek/deepseek-v4-pro",
                    "revision": revision,
                    "changes": {
                        "description": "Locally pinned description",
                        "cost.input": {"amount": "9.5", "currency": "usd"}
                    }
                }))?))?,
        )
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated_body = to_bytes(updated.into_body(), usize::MAX).await?;
    let updated_json: serde_json::Value = serde_json::from_slice(&updated_body)?;
    assert_eq!(
        updated_json["data"]["pinned_fields"],
        serde_json::json!(["description", "cost.input"])
    );
    assert_eq!(
        updated_json["data"]["restorable_fields"],
        serde_json::json!(["description", "cost.input"])
    );
    let revision = updated_json["data"]["revision"]
        .as_i64()
        .expect("updated revision");

    // 再次同步只更新未固定字段，固定值保持。
    let resynced = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models/sync"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resynced.status(), StatusCode::OK);
    let resynced = app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/providers/{provider_id}/model?model_id=deepseek%2Fdeepseek-v4-pro"
            ))
            .body(Body::empty())?,
        )
        .await?;
    let resynced_body = to_bytes(resynced.into_body(), usize::MAX).await?;
    let resynced_json: serde_json::Value = serde_json::from_slice(&resynced_body)?;
    assert_eq!(
        resynced_json["data"]["metadata"]["description"],
        "Locally pinned description"
    );
    assert_eq!(resynced_json["data"]["metadata"]["cost"]["input"], "9.5");

    // 恢复一个字段后仅解除该固定，并还原来源值。
    let restored = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "deepseek/deepseek-v4-pro",
                "revision": revision,
                "fields": ["description"]
            }))?))?,
        )
        .await?;
    assert_eq!(restored.status(), StatusCode::OK);
    let restored_body = to_bytes(restored.into_body(), usize::MAX).await?;
    let restored_json: serde_json::Value = serde_json::from_slice(&restored_body)?;
    assert_eq!(
        restored_json["data"]["pinned_fields"],
        serde_json::json!(["cost.input"])
    );
    assert_eq!(
        restored_json["data"]["restorable_fields"],
        serde_json::json!(["cost.input"])
    );
    assert_eq!(
        restored_json["data"]["metadata"]["description"],
        source_description,
    );

    // 未固定的字段不可恢复。
    let rejected = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "deepseek/deepseek-v4-pro",
                "revision": restored_json["data"]["revision"],
                "fields": ["description"]
            }))?))?,
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected_body = to_bytes(rejected.into_body(), usize::MAX).await?;
    let rejected_json: serde_json::Value = serde_json::from_slice(&rejected_body)?;
    assert_eq!(rejected_json["code"], "PROVIDER_MODEL_FIELD_NOT_PINNED");

    // 本地手工模型没有来源规格，不提供恢复。
    let manual = app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/providers/{provider_id}/models"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "manual/local",
                    "metadata": {"id": "manual/local", "name": "Local"}
                }))?))?,
        )
        .await?;
    assert_eq!(manual.status(), StatusCode::CREATED);
    let manual_body = to_bytes(manual.into_body(), usize::MAX).await?;
    let manual_json: serde_json::Value = serde_json::from_slice(&manual_body)?;
    assert_eq!(
        manual_json["data"]["restorable_fields"],
        serde_json::json!([])
    );
    let unavailable = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/providers/{provider_id}/model/restore-sync"
            ))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&serde_json::json!({
                "model_id": "manual/local",
                "revision": manual_json["data"]["revision"],
                "fields": []
            }))?))?,
        )
        .await?;
    assert_eq!(unavailable.status(), StatusCode::CONFLICT);
    let unavailable_body = to_bytes(unavailable.into_body(), usize::MAX).await?;
    let unavailable_json: serde_json::Value = serde_json::from_slice(&unavailable_body)?;
    assert_eq!(
        unavailable_json["code"],
        "PROVIDER_MODEL_SOURCE_UNAVAILABLE"
    );

    server.abort();

    let stale = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "command-code",
        "channel_id": "default",
        "fingerprint": "stale-fingerprint",
    }))
    .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let stale_body = to_bytes(stale.into_body(), usize::MAX).await?;
    let stale_json: serde_json::Value = serde_json::from_slice(&stale_body)?;
    assert_eq!(stale_json["code"], "CATALOG_FINGERPRINT_STALE");
    assert_eq!(stale_json["params"]["provider_id"], "command-code");

    let missing = create(serde_json::json!({
        "type": "catalog",
        "provider_id": "gone-vendor",
        "channel_id": "default",
        "fingerprint": "fingerprint",
    }))
    .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let missing_body = to_bytes(missing.into_body(), usize::MAX).await?;
    let missing_json: serde_json::Value = serde_json::from_slice(&missing_body)?;
    assert_eq!(missing_json["code"], "CATALOG_PROVIDER_NOT_FOUND");
    assert_eq!(missing_json["params"]["provider_id"], "gone-vendor");

    Ok(())
}

// ── Provider Catalog parity over management HTTP ─────────────────────────
//
// The real base Wasm component fetches the catalog from an in-process
// fixture through the production `sync-catalog` boundary; management HTTP
// drives refresh, dynamic registration, provider creation, scoped models,
// the logo endpoint, and catalog removal semantics. No request reaches the
// production network — the catalog origin is injected at construction.

const CATALOG_TEST_SVG: &[u8] =
    b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 4 4\"><rect width=\"4\" height=\"4\"/></svg>";

#[derive(Clone)]
struct FakeCatalog {
    state: Arc<tokio::sync::RwLock<FakeCatalogState>>,
    base_url: String,
}

struct FakeCatalogState {
    revision: String,
    index: serde_json::Value,
    scopes: std::collections::HashMap<String, serde_json::Value>,
}

impl FakeCatalog {
    async fn start() -> anyhow::Result<Self> {
        let state = Arc::new(tokio::sync::RwLock::new(FakeCatalogState {
            revision: "rev-1".to_owned(),
            index: serde_json::json!({
                "fake-zen": {
                    "id": "fake-zen",
                    "name": "Fake Zen",
                    "npm": "@ai-sdk/openai-compatible",
                    "api": "http://upstream.invalid/v1"
                },
                "impossible": {
                    "id": "impossible",
                    "name": "Impossible",
                    "npm": "@totally/unknown-sdk"
                }
            }),
            scopes: std::collections::HashMap::from([(
                "fake-zen".to_owned(),
                serde_json::json!({
                    "zen-1": {
                        "id": "zen-1",
                        "name": "Zen One",
                        "tool_call": true,
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "limit": { "context": 200000, "output": 8192 },
                        "cost": { "input": 1.0, "output": 2.0 }
                    }
                }),
            )]),
        }));
        let app = axum::Router::new()
            .route("/version.json", axum::routing::get(catalog_version))
            .route("/providers.json", axum::routing::get(catalog_index))
            .route("/models.json", axum::routing::get(canonical_models))
            .route(
                "/providers/{id}/models.json",
                axum::routing::get(catalog_scope),
            )
            .route("/logos/{file}", axum::routing::get(catalog_logo))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { state, base_url })
    }

    async fn set_index(&self, revision: &str, index: serde_json::Value) {
        let mut state = self.state.write().await;
        state.revision = revision.to_owned();
        state.index = index;
    }
}

async fn catalog_version(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    axum::Json(serde_json::json!({
        "revision": state.revision,
        "generated_at": "2025-01-01T00:00:00Z",
    }))
}

async fn catalog_index(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    axum::Json(state.index.clone())
}

async fn canonical_models() -> impl axum::response::IntoResponse {
    axum::Json(serde_json::json!({
        "acme/m-1": { "id": "acme/m-1", "name": "Acme Model One" }
    }))
}

async fn catalog_scope(
    axum::extract::State(state): axum::extract::State<Arc<tokio::sync::RwLock<FakeCatalogState>>>,
    axum::extract::Path(provider_id): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    match state.scopes.get(&provider_id) {
        Some(body) => axum::Json(body.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn catalog_logo() -> impl axum::response::IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], CATALOG_TEST_SVG)
}

#[tokio::test]
async fn catalog_parity_drives_dynamic_profiles_through_management_http() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let catalog = FakeCatalog::start().await?;
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            catalog_base_url: Some(catalog.base_url.clone()),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    let app = create_unprotected_router(gateway);

    // Remote refresh over management HTTP installs the confirmed snapshot.
    let refreshed = app
        .clone()
        .oneshot(Request::post("/api/v1/catalog/refresh").body(Body::empty())?)
        .await?;
    assert_eq!(refreshed.status(), StatusCode::OK);
    let refreshed_body = to_bytes(refreshed.into_body(), usize::MAX).await?;
    let refreshed_json: serde_json::Value = serde_json::from_slice(&refreshed_body)?;
    assert_eq!(refreshed_json["data"]["revision"], "rev-1");

    // Dynamic registration is visible through the catalog list endpoint; an
    // entry with an unmapped npm never registers.
    let providers = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers").body(Body::empty())?)
        .await?;
    assert_eq!(providers.status(), StatusCode::OK);
    let providers_body = to_bytes(providers.into_body(), usize::MAX).await?;
    let providers_json: serde_json::Value = serde_json::from_slice(&providers_body)?;
    let zen = providers_json["data"]["items"]
        .as_array()
        .expect("provider list")
        .iter()
        .find(|provider| provider["id"] == "fake-zen")
        .cloned()
        .expect("compatible catalog entry registers over HTTP");
    assert!(
        providers_json["data"]["items"]
            .as_array()
            .expect("provider list")
            .iter()
            .all(|provider| provider["id"] != "impossible")
    );
    let fingerprint = zen["channels"]
        .as_array()
        .and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel["id"] == "default")
                .and_then(|channel| channel["fingerprint"].as_str())
        })
        .expect("default channel fingerprint")
        .to_owned();

    // Provider creation goes through management HTTP, not an internal call.
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Zen",
                        "source": {
                            "type": "catalog",
                            "provider_id": "fake-zen",
                            "channel_id": "default",
                            "fingerprint": fingerprint,
                        },
                        "credential": { "type": "none" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_body = to_bytes(created.into_body(), usize::MAX).await?;
    let created_json: serde_json::Value = serde_json::from_slice(&created_body)?;
    assert_eq!(created_json["data"]["vendor"], "fake-zen");

    // Scoped models and the logo endpoint are management-HTTP visible.
    let models = app
        .clone()
        .oneshot(
            Request::get("/api/v1/catalog/providers/fake-zen/channels/default/models")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(models.status(), StatusCode::OK);
    let models_body = to_bytes(models.into_body(), usize::MAX).await?;
    let models_json: serde_json::Value = serde_json::from_slice(&models_body)?;
    assert!(
        models_json["data"]["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|model| model["id"] == "zen-1"))
    );

    let logo = app
        .clone()
        .oneshot(Request::get("/api/v1/catalog/providers/fake-zen/logo").body(Body::empty())?)
        .await?;
    assert_eq!(logo.status(), StatusCode::OK);
    assert_eq!(
        logo.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/svg+xml")
    );
    let logo_body = to_bytes(logo.into_body(), usize::MAX).await?;
    assert_eq!(logo_body, CATALOG_TEST_SVG);

    // A confirmed refresh removing the entry blocks new creations with the
    // typed catalog miss while the saved provider stays listed.
    catalog
        .set_index(
            "rev-2",
            serde_json::json!({
                "other-zen": {
                    "id": "other-zen",
                    "name": "Other Zen",
                    "npm": "@ai-sdk/openai-compatible"
                }
            }),
        )
        .await;
    let refreshed = app
        .clone()
        .oneshot(Request::post("/api/v1/catalog/refresh").body(Body::empty())?)
        .await?;
    assert_eq!(refreshed.status(), StatusCode::OK);

    let rejected = app
        .clone()
        .oneshot(
            Request::post("/api/v1/providers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "name": "Zen Two",
                        "source": {
                            "type": "catalog",
                            "provider_id": "fake-zen",
                            "channel_id": "default",
                            "fingerprint": fingerprint,
                        },
                        "credential": { "type": "none" }
                    }))
                    .expect("serialize create provider request"),
                ))
                .expect("build create provider request"),
        )
        .await?;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);
    let rejected_body = to_bytes(rejected.into_body(), usize::MAX).await?;
    let rejected_json: serde_json::Value = serde_json::from_slice(&rejected_body)?;
    assert_eq!(rejected_json["code"], "CATALOG_PROVIDER_NOT_FOUND");

    let listed = app
        .oneshot(Request::get("/api/v1/providers").body(Body::empty())?)
        .await?;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed_body = to_bytes(listed.into_body(), usize::MAX).await?;
    let listed_json: serde_json::Value = serde_json::from_slice(&listed_body)?;
    assert!(
        listed_json["data"]["items"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|provider| provider["vendor"] == "fake-zen")),
        "the saved provider survives removal from the advertised catalog"
    );

    Ok(())
}

#[tokio::test]
async fn observation_contents_rejects_invalid_ids_with_stable_code() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway, auth.clone());
    let tokens = auth.login_native().await?;
    let too_many = (1..=257)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    for query in [
        "",
        "?ids=",
        "?ids=1,,2",
        "?ids=0",
        "?ids=-3",
        "?ids=abc",
        "?ids=01",
        "?ids=%2B1",
        "?ids=%201",
        "?ids=1,02",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(format!("?ids={too_many}")))
    {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/observations/contents{query}"))
                    .header("authorization", format!("Bearer {}", tokens.access_token))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["code"], "invalid_observation_ids", "{query}");
    }
    Ok(())
}

#[tokio::test]
async fn observation_sse_streams_close_promptly_on_request_shutdown() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);
    let server = crate::start_http_server(("127.0.0.1", 0), app).await?;
    let base = format!("http://{}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;

    let events = client
        .get(format!("{base}/api/v1/observations/events?after=0"))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(events.status(), StatusCode::OK);

    let live = client
        .get(format!(
            "{base}/api/v1/observations/interactions/missing/live"
        ))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(live.status(), StatusCode::OK);

    server.handle().shutdown();
    gateway.request_shutdown();

    tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
        .await
        .expect("HTTP server must drain promptly once observation SSE streams close")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), events.text())
        .await
        .expect("observation events SSE must reach EOF")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), live.text())
        .await
        .expect("interaction live SSE must reach EOF")?;

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn worker_events_sse_stream_closes_promptly_on_request_shutdown() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);
    let server = crate::start_http_server(("127.0.0.1", 0), app).await?;
    let base = format!("http://{}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;

    let events = client
        .get(format!("{base}/api/v1/workers/events"))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(events.status(), StatusCode::OK);

    server.handle().shutdown();
    gateway.request_shutdown();

    tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
        .await
        .expect("HTTP server must drain promptly once worker events SSE stream closes")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), events.text())
        .await
        .expect("worker events SSE must reach EOF")?;

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn target_group_thinking_map_endpoints_update_shared_members_and_preserve_custom()
-> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);

    let admin = gateway.admin();
    let mut provider_ids = Vec::new();
    for name in ["Pool 1", "Pool 2"] {
        let provider = admin
            .create_provider(stravia_core::db::models::CreateProvider {
                name: Some(name.into()),
                source: stravia_core::db::models::ProviderSourceInput::Custom {
                    vendor: "custom".into(),
                    channel: "default".into(),
                    protocol: Some("anthropic-messages".into()),
                    base_url: "http://127.0.0.1:9".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: stravia_core::db::models::ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            })
            .await?;
        admin
            .create_manual_provider_model(
                &provider.id,
                "shared-model",
                stravia_core::provider_models::CreateManualProviderModel {
                    template_id: None,
                    metadata: serde_json::json!({
                        "id": "shared-model",
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "reasoning_efforts": ["none", "medium", "high"]
                    }),
                },
            )
            .await?;
        provider_ids.push(provider.id);
    }

    let hidden_all = [
        "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ]
    .into_iter()
    .map(|level| serde_json::json!({ "level": level, "control": { "type": "hidden" }, "source": "overridden" }))
    .collect::<Vec<_>>();

    let create_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "model_id": "group-route",
                        "purpose": "inference",
                        "targets": [
                            {
                                "backend_kind": "provider",
                                "provider_id": provider_ids[0],
                                "model": "shared-model",
                                "enabled": true,
                                "priority": 0,
                                "first_token_timeout_ms": 300000,
                                "config_mode": "shared",
                                "thinking_level_map": hidden_all,
                            },
                            {
                                "backend_kind": "provider",
                                "provider_id": provider_ids[1],
                                "model": "shared-model",
                                "enabled": true,
                                "priority": 0,
                                "first_token_timeout_ms": 60000,
                                "config_mode": "custom",
                                "thinking_level_map": hidden_all,
                            }
                        ]
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(create_response.status(), StatusCode::OK);

    let regen_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/group-route/target-groups/thinking-map/regenerate")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "enabled": true,
                        "priority": 0,
                        "model": "shared-model",
                        "include_custom": false
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(regen_response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(regen_response.into_body(), usize::MAX).await?)?;
    let targets = body["data"]["targets"].as_array().expect("targets array");
    let shared = targets
        .iter()
        .find(|t| t["provider_id"] == provider_ids[0])
        .expect("shared target");
    let custom = targets
        .iter()
        .find(|t| t["provider_id"] == provider_ids[1])
        .expect("custom target");
    assert_eq!(shared["config_mode"], "shared");
    assert_eq!(custom["config_mode"], "custom");
    assert_eq!(
        shared["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["value"],
        "high"
    );
    assert_eq!(
        custom["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["type"],
        "hidden"
    );

    let reset_response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/group-route/target-groups/thinking-map/reset")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "enabled": true,
                        "priority": 0,
                        "model": "shared-model",
                        "level": "high",
                        "include_custom": true
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(reset_response.status(), StatusCode::OK);
    let reset_body: serde_json::Value =
        serde_json::from_slice(&to_bytes(reset_response.into_body(), usize::MAX).await?)?;
    let custom_after = reset_body["data"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["provider_id"] == provider_ids[1])
        .unwrap();
    assert_eq!(
        custom_after["thinking_level_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["level"] == "high")
            .unwrap()["control"]["value"],
        "high"
    );

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn worker_stats_and_observation_worker_filter_http_endpoints() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);

    // 1) GET /api/v1/stats/workers returns 200 with empty list on MemoryStorage
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/workers")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"], serde_json::json!([]));

    // 2) GET /api/v1/stats/workers rejects non-15m aligned window with 400
    let bad_window = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/workers?start_at=1000&end_at=2000")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(bad_window.status(), StatusCode::BAD_REQUEST);

    // 3) GET /api/v1/stats/overview?worker_ids=w1 and /stats/series?worker_ids=w1 succeed
    let overview = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/overview?worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(overview.status(), StatusCode::OK);

    let series = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/series?worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(series.status(), StatusCode::OK);

    // 4) Mutual exclusion: provider_ids + worker_ids => 400; api_key_ids + worker_ids => 400
    let conflict_pw = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/overview?provider_ids=p1&worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(conflict_pw.status(), StatusCode::BAD_REQUEST);

    let conflict_kw = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/series?api_key_ids=k1&worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(conflict_kw.status(), StatusCode::BAD_REQUEST);

    // 5) /api/v1/observations/* accepts ?worker= query param cleanly
    let obs_forest = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/interactions?worker=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(obs_forest.status(), StatusCode::OK);

    let obs_upstream = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/upstream-errors?worker=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(obs_upstream.status(), StatusCode::OK);

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn polymorphic_models_http_api_bind_unbind_target_statuses_and_409_blockers()
-> anyhow::Result<()> {
    use stravia_worker::{ControlFrame, WorkerControlStream};
    use stravia_worker_contract::{
        HardwareSnapshot, Hello, ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind,
        NodeSnapshot, PlatformToWorkerMessage, ProtocolVersion, RuntimeId, RuntimeSnapshot,
        StorageSnapshot, TelemetrySnapshot, WorkerEngineId, WorkerModelId, WorkerModelSnapshot,
        WorkerToPlatformMessage,
    };

    let data_dir = tempfile::tempdir()?;
    let gateway = memory_gateway(data_dir.path()).await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Hybrid Audio Provider".into()),
            source: ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: "https://example.test/v1".into(),
                models_source: None,
                static_models: None,
            },
            credential: ProviderCredentialInput::None,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "cloud-tts",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "cloud-tts",
                    "name": "Cloud TTS",
                    "modalities": {"input": ["text"], "output": ["audio"]},
                    "capabilities": ["audio_speech"]
                }),
                template_id: None,
            },
        )
        .await?;
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "cloud-img",
            CreateManualProviderModel {
                metadata: serde_json::json!({
                    "id": "cloud-img",
                    "name": "Cloud Image",
                    "modalities": {"input": ["text"], "output": ["image"]}
                }),
                template_id: None,
            },
        )
        .await?;

    // Create worker + model + connect live mock worker reporting queued_tasks = 3
    let created_worker = gateway
        .admin()
        .create_worker(stravia_admin::workers::CreateWorkerRequest {
            name: "http-audio-worker".into(),
            notes: None,
            tags: None,
            node_policy: None,
        })
        .await?;
    let worker_id = created_worker.worker.id.clone();
    let enrolled = gateway
        .worker_auth()
        .enroll_worker(&created_worker.enrollment_token.token, None)
        .await?;
    let auth_worker = gateway
        .worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;
    gateway
        .storage
        .workers()
        .sync_worker_models(
            &worker_id,
            &[stravia_worker::ReportedWorkerModel {
                engine_id: "audiocpp".into(),
                model_id: "kokoro".into(),
                install_state: ModelInstallState::Ready,
                disk_bytes: 128_000_000,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    ..Default::default()
                },
                source: None,
                last_reported_at: 1_700_000_000_000,
            }],
            1_700_000_000_000,
        )
        .await?;

    // Connect a live worker stream to verify live worker_online + active_queue_depth
    let (mut client_stream, server_stream) = WorkerControlStream::duplex(32);
    let registry = gateway.worker_connection_registry().clone();
    let serve_handle =
        tokio::spawn(async move { registry.serve_connection(auth_worker, server_stream).await });

    // Send Hello + Heartbeat with queued_tasks = 3
    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        runtime_id: RuntimeId::new("rt-http-1"),
        protocol_version: ProtocolVersion::new(1, 0),
        worker_software_version: "0.7.10".into(),
        supported_features: vec![],
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".into(),
                arch: "x86_64".into(),
                hostname: Some("test-host".into()),
                cpu_model: "Test CPU".into(),
                cpu_cores: 8,
                total_memory_bytes: 16 * 1024 * 1024 * 1024,
                available_memory_bytes: 12 * 1024 * 1024 * 1024,
                gpu_devices: vec![],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 100 * 1024 * 1024 * 1024,
                    runtime_root_available_bytes: 50 * 1024 * 1024 * 1024,
                    state_dir_available_bytes: None,
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "0.7.10".into(),
                protocol_version: ProtocolVersion::new(1, 0),
                supported_features: vec![],
                installed_components: vec![],
                installed_engines: vec![],
            },
            models: vec![WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audiocpp"),
                model_id: WorkerModelId::new("kokoro"),
                install_state: ModelInstallState::Ready,
                disk_bytes: 128_000_000,
                shared_blob_bytes: None,
                capabilities: ModelCapabilityMetadata {
                    supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                    supports_streaming: true,
                    ..Default::default()
                },
                source: None,
            }],
            capability_slots: vec![],
            available_capabilities: vec![stravia_worker_contract::WorkerCapability::Tts],
        },
        active_task_ids: vec![],
        completed_unacked_task_ids: vec![],
        active_ext_sessions: vec![],
        active_download_jobs: vec![],
    }));
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hello)?))
        .await?;
    let ack = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client_stream.source.recv(),
    )
    .await??
    .expect("expected HelloAck");
    let ControlFrame::Text(ack_txt) = ack else {
        panic!("expected HelloAck text frame");
    };
    let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
    assert!(matches!(msg, PlatformToWorkerMessage::HelloAck(_)));

    let hb = WorkerToPlatformMessage::Heartbeat(stravia_worker_contract::Heartbeat {
        seq: 1,
        telemetry: Some(TelemetrySnapshot {
            active_tasks: 1,
            queued_tasks: 3,
            active_downloads: 0,
            ..Default::default()
        }),
    });
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hb)?))
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let app = create_unprotected_router(gateway.clone());

    // 1. Implicit provider-only payload without backend_kind MUST fail (zero shims)
    let implicit = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "bad-implicit",
                    "purpose": "audio_speech",
                    "targets": [{"provider_id": provider.id, "model": "cloud-tts"}]
                }))?))?,
        )
        .await?;
    assert!(implicit.status().is_client_error());

    // 2. Create mixed audio_speech route with provider + worker + PerMillionCharacters billing
    let created = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "tts-http",
                    "purpose": "audio_speech",
                    "billing": {
                        "mode": "per_million_characters",
                        "amount": "12.5",
                        "currency": "usd"
                    },
                    "targets": [
                        {
                            "backend_kind": "provider",
                            "provider_id": provider.id,
                            "model": "cloud-tts",
                            "priority": 10
                        },
                        {
                            "backend_kind": "worker",
                            "worker_id": worker_id,
                            "engine_id": "audiocpp",
                            "model": "kokoro",
                            "priority": 10,
                            "max_queue_wait_ms": 2500
                        }
                    ]
                }))?))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await?)?;
    assert_eq!(created_json["data"]["purpose"], "audio_speech");
    assert_eq!(
        created_json["data"]["billing"]["mode"],
        "per_million_characters"
    );
    assert_eq!(
        created_json["data"]["targets"].as_array().map(Vec::len),
        Some(2)
    );

    // 3. GET /api/v1/models/{route_id}/target-statuses returns live worker fields
    let status_resp = app
        .clone()
        .oneshot(Request::get("/api/v1/models/tts-http/target-statuses").body(Body::empty())?)
        .await?;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(status_resp.into_body(), usize::MAX).await?)?;
    let statuses = status_json["data"]["items"]
        .as_array()
        .expect("statuses array");
    assert_eq!(statuses.len(), 2);
    let worker_status = statuses
        .iter()
        .find(|s| s["backend_kind"] == "worker")
        .expect("worker status");
    assert_eq!(worker_status["worker_id"], worker_id);
    assert_eq!(worker_status["engine_id"], "audiocpp");
    assert_eq!(worker_status["model"], "kokoro");
    assert_eq!(worker_status["worker_online"], true);
    assert_eq!(worker_status["model_ready"], true);
    assert_eq!(worker_status["active_queue_depth"], 3);

    // 4. POST /api/v1/models/actions/bind & /unbind for worker target
    let bind_resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/actions/bind")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "backend_kind": "worker",
                    "worker_id": worker_id,
                    "engine_id": "audiocpp",
                    "model": "kokoro",
                    "max_queue_wait_ms": 1500
                }))?))?,
        )
        .await?;
    assert_eq!(bind_resp.status(), StatusCode::OK);
    let unbind_resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models/actions/unbind")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "backend_kind": "worker",
                    "route_id": "kokoro",
                    "worker_id": worker_id,
                    "engine_id": "audiocpp",
                    "model": "kokoro"
                }))?))?,
        )
        .await?;
    assert_eq!(unbind_resp.status(), StatusCode::OK);

    // 5. Generation enablement is not a Route deletion reference
    let img_create = app
        .clone()
        .oneshot(
            Request::post("/api/v1/models")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&serde_json::json!({
                    "model_id": "img-http-bound",
                    "purpose": "image_generation",
                    "targets": [{
                        "backend_kind": "provider",
                        "provider_id": provider.id,
                        "model": "cloud-img"
                    }]
                }))?))?,
        )
        .await?;
    assert_eq!(img_create.status(), StatusCode::OK);
    gateway
        .admin()
        .update_media_generation_config(stravia_core::media_generation::MediaGenerationConfig {
            image: stravia_core::media_generation::ImageGenerationConfig { enabled: true },
            speech: Default::default(),
        })
        .await?;
    let delete = app
        .clone()
        .oneshot(Request::delete("/api/v1/models/img-http-bound").body(Body::empty())?)
        .await?;
    assert_eq!(delete.status(), StatusCode::NO_CONTENT);

    drop(client_stream);
    serve_handle.abort();
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn provider_actions_do_not_shadow_connection_ids() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ids = [
        "configuration-preview",
        "publish-bindings",
        "oauth",
        "actions",
        "presets",
        "image-capability-drifts",
    ];
    let mut provider = model_allowance_provider(&memory_gateway(dir.path()).await?, "seed").await?;
    provider.auth_mode = "apikey".into();
    let records = ids
        .iter()
        .map(|id| Provider {
            id: (*id).into(),
            name: (*id).into(),
            ..provider.clone()
        })
        .collect();
    let gw = Gateway::from_storage(
        GatewayConfig {
            data_dir: dir.path().into(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(records, vec![], vec![])),
    )
    .await?;
    let app = create_unprotected_router(gw);
    for id in ids {
        let path = format!("/api/v1/providers/{id}");
        if id == "actions" {
            let response = app
                .clone()
                .oneshot(
                    Request::patch(format!("{path}/oauth"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"session_id":"missing","input":{"name":"changed"}}"#,
                        ))?,
                )
                .await?;
            assert_eq!(response.status(), 200);
            let saved: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
            assert_eq!(saved["data"]["provider_id"], id);
            assert_eq!(saved["data"]["commit_state"], "partial");
        }
        for (method, body, expected) in [
            ("GET", "", 200),
            ("PATCH", r#"{"is_enabled":false}"#, 200),
            ("DELETE", "", 204),
            ("GET", "", 404),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("content-type", "application/json")
                        .body(Body::from(body))?,
                )
                .await?;
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024 * 1024).await?;
            assert_eq!(
                status,
                expected,
                "{method} {id}: {}",
                String::from_utf8_lossy(&body)
            );
            if expected == 200 {
                let value: serde_json::Value = serde_json::from_slice(&body)?;
                assert_eq!(value["data"]["id"], id);
                if method == "PATCH" {
                    assert_eq!(value["data"]["is_enabled"], false);
                }
            }
            if expected == 204 {
                assert!(body.is_empty());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn provider_inputs_reject_unrecognized_keys() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = create_unprotected_router(memory_gateway(dir.path()).await?);
    for (method, path, body) in [
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":"","extra":1}}"#,
        ),
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":""},"extra":1}"#,
        ),
        (
            "POST",
            "providers",
            r#"{"source":{"type":"custom","vendor":"custom","channel":"default","base_url":"https://fixture.invalid"},"credential":{"type":"none","extra":1}}"#,
        ),
        ("PATCH", "providers/id", r#"{"extra":1}"#),
        (
            "PATCH",
            "providers/id/oauth",
            r#"{"session_id":"x","input":{},"extra":1}"#,
        ),
        ("POST", "providers/id/test", "null"),
        ("POST", "providers/id/test", r#"{"extra":1}"#),
        (
            "POST",
            "oauth/sessions/x/complete",
            r#"{"input":{"type":"manual","value":"x","extra":1}}"#,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/v1/{path}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), 422, "{path}");
        let failure: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(failure["code"], "HTTP_422");
        assert_eq!(failure["commit_state"], "none");
        assert_eq!(failure["retryable"], false);
    }
    Ok(())
}

#[tokio::test]
async fn provider_oauth_patch_reports_saved_configuration_when_session_is_missing()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let gw = memory_gateway(dir.path()).await?;
    let saved = model_allowance_provider(&gw, "before").await?;
    let app = create_unprotected_router(gw);
    let path = format!("/api/v1/providers/{}", saved.id);
    let response = app
        .clone()
        .oneshot(
            Request::patch(format!("{path}/oauth"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"session_id":"missing","input":{"name":"after"}}"#,
                ))?,
        )
        .await?;
    let status = response.status();
    let value: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
    assert_eq!(status, 200, "{value}");
    assert_eq!(value["data"]["commit_state"], "partial");
    assert_eq!(value["data"]["session_id"], "missing");
    assert_eq!(value["data"]["provider_id"], saved.id);
    let response = app.oneshot(Request::get(path).body(Body::empty())?).await?;
    let fetched: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
    assert_eq!(fetched["data"]["name"], "after");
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
