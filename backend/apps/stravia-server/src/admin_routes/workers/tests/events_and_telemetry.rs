use super::*;

#[tokio::test]
async fn http_hub_credentials_models_and_tasks_pagination() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(dir.path(), None).await?;

    // Hub credentials write-only redaction
    let (status, put_resp) = send_json(
        &app,
        &token,
        "PUT",
        "/api/v1/workers/hub-credentials",
        Some(serde_json::json!({
            "hub": "huggingface",
            "token": "hf_secret_never_leak_999"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(put_resp["data"]["configured"], true);
    assert!(!put_resp.to_string().contains("hf_secret_never_leak_999"));

    let (status, get_resp) =
        send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(get_resp["data"]["huggingface"]["configured"], true);
    assert!(!get_resp.to_string().contains("hf_secret_never_leak_999"));

    let (status, _) = send_json(
        &app,
        &token,
        "DELETE",
        "/api/v1/workers/hub-credentials/huggingface",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (_, after_del) =
        send_json(&app, &token, "GET", "/api/v1/workers/hub-credentials", None).await?;
    assert_eq!(after_del["data"]["huggingface"]["configured"], false);

    // Models + route_count + loaded/idle & Tasks pagination
    let (_, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "models-worker" })),
    )
    .await?;
    let wid = created["data"]["worker"]["id"].as_str().unwrap().to_owned();
    let raw_tok = created["data"]["enrollment_token"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_stream, _h) = enroll_and_connect(&gw, &raw_tok, "rt-models").await?;

    gw.storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: RouteId::from("tts-kokoro"),
            display_name: None,
            purpose: Some(RoutePurpose::AudioSpeech),
            default_thinking_level: None,
            billing: None,
            selection_strategy: "traffic_equalization".to_owned(),
            is_enabled: true,
            targets: Some(vec![CreateTarget {
                provider_id: String::new(),
                worker_id: Some(wid.clone()),
                worker_engine_id: Some("audio.cpp".to_owned()),
                model: "kokoro-82m".to_owned(),
                enabled: true,
                priority: Some(1),
                first_token_timeout_ms: Some(30_000),
                target_retry_budget: Some(0),
                target_cooldown_ms: Some(0),
                max_queue_wait_ms: None,
                config_mode: Some(TargetConfigMode::Shared),
                thinking_level_map: vec![],
            }]),
        })
        .await?;

    let (status, models_resp) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{wid}/models"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(models_resp["data"][0]["model_id"], "kokoro-82m");
    assert_eq!(models_resp["data"][0]["vram_state"], "loaded");
    assert_eq!(models_resp["data"][0]["route_count"], 1);

    // Seed 3 download jobs and paginate with limit=2
    for idx in 0..3 {
        gw.storage
            .workers()
            .create_download_job(
                CreateWorkerModelDownloadJob {
                    worker_id: wid.clone(),
                    engine_id: "audio.cpp".to_owned(),
                    worker_model_id: format!("m-{idx}"),
                    request_spec_json: serde_json::json!({ "repo": format!("org/m-{idx}") }),
                    total_bytes: 1000,
                    selected_mirror: None,
                },
                20_000 + idx,
            )
            .await?;
    }
    let (status, page1) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{wid}/tasks?limit=2"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["data"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(page1["data"]["has_more"], true);
    assert_eq!(page1["data"]["total"], 3);
    let cursor = page1["data"]["next_cursor"].as_str().unwrap();

    let (status, page2) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{wid}/tasks?limit=2&cursor={cursor}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["data"]["total"], 3);
    assert_eq!(page2["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["data"]["has_more"], false);

    Ok(())
}
#[cfg(feature = "test-harness")]
#[tokio::test]
async fn updater_fallback_does_not_log_the_request_url() -> anyhow::Result<()> {
    use stravia_worker::WorkerEngineUpstreamSource;
    use tracing::instrument::WithSubscriber;
    let log = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || LogWriter(sink.clone()))
        .finish();
    struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let base = "http://127.0.0.1:0";
    let client = reqwest::Client::builder().no_proxy().build()?;
    let source =
        stravia_worker::GitHubAudioCppSource::with_base_urls(client, base, base, base, base)
            .with_updater_url(format!("{base}/private-diagnostic"));
    assert!(
        source
            .fetch_engine_specs("audio.cpp", "test", None)
            .with_subscriber(subscriber)
            .await
            .is_err()
    );
    let captured = String::from_utf8(log.lock().unwrap().clone())?;
    assert!(captured.contains("worker catalog unavailable"));
    assert!(!captured.contains("private-diagnostic"));
    Ok(())
}

