use super::*;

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
