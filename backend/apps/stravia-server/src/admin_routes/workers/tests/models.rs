use super::*;

#[tokio::test]
async fn model_hub_failure_is_safe_and_strict_before_dispatch() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let upstream = StubUpstreamSource::sample();
    upstream
        .fail_upstream
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (gw, app, token) = http_fixture_with_upstream(dir.path(), Arc::new(upstream)).await?;
    let id = bound_worker(&gw, "reader").await?.worker.id;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
    for auth in [&token, &cli] {
        let (status, failure) = send_json(
            &app,
            auth,
            "POST",
            &format!("/api/v1/workers/{id}/models/hub-resolve"),
            Some(serde_json::json!({"engine_id":"audio.cpp","repo_id":"org/model"})),
        )
        .await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{failure}");
        assert_eq!(failure["code"], "upstream_unavailable");
        assert_eq!(failure["commit_state"], "none");
        assert_eq!(failure["message"], "Model repository is unavailable.");
        let mut input = gguf_download("audio.cpp");
        input["files"][0]["checksum"]["unexpected"] = serde_json::json!("private");
        let (status, error) = send_json(
            &app,
            auth,
            "POST",
            &format!("/api/v1/workers/{id}/model-downloads"),
            Some(input),
        )
        .await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!error.to_string().contains("private"));
    }
    Ok(())
}