#[tokio::test]
async fn model_data_and_sse_hide_credentials_and_worker_diagnostics() -> anyhow::Result<()> {
    let payload = model_data(serde_json::json!({
        "model_id":"org/public-model", "extra": {"hf_api_key":"private"},
        "urls":["https://user:private@repo.invalid/x", "https://repo.invalid/x?key=private", "https://repo.invalid/x#private", "/worker/v1/transfers/private", "/worker/v1/streams/private", format!("hf_{}", "private".repeat(5)),
            "[https://private@repo.invalid/] <https://private@repo.invalid/> 'https://private@repo.invalid/'",
            r#"<a href="https://name:p(r)ivateprivate@repo.invalid/x?private#private">docs</a>"#],
        "name":"hf_hub_download", "id":"org/repo@main"
    })).0;
    assert_eq!(payload["data"]["model_id"], "org/public-model");
    assert_eq!(payload["data"]["name"], "hf_hub_download");
    assert_eq!(payload["data"]["id"], "org/repo@main");
    assert!(!payload.to_string().contains("private"));
    let mut error = stravia_worker_contract::TaskError::new(
        stravia_worker_contract::TaskErrorCode::ExecutionFailed,
        "private diagnostic",
    );
    error.details = Some(serde_json::json!({"raw":"private"}));
    let event = encode_worker_sse_event(WorkerEvent::ModelDownload {
        worker_id: "worker".into(),
        job_id: JobId::new("job"),
        progress: None,
        timestamp_ms: 1,
        finished: Some(ModelDownloadFinished {
            job_id: JobId::new("job"),
            outcome: ModelDownloadOutcome::Failed {
                error,
                staging_retained: true,
            },
        }),
    });
    let body = Sse::new(stream::iter([Ok::<_, Infallible>(event)]))
        .into_response()
        .into_body();
    let data = String::from_utf8(to_bytes(body, 4096).await?.to_vec())?;
    assert!(data.contains("execution_failed") && data.contains("Worker operation failed."));
    assert!(!data.contains("private"));
    Ok(())
}

#[test]
fn sse_throttle_rules_for_telemetry_and_model_download() {
    let mut state = WorkerEventThrottleState::default();
    let t0 = Instant::now();

    // Telemetry: first passes, <2s dropped, >=2s passes, other worker passes independently
    let tel_a = WorkerEvent::WorkerTelemetry {
        worker_id: "w1".to_owned(),
        telemetry: None,
        capability_slots: vec![],
        timestamp_ms: 1,
    };
    let tel_b = WorkerEvent::WorkerTelemetry {
        worker_id: "w2".to_owned(),
        telemetry: None,
        capability_slots: vec![],
        timestamp_ms: 1,
    };
    assert!(state.should_emit(&tel_a, t0));
    assert!(!state.should_emit(&tel_a, t0 + Duration::from_millis(1500)));
    assert!(state.should_emit(&tel_b, t0 + Duration::from_millis(100)));
    assert!(state.should_emit(&tel_a, t0 + Duration::from_secs(2)));

    // Model download: 500ms OR >=1% delta; terminal always passes immediately
    let dl_event =
        |downloaded: u64, total: u64, stage: ModelDownloadStage| WorkerEvent::ModelDownload {
            worker_id: "w1".to_owned(),
            job_id: JobId::new("job-1"),
            progress: Some(ModelDownloadProgress {
                job_id: JobId::new("job-1"),
                stage,
                downloaded_bytes: downloaded,
                total_bytes: total,
                bytes_per_sec: None,
                selected_mirror: None,
                completed_files: None,
                total_files: None,
                current_file: None,
            }),
            finished: None,
            timestamp_ms: 10,
        };
    // First progress passes
    assert!(state.should_emit(&dl_event(0, 1000, ModelDownloadStage::Downloading), t0));
    // +0.5% after 100ms -> throttled
    assert!(!state.should_emit(
        &dl_event(5, 1000, ModelDownloadStage::Downloading),
        t0 + Duration::from_millis(100)
    ));
    // +1% after 150ms -> passes immediately!
    assert!(state.should_emit(
        &dl_event(10, 1000, ModelDownloadStage::Downloading),
        t0 + Duration::from_millis(150)
    ));
    // +0% after 500ms -> passes!
    assert!(state.should_emit(
        &dl_event(10, 1000, ModelDownloadStage::Downloading),
        t0 + Duration::from_millis(650)
    ));
    // Terminal event after 10ms -> ALWAYS passes immediately!
    let terminal = WorkerEvent::ModelDownload {
        worker_id: "w1".to_owned(),
        job_id: JobId::new("job-1"),
        progress: None,
        finished: Some(ModelDownloadFinished {
            job_id: JobId::new("job-1"),
            outcome: ModelDownloadOutcome::Cancelled,
        }),
        timestamp_ms: 20,
    };
    assert!(state.should_emit(&terminal, t0 + Duration::from_millis(660)));

    // Non-throttled events always pass immediately
    let state_ev = WorkerEvent::WorkerState {
        worker_id: "w1".to_owned(),
        connection_state: WorkerRuntimeConnectionState::Online,
        admin_state: Some(WorkerAdminState::Active),
        runtime_id: None,
        timestamp_ms: 30,
    };
    assert!(state.should_emit(&state_ev, t0));
}

#[tokio::test]
async fn http_worker_events_sse_filters_by_worker_id() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(dir.path(), None).await?;

    // Create two workers
    let (_, c1) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "sse-w1" })),
    )
    .await?;
    let (_, c2) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "sse-w2" })),
    )
    .await?;
    let w1_id = c1["data"]["worker"]["id"].as_str().unwrap().to_owned();
    let w2_id = c2["data"]["worker"]["id"].as_str().unwrap().to_owned();

    // Open SSE stream filtered to w1_id
    let token = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/api/v1/workers/events?worker_id={w1_id}"))
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream"))
    );

    let mut body_stream = resp.into_body().into_data_stream();

    // Trigger state change on w2 (should be filtered out) then w1 (should be received)
    let _ = gw.admin().disable_worker(&w2_id).await?;
    let _ = gw.admin().disable_worker(&w1_id).await?;

    let chunk = tokio::time::timeout(Duration::from_secs(3), body_stream.next())
        .await?
        .expect("expected SSE chunk")?;
    let text = String::from_utf8_lossy(&chunk);
    assert!(text.contains("event: worker_state"), "chunk was: {text}");
    assert!(text.contains(&w1_id), "expected w1_id in chunk: {text}");
    assert!(
        !text.contains(&w2_id),
        "w2_id should be filtered out: {text}"
    );

    Ok(())
}

