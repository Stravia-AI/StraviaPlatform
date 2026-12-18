use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use super::create_router;
use crate::Gateway;
use crate::agent::upload_grant::UploadGrantIssuer;
use crate::config::GatewayConfig;

const CLIENT_ADDRESS: &str = r#"{"client_base_url":"https://client.example/prefix"}"#;

async fn create_key(gateway: &Gateway, injection: bool) -> crate::db::models::ApiKeyWithBindings {
    if injection {
        gateway
            .admin()
            .set_setting("artifact_settings", CLIENT_ADDRESS)
            .await
            .unwrap();
    }
    gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            name: "Upload grant owner".into(),
            transparent_injection_enabled: injection,
            ..Default::default()
        })
        .await
        .expect("API key")
}

async fn json_body(response: axum::response::Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
}

async fn upload(router: &axum::Router, credential: &str, content: &'static str) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::post("/v1/artifacts")
                .header("authorization", format!("Bearer {credential}"))
                .header("content-type", "text/plain")
                .body(Body::from(content))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    json_body(response).await
}

#[tokio::test]
async fn upload_grant_is_multifile_fixed_lifetime_and_upload_only() {
    let directory = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let key = create_key(&gateway, true).await;
    let now = Arc::new(AtomicI64::new(1_800_000_000_000));
    let clock = Arc::clone(&now);
    gateway.upload_grants = Arc::new(UploadGrantIssuer::with_clock(
        &[42; 32],
        Arc::new(move || clock.load(Ordering::SeqCst)),
    ));
    let principal = stravia_runtime_contract::Principal::new(&key.id);
    let grant = gateway.upload_grants.issue(&principal).unwrap();
    let router = create_router(gateway.clone());

    let first = upload(&router, &grant.key, "first file").await;
    now.fetch_add(14 * 60 * 1000, Ordering::SeqCst);
    let second = upload(&router, &grant.key, "second file").await;
    assert_ne!(first["path"], second["path"]);
    assert!(first.get("id").is_none());
    assert!(first.get("reference").is_none());
    assert!(
        first["path"]
            .as_str()
            .is_some_and(|path| path.starts_with("stravia://artifacts/"))
    );
    let store = gateway.artifact_store().unwrap();
    let id = stravia_runtime_contract::artifact::ArtifactId::from_reference(
        first["path"].as_str().unwrap(),
    )
    .unwrap();
    let (_, bytes) = store
        .read_bytes(&principal, &id, std::time::Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), b"first file");

    let models = router
        .clone()
        .oneshot(
            Request::get("/v1/models")
                .header("authorization", format!("Bearer {}", grant.key))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(models.status(), StatusCode::UNAUTHORIZED);

    now.fetch_add(60 * 1000, Ordering::SeqCst);
    let expired = router
        .oneshot(
            Request::post("/v1/artifacts")
                .header("authorization", format!("Bearer {}", grant.key))
                .header("content-type", "text/plain")
                .body(Body::from("x"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);
    gateway.shutdown().await;
}

#[tokio::test]
async fn issued_upload_grant_survives_restart_but_not_owner_revocation() {
    let directory = tempfile::tempdir().unwrap();
    let config = GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = Gateway::new(config.clone()).await.unwrap();
    let key = create_key(&gateway, true).await;
    let principal = stravia_runtime_contract::Principal::new(&key.id);
    let grant = gateway.upload_grants.issue(&principal).unwrap();
    gateway.shutdown().await;
    drop(gateway);

    let gateway = Gateway::new(config).await.unwrap();
    let router = create_router(gateway.clone());
    upload(&router, &grant.key, "after restart").await;
    let admin = gateway.admin();
    let denied = async |status: StatusCode| {
        let response = router
            .clone()
            .oneshot(
                Request::post("/v1/artifacts")
                    .header("authorization", format!("Bearer {}", grant.key))
                    .header("content-type", "text/plain")
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert!(!json_body(response).await.to_string().contains(&grant.key));
    };
    admin
        .set_setting("artifact_settings", r#"{"client_base_url":""}"#)
        .await
        .unwrap();
    denied(StatusCode::FORBIDDEN).await;
    admin
        .set_setting("artifact_settings", CLIENT_ADDRESS)
        .await
        .unwrap();
    for (injection, enabled) in [(false, true), (true, false)] {
        admin
            .update_api_key(
                &key.id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(injection),
                    is_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        denied(StatusCode::FORBIDDEN).await;
        if enabled {
            upload(&router, &key.token, "direct upload").await;
        }
    }
    admin.delete_api_key(&key.id).await.unwrap();
    denied(StatusCode::UNAUTHORIZED).await;
    gateway.shutdown().await;
}

#[tokio::test]
async fn signed_download_reads_the_completed_file_without_an_api_key() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let key = create_key(&gateway, false).await;
    let router = create_router(gateway.clone());
    let completed = upload(&router, &key.token, "complete file bytes").await;
    assert!(completed.get("id").is_none());
    assert!(completed.get("reference").is_none());
    let path = completed["path"].as_str().unwrap();
    assert!(path.starts_with("stravia://artifacts/"));
    let id = stravia_runtime_contract::artifact::ArtifactId::from_reference(path).unwrap();
    let store = gateway.artifact_store().unwrap();
    let principal = stravia_runtime_contract::Principal::new(&key.id);
    let settings = stravia_runtime_contract::artifact::ArtifactSettings {
        client_base_url: "https://client.example:8443/deployment".into(),
        ..Default::default()
    };
    let grant = store
        .download(
            &principal,
            &id,
            std::time::Duration::from_secs(60),
            &settings,
        )
        .await
        .unwrap();
    assert!(
        grant
            .url
            .starts_with("https://client.example:8443/deployment/v1/artifacts/downloads/")
    );
    let path = grant
        .url
        .strip_prefix("https://client.example:8443/deployment")
        .unwrap();
    let response = router
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "attacker.invalid")
                .header("x-forwarded-host", "attacker.invalid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/plain");
    assert_eq!(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .as_ref(),
        b"complete file bytes"
    );

    let denied = store
        .download(
            &stravia_runtime_contract::Principal::new("another-principal"),
            &id,
            std::time::Duration::from_secs(60),
            &settings,
        )
        .await;
    assert!(matches!(
        denied,
        Err(stravia_runtime_contract::artifact::ArtifactError::Forbidden
            | stravia_runtime_contract::artifact::ArtifactError::NotFound)
    ));
    let tampered = router
        .oneshot(
            Request::get(format!("{path}tampered"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!tampered.status().is_success());
    gateway.shutdown().await;
}
