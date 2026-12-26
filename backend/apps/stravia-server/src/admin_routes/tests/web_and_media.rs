use super::*;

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
async fn audio_prompt_survives_save_reload_and_resubmit() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = create_unprotected_router(
        Gateway::new(GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        })
        .await?,
    );
    let prompt = "Key: transcribe verbatim and preserve technical details. See https://docs.example.test/terms#audio";
    let mut draft = serde_json::json!({"enabled":false,"default_prompt":prompt});
    for language in ["en", "zh"] {
        let read = app
            .clone()
            .oneshot(Request::get("/api/v1/media-understanding").body(Body::empty())?)
            .await?;
        assert_eq!(read.status(), StatusCode::OK);
        let snapshot: serde_json::Value =
            serde_json::from_slice(&to_bytes(read.into_body(), usize::MAX).await?)?;
        let audio = &snapshot["data"]["audio"];
        if language == "zh" {
            assert_eq!(audio["default_prompt"], prompt);
            draft["default_prompt"] = audio["default_prompt"].clone();
        }
        draft["revision"] = audio["revision"].clone();
        draft["default_language"] = language.into();
        let response = app
            .clone()
            .oneshot(
                Request::put("/api/v1/media-understanding/audio")
                    .header("content-type", "application/json")
                    .body(Body::from(draft.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let saved: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(saved["data"]["audio"]["default_prompt"], prompt);
    }
    Ok(())
}

#[tokio::test]
async fn public_proxy_can_round_trip_with_credentials() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let app = create_unprotected_router(
        Gateway::new(GatewayConfig {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        })
        .await?,
    );
    let mut revision = 0;
    // Core 禁止代理路径；双斜杠仅在公开 URL 投影边界测试。
    let public = "http://sk-test-proxy1.internal:8888/";
    for (url, keep) in [
        (
            "http://test:placeholder@sk-test-proxy1.internal:8888",
            false,
        ),
        (public, true),
    ] {
        let body = serde_json::json!({"revision":revision,"setting":{"key":"outbound_proxy","value":{"proxies":[{"id":"p1","name":"Edge","url":url,"keep_credentials":keep}]}}});
        let response = app
            .clone()
            .oneshot(
                Request::put("/api/v1/settings/outbound_proxy")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let result: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        revision = result["data"]["revision"].as_u64().unwrap();
        let proxy = &result["data"]["setting"]["value"]["proxies"][0];
        assert_eq!(proxy["url"], public);
        assert_eq!(proxy["has_credentials"], true);
    }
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