#[tokio::test]
async fn http_worker_telemetry_history_windows_stitching_and_retention() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(dir.path(), None).await?;

    // Create worker and enroll + connect (Hello records an initial sample into memory ring & pending bucket).
    let (status, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "gpu-telemetry-node" })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let worker_id = created["data"]["worker"]["id"]
        .as_str()
        .expect("worker id")
        .to_owned();
    let enroll_token = created["data"]["enrollment_token"]["token"]
        .as_str()
        .expect("enrollment token")
        .to_owned();

    let (mut client_stream, server_handle) =
        enroll_and_connect(&gw, &enroll_token, "rt-telemetry-1").await?;

    let gib = 1024 * 1024 * 1024_u64;
    // Send a Heartbeat with concrete GPU telemetry and a subsequent CapacityUpdate burst peak.
    let hb = WorkerToPlatformMessage::Heartbeat(stravia_worker_contract::Heartbeat {
        seq: 1,
        telemetry: Some(stravia_worker_contract::TelemetrySnapshot {
            gpu_devices: vec![stravia_worker_contract::GpuDeviceTelemetry {
                device_id: DeviceId::new("gpu-0"),
                used_vram_bytes: 10 * gib,
                free_vram_bytes: 6 * gib,
                utilization_percent: Some(72),
                temperature_celsius: Some(68),
            }],
            available_memory_bytes: Some(12 * gib),
            runtime_root_available_bytes: Some(200 * gib),
            active_tasks: 1,
            queued_tasks: 0,
            active_downloads: 0,
        }),
    });
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hb)?))
        .await?;

    let cap = WorkerToPlatformMessage::CapacityUpdate(stravia_worker_contract::CapacityUpdate {
        seq: 1,
        capability_slots: vec![CapabilitySlot {
            capability: WorkerCapability::Tts,
            engine_id: None,
            total_slots: 4,
            used_slots: 4,
            available_slots: 0,
            loaded_models: vec![],
        }],
    });
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&cap)?))
        .await?;

    // Wait until registry observes both heartbeat and capacity peak.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let mem = gw
                .worker_connection_registry()
                .worker_telemetry_memory_state(&worker_id);
            if mem
                .pending_bucket
                .as_ref()
                .is_some_and(|b| b.gpu_utilization_sample_count >= 1 && b.slots_used_max == 4)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    // Seed older persisted DB buckets:
    // - 20m ago (inside 1h window, before ring)
    // - 3h ago (outside 1h, inside 6h)
    // - 8d ago (older than 7d + 1h grace -> swept by retention)
    let now_ms = chrono::Utc::now().timestamp_millis();
    let current_min_ms =
        stravia_worker::floor_bucket_start_ms(now_ms, stravia_worker::TELEMETRY_BUCKET_MS);
    let b_20m = stravia_worker::WorkerTelemetryBucketRecord {
        worker_id: worker_id.clone(),
        bucket_start_ms: current_min_ms - 20 * 60_000,
        sample_count: 4,
        vram_total_bytes: Some(16 * gib),
        vram_used_bytes_sum: Some(32 * gib),
        vram_used_bytes_max: Some(9 * gib),
        vram_sample_count: 4,
        gpu_utilization_percent_sum: Some(200.0),
        gpu_utilization_percent_max: Some(65.0),
        gpu_utilization_sample_count: 4,
        gpu_temperature_celsius_sum: Some(240.0),
        gpu_temperature_celsius_max: Some(63.0),
        gpu_temperature_sample_count: 4,
        ram_total_bytes: Some(32 * gib),
        ram_used_bytes_sum: Some(48 * gib),
        ram_used_bytes_max: Some(14 * gib),
        ram_sample_count: 4,
        cpu_utilization_percent_sum: None,
        cpu_utilization_percent_max: None,
        cpu_utilization_sample_count: 0,
        disk_total_bytes: Some(500 * gib),
        disk_available_bytes_min: Some(250 * gib),
        slots_total_max: 4,
        slots_used_sum: 4,
        slots_used_max: 2,
        active_tasks_sum: 4,
        active_tasks_max: 2,
        queued_tasks_sum: 0,
        queued_tasks_max: 0,
        active_downloads_max: 0,
        updated_at: current_min_ms - 20 * 60_000 + 45_000,
        gpu_devices: Vec::new(),
    };
    let b_3h = stravia_worker::WorkerTelemetryBucketRecord {
        bucket_start_ms: current_min_ms - 180 * 60_000,
        updated_at: current_min_ms - 180 * 60_000 + 45_000,
        ..b_20m.clone()
    };
    let b_8d = stravia_worker::WorkerTelemetryBucketRecord {
        bucket_start_ms: current_min_ms - 8 * 24 * 3_600_000,
        updated_at: current_min_ms - 8 * 24 * 3_600_000 + 45_000,
        ..b_20m.clone()
    };
    for bucket in [&b_20m, &b_3h, &b_8d] {
        gw.storage
            .workers()
            .upsert_worker_telemetry_bucket(bucket)
            .await?;
    }

    // Default window = 1h -> stitches DB 20m-ago bucket + live ring samples; excludes 3h-ago bucket.
    let (status, h1) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/telemetry/history"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let d1 = &h1["data"];
    assert_eq!(d1["window"], "1h");
    assert_eq!(d1["has_gpu"], true);
    assert_eq!(d1["gpu_count"], 1);
    assert_eq!(d1["has_cpu_utilization"], false);
    assert_eq!(d1["retention_days"], 7);
    let p1 = d1["points"].as_array().expect("1h points array");
    assert!(
        p1.len() >= 3,
        "expected stitched DB + Hello + Heartbeat points, got {p1:?}"
    );
    assert_eq!(p1[0]["resolution"], "1m");
    assert_eq!(p1[0]["timestamp_ms"], b_20m.bucket_start_ms);
    assert_eq!(p1.last().unwrap()["resolution"], "15s");
    assert_eq!(p1.last().unwrap()["gpu_utilization_percent_avg"], 72.0);
    assert_eq!(p1.last().unwrap()["slots_used_max"], 4);

    // 6h window -> includes 3h-ago bucket + 20m-ago bucket + live pending minute rolled into 5m buckets.
    let (status, h6) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/telemetry/history?window=6h"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let p6 = h6["data"]["points"].as_array().expect("6h points");
    assert_eq!(p6.len(), 3);
    assert!(p6.iter().all(|p| p["resolution"] == "5m"));
    // Latest bucket preserved CapacityUpdate peak (slots_used_max = 4) without skewing GPU avg (72%).
    let latest6 = p6.last().unwrap();
    assert_eq!(latest6["slots_used_max"], 4);
    assert_eq!(latest6["gpu_utilization_percent_avg"], 72.0);

    // Invalid window -> 400; missing worker -> 404.
    let (status, _) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker_id}/telemetry/history?window=90d"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send_json(
        &app,
        &token,
        "GET",
        "/api/v1/workers/wrk_missing/telemetry/history?window=1h",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Retention sweep removes the 8-day-old bucket while preserving 3h and 20m buckets.
    gw.run_retention_worker_sweep_at(now_ms).await?;
    let remaining = gw
        .storage
        .workers()
        .list_worker_telemetry_buckets(&worker_id, 0, i64::MAX)
        .await?;
    assert!(
        remaining
            .iter()
            .all(|b| b.bucket_start_ms != b_8d.bucket_start_ms)
    );
    assert!(
        remaining
            .iter()
            .any(|b| b.bucket_start_ms == b_3h.bucket_start_ms)
    );

    // Clean disconnect flushes pending bucket to DB.
    drop(client_stream);
    let _ = server_handle.await;
    let after_disconnect = gw
        .storage
        .workers()
        .list_worker_telemetry_buckets(&worker_id, current_min_ms - 60_000, current_min_ms + 60_000)
        .await?;
    assert!(
        !after_disconnect.is_empty(),
        "disconnect must flush active pending telemetry bucket to storage"
    );

    Ok(())
}
