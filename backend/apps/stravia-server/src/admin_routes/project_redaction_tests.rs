use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use stravia_admin::identity::AdminAuth;
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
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
        serde_json::from_slice(&bytes)?
    };
    Ok((status, json))
}

#[tokio::test]
async fn project_reversible_redaction_overrides_custom_rules_and_dry_run_test_http_end_to_end() {
    let (_dir, _gw, app, token) = sqlite_app_fixture().await.unwrap();

    // Create two projects via HTTP.
    let (status, proj_a_resp) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Alpha" })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let proj_a_id = proj_a_resp["data"]["id"].as_str().unwrap().to_owned();

    let (status, proj_b_resp) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/projects",
        Some(json!({ "name": "Beta" })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let proj_b_id = proj_b_resp["data"]["id"].as_str().unwrap().to_owned();

    // Global custom rules: one enabled, one disabled.
    let (status, g_enabled_resp) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/reversible-redaction/custom-rules",
        Some(json!({
            "name": "Global Enabled",
            "enabled": true,
            "spec": { "mode": "simple", "text": "GLOBAL_ENABLED_SECRET" }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let g_enabled_id = g_enabled_resp["data"]["id"].as_str().unwrap().to_owned();

    let (status, g_disabled_resp) = send_json(
        &app,
        &token,
        Method::POST,
        "/api/v1/reversible-redaction/custom-rules",
        Some(json!({
            "name": "Global Disabled",
            "enabled": false,
            "spec": { "mode": "simple", "text": "GLOBAL_DISABLED_SECRET" }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let g_disabled_id = g_disabled_resp["data"]["id"].as_str().unwrap().to_owned();

    // Project A private custom rule.
    let (status, p_a_rule_resp) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/projects/{proj_a_id}/redaction/custom-rules"),
        Some(json!({
            "name": "Alpha Private",
            "enabled": true,
            "spec": { "mode": "simple", "text": "ALPHA_PRIVATE_SECRET" }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let p_a_rule_id = p_a_rule_resp["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        p_a_rule_resp["data"]["project_id"].as_str(),
        Some(proj_a_id.as_str())
    );

    // Global list excludes Project A's rule; Project B list excludes Project A's rule.
    let (status, global_list) = send_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/reversible-redaction/custom-rules",
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(
        global_list["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["id"].as_str() != Some(p_a_rule_id.as_str()))
    );

    let (status, proj_b_list) = send_json(
        &app,
        &token,
        Method::GET,
        &format!("/api/v1/projects/{proj_b_id}/redaction/custom-rules"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(proj_b_list["data"].as_array().unwrap().is_empty());

    // Cross-project edit/delete returns 404.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{proj_b_id}/redaction/custom-rules/{p_a_rule_id}"),
        Some(json!({
            "name": "Tamper",
            "enabled": true,
            "spec": { "mode": "simple", "text": "X" }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{proj_b_id}/redaction/custom-rules/{p_a_rule_id}"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Override Project A: enable redaction, disable built-in `github-pat`,
    // disable `g_enabled_id`, enable `g_disabled_id`.
    let (status, override_resp) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{proj_a_id}/features/reversible-redaction"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "disabled_builtin_rules": ["github-pat"],
                "global_custom_rule_overrides": {
                    g_enabled_id.clone(): false,
                    g_disabled_id.clone(): true
                }
            }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        override_resp["data"]["reversible_redaction"]["mode"],
        "override"
    );
    assert_eq!(
        override_resp["data"]["reversible_redaction"]["effective"]["enabled"],
        true
    );

    // Reject unknown built-in rule with 400.
    let (status, _) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{proj_a_id}/features/reversible-redaction"),
        Some(json!({
            "mode": "override",
            "config": {
                "enabled": true,
                "disabled_builtin_rules": ["no-such-builtin-rule"],
                "global_custom_rule_overrides": {}
            }
        })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Dry-run test on Project A:
    // - `ALPHA_PRIVATE_SECRET` matches `p_a_rule_id`
    // - `GLOBAL_DISABLED_SECRET` matches `g_disabled_id` (forced ON in Project A)
    // - `GLOBAL_ENABLED_SECRET` does NOT match (forced OFF in Project A)
    // - GitHub PAT does NOT match (`github-pat` disabled in Project A)
    let sample = "ghp_1234567890abcdef1234567890abcdef1234 GLOBAL_ENABLED_SECRET GLOBAL_DISABLED_SECRET ALPHA_PRIVATE_SECRET";
    let (status, test_a) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/projects/{proj_a_id}/redaction/test"),
        Some(json!({ "text": sample })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let matched_a: Vec<&str> = test_a["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["rule_id"].as_str().unwrap())
        .collect();
    assert!(matched_a.contains(&p_a_rule_id.as_str()));
    assert!(matched_a.contains(&g_disabled_id.as_str()));
    assert!(!matched_a.contains(&g_enabled_id.as_str()));
    assert!(!matched_a.contains(&"github-pat"));

    // Dry-run test on Project B (inherit):
    // - `GLOBAL_ENABLED_SECRET` matches
    // - `github-pat` matches
    // - `GLOBAL_DISABLED_SECRET` and `ALPHA_PRIVATE_SECRET` do NOT match
    let (status, test_b) = send_json(
        &app,
        &token,
        Method::POST,
        &format!("/api/v1/projects/{proj_b_id}/redaction/test"),
        Some(json!({ "text": sample })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    let matched_b: Vec<&str> = test_b["data"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["rule_id"].as_str().unwrap())
        .collect();
    assert!(matched_b.contains(&g_enabled_id.as_str()));
    assert!(matched_b.contains(&"github-pat"));
    assert!(!matched_b.contains(&g_disabled_id.as_str()));
    assert!(!matched_b.contains(&p_a_rule_id.as_str()));

    let rules = format!("/api/v1/projects/{proj_a_id}/redaction/custom-rules");
    let payload =
        json!({"name":"Temporary", "spec":{"mode":"simple","text":"ALPHA_TEMPORARY_SECRET"}});
    let (status, created) = send_json(&app, &token, Method::POST, &rules, Some(payload.clone()))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    let item = format!(
        "{rules}/{}",
        created
            .pointer("/data/id")
            .and_then(serde_json::Value::as_str)
            .unwrap()
    );
    let mut update = payload;
    *update.get_mut("name").unwrap() = json!("Updated");
    let (status, updated) = send_json(&app, &token, Method::PUT, &item, Some(update))
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated.pointer("/data/name"), Some(&json!("Updated")));
    let (status, _) = send_json(&app, &token, Method::DELETE, &item, None)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    let (_, invalid) = send_json(
        &app,
        &token,
        Method::POST,
        &rules,
        Some(json!({"name":"", "spec":{"mode":"simple","text":"not-returned"}})),
    )
    .await
    .unwrap();
    assert_eq!(
        invalid.get("params"),
        Some(&json!({"field":"name","reason":"required"}))
    );
    assert!(!invalid.to_string().contains("not-returned"));

    // Restore Project A to inherit mode.
    let (status, inherit_resp) = send_json(
        &app,
        &token,
        Method::PUT,
        &format!("/api/v1/projects/{proj_a_id}/features/reversible-redaction"),
        Some(json!({ "mode": "inherit" })),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        inherit_resp["data"]["reversible_redaction"]["mode"],
        "inherit"
    );

    // Deleting Project A cascades and deletes its custom rules, while global rules remain intact.
    let (status, _) = send_json(
        &app,
        &token,
        Method::DELETE,
        &format!("/api/v1/projects/{proj_a_id}"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);

    let (status, global_after) = send_json(
        &app,
        &token,
        Method::GET,
        "/api/v1/reversible-redaction/custom-rules",
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(global_after["data"].as_array().unwrap().len(), 2);
}