#[tokio::test]
async fn http_discover_hub_resolve_and_sanitized_model_card() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let upstream = Arc::new(StubUpstreamSource::sample());
    let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream.clone()).await?;
    let (worker_id, _client_stream) = enroll_and_connect_mock_worker(&gw, "disc-w1", true).await?;

    // 1. Discover fetches & caches specs, returns 4-tier hardware fit
    let (status, disc) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/models/discover"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disc["data"]["source_degraded"], false);
    let items = disc["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let kokoro = items.iter().find(|i| i["family"] == "kokoro").unwrap();
    assert_eq!(kokoro["hardware_fit"]["tier"], "recommended");
    let whisper = items
        .iter()
        .find(|i| i["family"] == "whisper_large_v3")
        .unwrap();
    assert_eq!(whisper["hardware_fit"]["tier"], "insufficient_memory");
    assert_eq!(whisper["license_accepted"], false);

    // Filter by task=tts&streaming=true
    let (status, filtered) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/models/discover?task=tts&streaming=true"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["data"]["items"].as_array().unwrap().len(), 1);

    // 2. Hub resolve
    let (status, hub_res) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/hub-resolve"),
        Some(serde_json::json!({
            "engine_id": "audio.cpp",
            "query": "https://huggingface.co/audio-cpp/audio.cpp-gguf"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hub_res["data"]["repos"][0]["repo_id"],
        "audio-cpp/audio.cpp-gguf"
    );
    assert_eq!(
        hub_res["data"]["repos"][0]["variants"][0]["filename"],
        "kokoro-q8_0.gguf"
    );

    // 3. Sanitized Model Card strips XSS/raw HTML and blocks external images
    let (status, card) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/card"),
        Some(serde_json::json!({
            "engine_id": "audio.cpp",
            "repo_id": "audio-cpp/audio.cpp-gguf",
            "engine_family": "kokoro"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let md = card["data"]["sanitized_markdown"].as_str().unwrap();
    assert!(!md.contains("<script"));
    assert!(!md.contains("<img"));
    assert!(!md.contains("onerror"));
    assert!(!md.contains("javascript:"));
    assert!(!md.contains("https://evil.example/track.png"));
    assert!(md.contains("[External image blocked: tracker]"));
    assert!(md.contains("[ok](https://huggingface.co/audio-cpp/audio.cpp-gguf)"));
    assert!(md.contains("[docs](https://[REDACTED]@repo.invalid/path)"));
    assert!(md.contains("hf_hub_download") && !md.contains("private"));
    assert!(md.contains("[download]:\n  weights.gguf?[redacted]"));
    assert!(md.contains("[angle]:\n  <weights.gguf?[redacted]> \"title\""));
    assert!(md.contains("[same]: weights.gguf?[redacted]"));
    assert!(md.contains("Note: why?"));
    assert!(md.contains("[variant]:\n  (fp16)weights.gguf?[redacted]"));
    assert!(md.contains("[double]:\n  weights.gguf?[redacted] \"first\nsecond\""));
    assert!(md.contains("[single]:\n  weights.gguf?[redacted] 'first\nsecond'"));
    assert!(md.contains("[parens]:\n  weights.gguf?[redacted] (first\nsecond)"));
    assert!(md.contains("[next-title]:\n  weights.gguf?[redacted]\n  \"next line\""));
    assert!(md.contains("Note: \"why?\""));
    assert!(md.contains("[preview]: https://repo.invalid/file?[redacted]\n"));
    assert!(md.contains("[preview-next]:\n  https://repo.invalid/file?[redacted]\n"));
    assert!(!md.contains("[External image blocked: p]"));
    assert!(md.contains("See \"bad\" for details."));
    assert!(md.contains("See \"[External image blocked: pixel]\" for details."));
    assert!(md.contains(
        "[title]:\n  weights.gguf?[redacted] \"bad [External image blocked: badge] first\nsecond\""
    ));
    assert!(!md.contains("https://repo.invalid/p)") && !md.contains("https://repo.invalid/b)"));
    assert!(!md.contains("[encoded]:") && !md.contains("[next-encoded]:") && !md.contains("[x]:"));
    assert!(!card.to_string().contains("PRIVATE"));
    assert_eq!(card["data"]["blocked_external_images"], 3);
    assert!(card["data"]["stripped_html_tags"].as_u64().unwrap() >= 2);
    assert_eq!(card["data"]["default_voice"], "af_heart");

    // A cached audio family must not enrich the same repository in the text engine.
    let models = format!("/api/v1/workers/{worker_id}/models");
    let (status, card) = send_json(
        &app,
        &token,
        "POST",
        &format!("{models}/card"),
        Some(serde_json::json!({
            "engine_id":"llama.cpp", "repo_id":"audio-cpp/audio.cpp-gguf", "engine_family":"kokoro"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(card["data"]["tasks"], serde_json::json!([]));
    assert!(card["data"]["default_voice"].is_null());
    assert_eq!(card["data"]["hardware_fit"]["tier"], "engine_unavailable");
    let (status, hub) = send_json(
        &app,
        &token,
        "POST",
        &format!("{models}/hub-resolve"),
        Some(serde_json::json!({
            "engine_id":"llama.cpp", "repo_id":"audio-cpp/audio.cpp-gguf"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hub["data"]["repos"][0]["variants"][0]["hardware_fit"]["tier"],
        "engine_unavailable"
    );
    let (status, discover) = send_json(
        &app,
        &token,
        "GET",
        &format!("{models}/discover?engine=llama.cpp"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(discover["data"]["engine_id"], "llama.cpp");
    assert_eq!(discover["data"]["items"], serde_json::json!([]));
    assert_eq!(discover["data"]["source_degraded"], false);
    for (endpoint, body) in [
        ("probe-local", serde_json::json!({"path":"/mnt/x.gguf"})),
        ("hub-resolve", serde_json::json!({"query":"bge"})),
        (
            "import-local",
            serde_json::json!({"engine_id":"other", "worker_model_id":"x", "source_paths":["/mnt/x.gguf"]}),
        ),
    ] {
        let (status, _) = send_json(
            &app,
            &token,
            "POST",
            &format!("{models}/{endpoint}"),
            Some(body),
        )
        .await?;
        assert_eq!(
            status,
            if endpoint == "import-local" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            }
        );
    }

    Ok(())
}

#[tokio::test]
async fn http_model_ops_delete_blockers_check_update_local_import_and_gc() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let upstream = Arc::new(StubUpstreamSource::sample());
    let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream).await?;
    let (worker_id, mut client_stream) =
        enroll_and_connect_mock_worker(&gw, "ops-w1", true).await?;

    // 1. PUT rejects force_enabled with 400
    let (status, bad_body) = send_json(
        &app,
        &token,
        "PUT",
        &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
        Some(serde_json::json!({ "selection_policy": "force_enabled" })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_body["code"], "invalid_input");

    // 2. PUT accepts force_disabled + voice aliases defaults_json
    let (status, ok_body) = send_json(
        &app,
        &token,
        "PUT",
        &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
        Some(serde_json::json!({
            "selection_policy": "force_disabled",
            "display_name": "Kokoro Local",
            "defaults_json": {
                "default_voice": "af_heart",
                "voice_aliases": { "alloy": "af_heart" },
                "fallback_unknown_voice_to_default": true
            }
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ok_body["data"]["selection_policy"], "force_disabled");
    assert_eq!(ok_body["data"]["display_name"], "Kokoro Local");
    assert_eq!(
        ok_body["data"]["defaults_json"]["default_voice"],
        "af_heart"
    );

    // 3. Check-update deducts already-present local blob (`same-blob-hash`) -> only tokenizer.json (2048 bytes)
    let (status, upd_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0/check-update"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upd_body["data"]["has_update"], true);
    assert_eq!(upd_body["data"]["net_download_bytes"], 2048);
    assert_eq!(
        upd_body["data"]["changed_files"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        upd_body["data"]["changed_files"][0]["path"],
        "tokenizer.json"
    );

    // 4. DELETE blocked by a DISABLED route target -> 409 resource_in_use with blockers[]
    gw.storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: RouteId::from("tts-local"),
            display_name: Some("TTS Local".to_owned()),
            purpose: Some(RoutePurpose::AudioSpeech),
            default_thinking_level: None,
            billing: None,
            selection_strategy: "traffic_equalization".to_owned(),
            is_enabled: true,
            targets: Some(vec![
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker_id.clone()),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "kokoro_82m_q8_0".to_owned(),
                    enabled: false, // DISABLED target must STILL block uninstall!
                    priority: Some(1),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                },
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker_id.clone()),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "fallback_model".to_owned(),
                    enabled: true,
                    priority: Some(2),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                },
            ]),
        })
        .await?;
    let (status, conflict) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "resource_in_use");
    assert!(!conflict["blockers"].as_array().unwrap().is_empty());

    let components = format!("/api/v1/workers/{worker_id}/components");
    let (status, conflict) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("{components}/engine-audio"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "resource_in_use");
    assert_eq!(conflict["blockers"][0]["id"], "tts-local");
    let (status, accepted) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("{components}/engine-llama"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(accepted["data"]["component_id"], "engine-llama");

    // Remove route so DELETE can proceed; spawn mock worker responder for delete/probe/import/gc
    gw.storage.routes().delete("tts-local").await?;
    let responder = tokio::spawn(async move {
        while let Ok(Some(ControlFrame::Text(txt))) = client_stream.source.recv().await {
            let msg: PlatformToWorkerMessage = serde_json::from_str(&txt).unwrap();
            match msg {
                PlatformToWorkerMessage::ModelDeleteRequest(req) => {
                    let resp = WorkerToPlatformMessage::ModelDeleteResponse(
                        stravia_worker_contract::ModelDeleteResponse {
                            request_id: req.request_id,
                            deleted: true,
                            reclaimed_bytes: 100_000_000,
                            error: None,
                        },
                    );
                    let _ = client_stream
                        .sink
                        .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                        .await;
                }
                PlatformToWorkerMessage::ModelProbeLocalRequest(req) => {
                    let engine_id = req.engine_id.expect("explicit probe engine");
                    let resp = WorkerToPlatformMessage::ModelProbeLocalResponse(
                        stravia_worker_contract::ModelProbeLocalResponse {
                            request_id: req.request_id,
                            candidates: vec![stravia_worker_contract::LocalModelCandidate {
                                engine_id,
                                suggested_model_id: WorkerModelId::new("local/custom_tts"),
                                files: vec!["/tmp/custom.gguf".to_owned()],
                                total_bytes: 42_000_000,
                                capabilities: None,
                                warnings: Vec::new(),
                            }],
                            error: None,
                        },
                    );
                    let _ = client_stream
                        .sink
                        .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                        .await;
                }
                PlatformToWorkerMessage::ModelImportLocalRequest(req) => {
                    let capabilities = if req.engine_id.as_str() == "llama.cpp" {
                        ModelCapabilityMetadata {
                            supported_purposes: vec![
                                stravia_worker_contract::ModelPurposeKind::Embedding,
                            ],
                            extra: Some(serde_json::json!({
                                "space_id":"embedding-variant-1", "dimensions":1024,
                                "pooling":"cls", "max_input_tokens":512
                            })),
                            ..Default::default()
                        }
                    } else {
                        ModelCapabilityMetadata::default()
                    };
                    let resp = WorkerToPlatformMessage::ModelImportLocalResponse(
                        stravia_worker_contract::ModelImportLocalResponse {
                            request_id: req.request_id,
                            model: Some(Box::new(WorkerModelSnapshot {
                                engine_id: req.engine_id,
                                model_id: if req.worker_model_id.as_str() == "inconsistent" {
                                    WorkerModelId::new("unexpected")
                                } else {
                                    req.worker_model_id
                                },
                                install_state: ModelInstallState::Ready,
                                capabilities,
                                disk_bytes: 42_000_000,
                                shared_blob_bytes: Some(0),
                                source: Some(ModelSourceMetadata {
                                    source_kind: ModelSourceKind::Local,
                                    source_repo: None,
                                    source_revision: None,
                                    license_id: None,
                                    license_class: None,
                                    gated: false,
                                    manifest_digest: None,
                                }),
                            })),
                            error: None,
                        },
                    );
                    let _ = client_stream
                        .sink
                        .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                        .await;
                }
                PlatformToWorkerMessage::StorageGcRequest(req) => {
                    let resp = WorkerToPlatformMessage::StorageGcResponse(
                        stravia_worker_contract::StorageGcResponse {
                            request_id: req.request_id,
                            reclaimed_bytes: 55_000_000,
                            removed_blob_count: 3,
                            removed_staging_dirs: 1,
                            error: None,
                        },
                    );
                    let _ = client_stream
                        .sink
                        .send(ControlFrame::Text(serde_json::to_string(&resp).unwrap()))
                        .await;
                    break;
                }
                _ => {}
            }
        }
    });

    let (status, del_body) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("/api/v1/workers/{worker_id}/models/audio.cpp/kokoro_82m_q8_0?run_gc=true"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_body["data"]["deleted"], true);
    assert_eq!(del_body["data"]["reclaimed_bytes"], 100_000_000);
    // Operational overrides preserved while install_state becomes unavailable
    let after_del = gw
        .storage
        .workers()
        .get_worker_model(&worker_id, "audio.cpp", "kokoro_82m_q8_0")
        .await?
        .unwrap();
    assert_eq!(after_del.install_state, ModelInstallState::Unavailable);
    assert_eq!(
        after_del.selection_policy,
        stravia_worker::WorkerModelSelectionPolicy::ForceDisabled
    );

    // 5. Probe-local, import-local, storage/gc round-trips
    let (status, probe_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/probe-local"),
        Some(serde_json::json!({ "path": "/tmp/custom.gguf", "engine_id": "audio.cpp" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        probe_body["data"]["candidates"][0]["suggested_model_id"],
        "local/custom_tts"
    );

    let (status, import_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/import-local"),
        Some(serde_json::json!({
            "engine_id": "audio.cpp",
            "worker_model_id": "local/custom_tts",
            "source_paths": ["/tmp/custom.gguf"]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(import_body["data"]["model"]["model_id"], "local/custom_tts");

    let (status, probe) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/probe-local"),
        Some(serde_json::json!({
            "path":"/tmp/embedding.gguf", "engine_id":"llama.cpp"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(probe["data"]["candidates"][0]["engine_id"], "llama.cpp");
    let (status, imported) = send_json(&app, &token, "POST", &format!("/api/v1/workers/{worker_id}/models/import-local"), Some(serde_json::json!({
        "engine_id":"llama.cpp", "worker_model_id":"local/embedding", "source_paths":["/tmp/embedding.gguf"]
    }))).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(imported["data"]["model"]["engine_id"], "llama.cpp");
    assert_eq!(
        imported["data"]["model"]["capabilities"]["extra"]["dimensions"],
        1024
    );

    let (status, mismatch) = send_json(&app,&token,"POST",&format!("/api/v1/workers/{worker_id}/models/import-local"),
        Some(serde_json::json!({"engine_id":"audio.cpp","worker_model_id":"inconsistent","source_paths":["/tmp/custom.gguf"]}))).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(mismatch["commit_state"], "committed");
    assert_eq!(mismatch["retryable"], false);

    // 停用路由仍需至少一个启用的目标；另装同空间副本，单独验证被禁用目标的引用保护。
    let (status, _) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/models/import-local"),
        Some(serde_json::json!({
            "engine_id":"llama.cpp", "worker_model_id":"replica", "source_paths":["/tmp/embedding.gguf"]
        })),
    ).await?;
    assert_eq!(status, StatusCode::OK);
    let target = |model: &str, enabled| CreateTarget {
        provider_id: String::new(),
        worker_id: Some(worker_id.clone()),
        worker_engine_id: Some("llama.cpp".to_owned()),
        model: model.to_owned(),
        enabled,
        priority: Some(1),
        first_token_timeout_ms: Some(30_000),
        target_retry_budget: Some(0),
        target_cooldown_ms: Some(0),
        max_queue_wait_ms: None,
        config_mode: Some(TargetConfigMode::Shared),
        thinking_level_map: vec![],
    };
    gw.storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: RouteId::from("local-search"),
            display_name: None,
            purpose: Some(RoutePurpose::Embedding),
            default_thinking_level: None,
            billing: None,
            selection_strategy: "traffic_equalization".to_owned(),
            is_enabled: false,
            targets: Some(vec![
                target("local/embedding", false),
                target("replica", true),
            ]),
        })
        .await?;
    for path in [
        "components/engine-llama",
        "models/llama.cpp/local%2Fembedding",
    ] {
        let (status, conflict) = send_json(
            &app,
            &token,
            "DELETE",
            &format!("/api/v1/workers/{worker_id}/{path}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["code"], "resource_in_use");
        assert_eq!(conflict["blockers"][0]["id"], "local-search");
    }

    let (status, gc_body) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker_id}/storage/gc"),
        Some(serde_json::json!({ "prune_stale_staging": true })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gc_body["data"]["reclaimed_bytes"], 55_000_000);

    tokio::time::timeout(Duration::from_secs(2), responder).await??;
    Ok(())
}
