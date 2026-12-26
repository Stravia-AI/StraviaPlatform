use super::*;

#[tokio::test]
async fn worker_component_permission_matches_concrete_route_and_read_preflight()
-> anyhow::Result<()> {
    struct Policy(String);
    #[async_trait]
    impl AdminAuthorizer for Policy {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            r: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            let allowed = match r.kind {
                "worker" => action == AdminAction::Read && r.id == Some(self.0.as_str()),
                "http_route" if r.id.is_some_and(|p| p.contains("/components/")) => {
                    action == AdminAction::Read
                        && r.id
                            == Some(
                                format!("/workers/{}/components/engine-audio/preflight", self.0)
                                    .as_str(),
                            )
                }
                _ => true,
            };
            if allowed {
                Ok(())
            } else {
                Err(AuthorizationDenied::forbidden("forbidden", "Read only"))
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gw, _, native) = http_fixture(dir.path(), None).await?;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
    let id = bound_worker(&gw, "reader").await?.worker.id;
    let mut state =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    state.authorizer = Arc::new(Policy(id.clone()));
    let app = create_router(
        gw,
        state,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let (_, catalog) = send_json(&app, &cli, "GET", "/api/v1/cli/v2/catalog", None).await?;
    let visible = |op: &str| {
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["operation_id"] == op)
    };
    assert!(visible("worker_component_preflight") && visible("worker_events"));
    assert!(visible("worker_model_probe_local") && visible("worker_model_card"));
    assert!(!visible("worker_download_enqueue") && !visible("worker_storage_gc"));
    for token in [&native, &cli] {
        let (status, error) = send_json(
            &app,
            token,
            "POST",
            &format!("/api/v1/workers/{id}/models/probe-local"),
            Some(serde_json::json!({"path":"/mnt","engine_id":"audio.cpp"})),
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["commit_state"], "none");
        for path in [
            format!("/api/v1/workers/{id}/storage/gc"),
            "/api/v1/workers/other/models/probe-local".into(),
        ] {
            let body = if path.ends_with("/gc") {
                serde_json::json!({})
            } else {
                serde_json::json!({"path":"/mnt","engine_id":"audio.cpp"})
            };
            let (status, _) = send_json(&app, token, "POST", &path, Some(body)).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    assert!(!visible("worker_component_install") && !visible("worker_hub_credentials_get"));
    for token in [&native, &cli] {
        let base = format!("/api/v1/workers/{id}/components");
        let (status, error) = send_json(
            &app,
            token,
            "POST",
            &format!("{base}/engine-audio/preflight"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "worker_offline");
        for (method, path) in [
            ("POST", format!("{base}/engine-llama/preflight")),
            ("POST", format!("{base}/engine-audio/install")),
            ("GET", "/api/v1/workers/events".into()),
            ("GET", "/api/v1/workers/events?worker_id=other".into()),
            ("GET", "/api/v1/workers/other/components".into()),
            ("GET", "/api/v1/workers/hub-credentials".into()),
            (
                "DELETE",
                "/api/v1/workers/hub-credentials/huggingface".into(),
            ),
        ] {
            assert_eq!(
                send_json(&app, token, method, &path, None).await?.0,
                StatusCode::FORBIDDEN,
                "{path}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn http_ce_components_preflight_install_uninstall_and_degraded_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let upstream = Arc::new(StubUpstreamSource::sample());
    let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream.clone()).await?;
    let (worker_id, mut client_stream) =
        enroll_and_connect_mock_worker(&gw, "comp-w1", true).await?;

    // 1. CE exposes both upstream engines, not signed application components.
    let (status, body) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/components"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let comps = body["data"]["components"].as_array().unwrap();
    assert_eq!(comps[0]["component_id"], "engine-audio");
    let llama = comps
        .iter()
        .find(|c| c["component_id"] == "engine-llama")
        .unwrap();
    assert_eq!(llama["engine_id"], "llama.cpp");
    assert_eq!(llama["installed"], false);
    assert_eq!(llama["latest_version"], "b13368");
    let variants = llama["available_variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(variants[0]["variant"], "cpu");
    assert_eq!(variants[0]["download_available"], true);
    assert!(variants[0]["size_bytes"].as_u64().unwrap() > 0);
    assert!(!comps.iter().any(|c| c["component_id"] == "iris-bundle"));
    assert_eq!(comps[0]["installed"], true);
    assert_eq!(comps[0]["latest_version"], "v0.9.8");
    assert_eq!(body["data"]["upstream_degraded"], false);

    // 2. Requesting iris-bundle in CE returns 404
    let (status, _) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/components/iris-bundle/preflight"),
        Some(serde_json::json!({})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 3. Preflight round-trip
    let responder = tokio::spawn(async move {
        while let Ok(Some(ControlFrame::Text(txt))) = client_stream.source.recv().await {
            let msg: PlatformToWorkerMessage = serde_json::from_str(&txt).unwrap();
            match msg {
                PlatformToWorkerMessage::ComponentPreflight(req) => {
                    let resp = WorkerToPlatformMessage::ComponentPreflightResult(Box::new(
                        stravia_worker_contract::ComponentPreflightResult {
                            request_id: req.request_id,
                            component_id: req.component_id,
                            passed: true,
                            os: "linux".to_owned(),
                            arch: "x86_64".to_owned(),
                            available_disk_bytes: 100_000_000_000,
                            detected_backends: vec![AcceleratorBackend::Cuda],
                            recommended_variant: Some("cuda".to_owned()),
                            checks: vec![stravia_worker_contract::PreflightCheck {
                                code: "cuda_driver".to_owned(),
                                severity: stravia_worker_contract::PreflightSeverity::Ok,
                                message: "CUDA 12 ready".to_owned(),
                                remediation: None,
                            }],
                        },
                    ));
                    let _ = client_stream
                        .sink
                        .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                        .await;
                }
                PlatformToWorkerMessage::ComponentInstall(inst) => {
                    assert_eq!(inst.component_id.as_str(), "engine-audio");
                    assert_eq!(inst.variant.as_deref(), Some("cuda"));
                    match inst.source {
                        stravia_worker_contract::ComponentInstallSource::UpstreamRelease {
                            companion,
                            ..
                        } => {
                            assert!(
                                companion.is_some(),
                                "CUDA variant must include cudart companion"
                            );
                        }
                        other => panic!("unexpected install source: {other:?}"),
                    }
                }
                PlatformToWorkerMessage::ComponentUninstall(uninst) => {
                    assert_eq!(uninst.component_id.as_str(), "engine-audio");
                    break;
                }
                _ => {}
            }
        }
    });

    let (status, pf_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/components/engine-audio/preflight"),
        Some(serde_json::json!({ "variant": "cuda" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pf_body["data"]["passed"], true);
    assert_eq!(pf_body["data"]["recommended_variant"], "cuda");

    let token = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
    // 4. Install returns 202 Accepted
    let (status, inst_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/components/engine-audio/install"),
        Some(serde_json::json!({ "variant": "cuda", "drain_mode": "graceful" })),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(inst_body["data"]["component_id"], "engine-audio");

    // 5. Uninstall returns 202 Accepted when unblocked
    let (status, removed) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("/api/v1/workers/{worker_id}/components/engine-audio"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);

    assert_eq!(removed["data"]["worker_id"], worker_id);
    assert!(removed["data"]["job_id"].is_string());
    assert_ne!(removed["data"]["job_id"], inst_body["data"]["job_id"]);
    // 6. Graceful degradation when GitHub is unreachable
    upstream
        .fail_upstream
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, failure) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/components/engine-audio/install"),
        Some(serde_json::json!({"variant":"cpu"})),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failure["code"], "upstream_unavailable");
    assert_eq!(failure["commit_state"], "none");
    assert!(!failure.to_string().contains("simulated GitHub outage"));
    let (status, deg_body) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/components"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deg_body["data"]["upstream_degraded"], true);
    assert_eq!(deg_body["data"]["upstream_error"], failure["message"]);
    assert!(!deg_body.to_string().contains("simulated GitHub outage"));
    assert_eq!(
        deg_body["data"]["components"][0]["component_id"],
        "engine-audio"
    );

    assert_eq!(
        deg_body["data"]["components"][1]["latest_version"],
        "b13368"
    );
    tokio::time::timeout(Duration::from_secs(2), responder).await??;
    Ok(())
}

#[tokio::test]
async fn http_llama_requires_negotiated_worker_support() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) =
        http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
    let (status, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({"name": "audio-only"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["data"]["worker"]["id"].as_str().unwrap();
    let enrollment = created["data"]["enrollment_token"]["token"]
        .as_str()
        .unwrap();
    let (_stream, _handle) = enroll_and_connect(&gw, enrollment, "old-node").await?;
    let components = format!("/api/v1/workers/{id}/components");
    let (status, list) = send_json(&app, &token, "GET", &components, None).await?;
    assert_eq!(status, StatusCode::OK);
    let list = list["data"]["components"].as_array().unwrap();
    let llama = list
        .iter()
        .find(|c| c["component_id"] == "engine-llama")
        .unwrap();
    assert_eq!(llama["available_variants"], serde_json::json!([]));
    let (status, err) = send_json(
        &app,
        &token,
        "POST",
        &format!("{components}/engine-llama/install"),
        Some(serde_json::json!({})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["code"], "worker_feature_unavailable");
    Ok(())
}

#[tokio::test]
async fn http_llama_install_requires_certified_build_and_preflight() -> anyhow::Result<()> {
    use stravia_worker_contract::llama_builds::LLAMA_ASSETS;
    use stravia_worker_contract::{ComponentInstallSource, ComponentPreflightResult};

    let dir = tempfile::tempdir()?;
    let (gw, app, token) =
        http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
    let (id, mut peer) = enroll_and_connect_mock_worker(&gw, "llama-install", true).await?;
    let component = format!("/api/v1/workers/{id}/components/engine-llama");
    let install = format!("{component}/install");
    let asset = LLAMA_ASSETS
        .iter()
        .find(|a| a.name == "llama-b13368-bin-ubuntu-x64.tar.gz")
        .unwrap();
    let offline = serde_json::json!({"kind":"local_offline_path", "path":"/mnt/runtime.tar.gz"});
    for body in [
        serde_json::json!({"version":"latest"}),
        serde_json::json!({"variant":"cuda"}),
        serde_json::json!({"version":"b12345", "source":offline}),
        serde_json::json!({"source":{"kind":"local_offline_path", "path":"/mnt/runtime.tar.gz", "expected_sha256":"bad"}}),
        serde_json::json!({"source":{"kind":"upstream_release", "download_urls":["https://example.invalid/lib.tar.gz"], "expected_sha256":"bad"}}),
        serde_json::json!({"source":{"kind":"upstream_release", "expected_sha256":asset.sha256, "companion":{"expected_sha256":"bad"}}}),
    ] {
        let (status, _) = send_json(&app, &token, "POST", &install, Some(body)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let responder = tokio::spawn(async move {
        let mut probes = 0;
        let mut installs = 0;
        while let Some(ControlFrame::Text(txt)) = peer.source.recv().await? {
            match serde_json::from_str::<PlatformToWorkerMessage>(&txt)? {
                PlatformToWorkerMessage::ComponentPreflight(req) => {
                    assert_eq!(req.component_id.as_str(), "engine-llama");
                    assert_eq!(req.variant.as_deref(), Some("cpu"));
                    assert_eq!(req.version.as_deref(), Some("b13368"));
                    assert!(req.required_disk_bytes.unwrap() >= 2 * asset.size_bytes);
                    probes += 1;
                    let report = WorkerToPlatformMessage::ComponentPreflightResult(Box::new(
                        ComponentPreflightResult {
                            request_id: req.request_id,
                            component_id: req.component_id,
                            passed: probes != 2,
                            os: "linux".into(),
                            arch: "x86_64".into(),
                            available_disk_bytes: if probes == 2 { 0 } else { 1 << 40 },
                            detected_backends: vec![AcceleratorBackend::Cpu],
                            recommended_variant: Some("cpu".into()),
                            checks: Vec::new(),
                        },
                    ));
                    peer.sink
                        .send(ControlFrame::Text(serde_json::to_string(&report)?))
                        .await?;
                }
                PlatformToWorkerMessage::ComponentInstall(req) => {
                    assert_eq!(req.component_id.as_str(), "engine-llama");
                    assert_eq!(req.version, "b13368");
                    match req.source {
                        ComponentInstallSource::UpstreamRelease {
                            download_urls,
                            expected_sha256,
                            companion,
                            ..
                        } => {
                            assert_eq!(expected_sha256, asset.sha256);
                            assert_eq!(
                                download_urls,
                                [format!(
                                    "https://github.com/ggml-org/llama.cpp/releases/download/b13368/{}",
                                    asset.name
                                )]
                            );
                            assert!(companion.is_none());
                        }
                        ComponentInstallSource::LocalOfflinePath {
                            expected_sha256, ..
                        } => {
                            assert_eq!(installs, 1);
                            assert_eq!(expected_sha256.as_deref(), Some(asset.sha256));
                            return Ok::<_, anyhow::Error>(());
                        }
                        other => anyhow::bail!("unexpected source: {other:?}"),
                    }
                    installs += 1;
                }
                _ => {}
            }
        }
        anyhow::bail!("missing llama.cpp installation")
    });
    let (status, _) = send_json(
        &app,
        &token,
        "POST",
        &format!("{component}/preflight"),
        Some(serde_json::json!({"required_disk_bytes":1})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) =
        send_json(&app, &token, "POST", &install, Some(serde_json::json!({}))).await?;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    for body in [
        serde_json::json!({"version":"v1.2.0"}),
        serde_json::json!({"source":offline}),
    ] {
        let (status, accepted) = send_json(&app, &token, "POST", &install, Some(body)).await?;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(accepted["data"]["version"], "b13368");
        assert_eq!(accepted["data"]["variant"], "cpu");
    }
    tokio::time::timeout(Duration::from_secs(2), responder).await???;
    Ok(())
}
