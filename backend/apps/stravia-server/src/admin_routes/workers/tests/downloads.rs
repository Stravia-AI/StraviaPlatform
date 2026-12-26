use super::*;
use stravia_worker::WorkerRuntimeView;

#[tokio::test]
async fn concurrent_enqueues_reveal_only_the_active_job_as_blocker() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    check_concurrent_enqueues(http_fixture(dir.path(), None).await?).await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_concurrent_enqueues_return_resource_in_use() -> anyhow::Result<()> {
    use futures::FutureExt;
    use std::panic::{AssertUnwindSafe, resume_unwind};
    use stravia_core::{config::StorageBackendKind, test_support::IsolatedPostgresSchema};

    let dir = tempfile::tempdir()?;
    let mut config = GatewayConfig {
        data_dir: dir.path().into(),
        ..Default::default()
    };
    config.storage.backend = StorageBackendKind::Postgres;
    config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
    let schema = IsolatedPostgresSchema::connect_latest(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        "worker_download_race",
        6,
    )
    .await?;
    let mut gateway = None;
    let result = AssertUnwindSafe(async {
        config.storage.postgres.url = Some(schema.isolated_url()?);
        let gw = gateway.insert(Gateway::new(config).await?);
        check_concurrent_enqueues(router_fixture(gw.clone()).await?).await
    })
    .catch_unwind()
    .await;
    if let Some(gw) = gateway {
        gw.shutdown().await;
    }
    schema.close().await?;
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

async fn check_concurrent_enqueues(
    (gw, app, token): (Gateway, axum::Router, String),
) -> anyhow::Result<()> {
    let id = bound_worker(&gw, "queue").await?.worker.id;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &token).await?;
    let path = format!("/api/v1/workers/{id}/model-downloads");
    let mut input = gguf_download("audio.cpp");
    input["files"][0]["candidate_urls"] =
        serde_json::json!(["https://example.invalid/file?signature=private"]);
    let (one, two) = tokio::join!(
        send_json(&app, &token, "POST", &path, Some(input.clone())),
        send_json(&app, &cli, "POST", &path, Some(input))
    );
    let mut results = [one?, two?];
    results.sort_by_key(|(status, _)| *status);
    let [(created, job), (conflict, failure)] = results;
    assert_eq!(created, StatusCode::CREATED, "{job}");
    assert_eq!(conflict, StatusCode::CONFLICT, "{failure}");
    assert_eq!(failure["code"], "resource_in_use");
    assert_eq!(failure["blockers"][0]["id"], job["data"]["id"]);
    assert!(!job.to_string().contains("signature=private"));
    assert!(!failure.to_string().contains("signature=private"));

    use stravia_worker::{TransitionDownloadJob, WorkerDownloadJobStatus as Status};
    let failed = job["data"]["id"].as_str().unwrap();
    gw.storage
        .workers()
        .transition_download_job(
            failed,
            TransitionDownloadJob {
                expected_statuses: vec![Status::Queued, Status::Running],
                next_status: Status::Failed,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: None,
                error_message: None,
            },
            chrono::Utc::now().timestamp_millis(),
        )
        .await?
        .unwrap();
    let (status, active) = send_json(
        &app,
        &token,
        "POST",
        &path,
        Some(gguf_download("audio.cpp")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{active}");
    let (status, failure) =
        send_json(&app, &cli, "POST", &format!("{path}/{failed}/retry"), None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{failure}");
    assert_eq!(failure["code"], "resource_in_use");
    assert_eq!(failure["blockers"][0]["id"], active["data"]["id"]);
    assert_eq!(
        gw.storage
            .workers()
            .get_download_job(failed)
            .await?
            .unwrap()
            .status,
        Status::Failed
    );
    Ok(())
}

async fn next_download_engine(peer: &mut WorkerControlStream) -> anyhow::Result<WorkerEngineId> {
    let Some(ControlFrame::Text(frame)) =
        tokio::time::timeout(Duration::from_secs(3), peer.source.recv()).await??
    else {
        anyhow::bail!("expected a download start frame");
    };
    let PlatformToWorkerMessage::ModelDownloadStart(start) = serde_json::from_str(&frame)? else {
        anyhow::bail!("expected ModelDownloadStart");
    };
    Ok(start.engine_id)
}

#[tokio::test]
async fn http_llama_rejects_multiple_gguf_variants_before_enqueue_or_import() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let (gw, app, token) =
        http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
    let (id, _peer) = enroll_and_connect_mock_worker(&gw, "single-gguf", true).await?;
    let base = format!("/api/v1/workers/{id}");
    let mut request = gguf_download("llama.cpp");
    request["files"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "file_key": "model-q4.gguf",
            "size_bytes": 2048,
            "checksum": { "kind": "sha256", "sha256": "b".repeat(64) },
            "candidate_urls": ["https://example.invalid/model-q4.gguf"]
        }));
    let downloads = format!("{base}/model-downloads");
    let (status, err) = send_json(&app, &token, "POST", &downloads, Some(request.clone())).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "invalid_input");
    let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(jobs["data"], serde_json::json!([]));
    let (status, err) = send_json(&app, &token, "POST", &format!("{base}/models/import-local"), Some(serde_json::json!({
        "engine_id":"llama.cpp", "worker_model_id":"multi", "source_paths":["/mnt/model-q4.gguf", "/mnt/model-q8.gguf"]
    }))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "invalid_input");
    request["engine_id"] = serde_json::json!("audio.cpp");
    let (status, audio) = send_json(&app, &token, "POST", &downloads, Some(request)).await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(audio["data"]["status"], "running");
    Ok(())
}

#[tokio::test]
async fn http_offline_text_download_waits_for_compatible_worker_and_yields_to_audio()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) =
        http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
    let (status, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({"name": "offline-download"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["data"]["worker"]["id"].as_str().unwrap();
    let downloads = format!("/api/v1/workers/{id}/model-downloads");
    let (status, text) = send_json(
        &app,
        &token,
        "POST",
        &downloads,
        Some(gguf_download("llama.cpp")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(text["data"]["status"], "queued");
    let enrollment = created["data"]["enrollment_token"]["token"]
        .as_str()
        .unwrap();
    let (mut old, _handle) = enroll_and_connect(&gw, enrollment, "legacy-no-text").await?;
    let (status, audio) = send_json(
        &app,
        &token,
        "POST",
        &downloads,
        Some(gguf_download("audio.cpp")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(audio["data"]["status"], "running");
    assert_eq!(next_download_engine(&mut old).await?.as_str(), "audio.cpp");
    let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
    assert_eq!(status, StatusCode::OK);
    let text = jobs["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == text["data"]["id"])
        .unwrap();
    assert_eq!(text["status"], "queued");
    assert_eq!(text["retry_count"], 0);
    Ok(())
}

#[tokio::test]
async fn http_reconnecting_legacy_worker_pauses_text_download_without_retrying_and_starts_audio()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) =
        http_fixture_with_upstream(dir.path(), Arc::new(StubUpstreamSource::sample())).await?;
    let (id, auth, mut modern) =
        enroll_and_connect_mock_worker_with_auth(&gw, "download-downgrade", true).await?;
    let downloads = format!("/api/v1/workers/{id}/model-downloads");
    let (status, text) = send_json(
        &app,
        &token,
        "POST",
        &downloads,
        Some(gguf_download("llama.cpp")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(text["data"]["status"], "running");
    assert_eq!(
        next_download_engine(&mut modern).await?.as_str(),
        "llama.cpp"
    );
    let (status, audio) = send_json(
        &app,
        &token,
        "POST",
        &downloads,
        Some(gguf_download("audio.cpp")),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(audio["data"]["status"], "queued");
    let job_id = JobId::new(text["data"]["id"].as_str().unwrap());
    let mut events = gw.worker_control_plane().subscribe_events();
    let progress = WorkerToPlatformMessage::ModelDownloadProgress(ModelDownloadProgress {
        job_id: job_id.clone(),
        stage: ModelDownloadStage::Downloading,
        downloaded_bytes: 1024,
        total_bytes: 4096,
        bytes_per_sec: None,
        selected_mirror: None,
        completed_files: None,
        total_files: None,
        current_file: None,
    });
    modern
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&progress)?))
        .await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let WorkerEvent::ModelDownload {
                job_id: event_id,
                progress: Some(_),
                ..
            } = events.recv().await?
                && event_id == job_id
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    drop(modern);
    let active = stravia_worker_contract::ActiveDownloadJobSnapshot {
        job_id: job_id.clone(),
        engine_id: WorkerEngineId::new("llama.cpp"),
        worker_model_id: WorkerModelId::new("q8"),
        state: stravia_worker_contract::DownloadJobState::Running,
        stage: Some(ModelDownloadStage::Downloading),
        downloaded_bytes: 1024,
        total_bytes: 4096,
        selected_mirror: None,
    };
    let (mut old, _handle) = connect_legacy_worker(&gw, auth, "downgraded", vec![active]).await?;
    let Some(ControlFrame::Text(frame)) =
        tokio::time::timeout(Duration::from_secs(3), old.source.recv()).await??
    else {
        anyhow::bail!("expected a pause frame for the incompatible download");
    };
    let PlatformToWorkerMessage::ModelDownloadPause(pause) = serde_json::from_str(&frame)? else {
        anyhow::bail!("expected ModelDownloadPause");
    };
    assert_eq!(pause.job_id, job_id);
    assert_eq!(next_download_engine(&mut old).await?.as_str(), "audio.cpp");
    let (status, jobs) = send_json(&app, &token, "GET", &downloads, None).await?;
    assert_eq!(status, StatusCode::OK);
    let text = jobs["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == text["data"]["id"])
        .unwrap();
    assert_eq!(text["status"], "paused");
    assert_eq!(text["error_code"], "worker_feature_unavailable");
    assert_eq!(text["retry_count"], 0);
    assert_eq!(text["downloaded_bytes"], 1024);
    let (status, resumed) = send_json(
        &app,
        &token,
        "POST",
        &format!("{downloads}/{}/resume", job_id.as_str()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["data"]["status"], "queued");
    assert_eq!(resumed["data"]["downloaded_bytes"], 1024);
    Ok(())
}

#[tokio::test]
async fn http_license_gate_secret_hygiene_serial_queue_and_reconnect_retry_cap()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let upstream = Arc::new(StubUpstreamSource::sample());
    let (gw, app, token) = http_fixture_with_upstream(dir.path(), upstream).await?;

    // Store a gated HF token in encrypted hub credentials
    let secret_hf_token = "hf_super_secret_do_not_persist_998877";
    let (status, _) = send_json(
        &app,
        &token,
        "PUT",
        "/api/v1/workers/hub-credentials",
        Some(serde_json::json!({
            "hub": "huggingface",
            "token": secret_hf_token
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // Create two workers (w1 online, w2 pending) to verify cross-worker license sharing
    let (w1_id, w1_auth, mut w1_stream) =
        enroll_and_connect_mock_worker_with_auth(&gw, "dl-w1", true).await?;
    let (_, c2) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "dl-w2" })),
    )
    .await?;
    let w2_id = c2["data"]["worker"]["id"].as_str().unwrap().to_owned();

    let gated_download_payload = serde_json::json!({
        "engine_id": "audio.cpp",
        "worker_model_id": "audiocpp/gated_nc_model",
        "model_source_key": "huggingface:org/gated-nc-model",
        "license_id": "CC-BY-NC-4.0",
        "license_class": "non_commercial",
        "license_url": "https://creativecommons.org/licenses/by-nc/4.0/",
        "gated": true,
        "hub": "huggingface",
        "files": [
            {
                "file_key": "model.gguf",
                "size_bytes": 5000000,
                "checksum": { "kind": "sha256", "sha256": "deadbeef" },
                "candidate_urls": ["https://huggingface.co/org/gated-nc-model/resolve/main/model.gguf"]
            }
        ]
    });

    // 1. Blocked by license gate -> 412 license_acceptance_required
    let (status, gate_err) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads"),
        Some(gated_download_payload.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(gate_err["code"], "license_acceptance_required");
    assert_eq!(gate_err["params"]["gated_token_configured"], true);

    let mut text_download = gated_download_payload.clone();
    text_download["engine_id"] = serde_json::json!("llama.cpp");
    let (status, gate_err) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads"),
        Some(text_download.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(gate_err["code"], "license_acceptance_required");

    // 2. Accept license on w1 -> unlocks BOTH w1 and w2 (instance-wide!)
    let (status, _) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/models/license-acceptances"),
        Some(serde_json::json!({
            "model_source_key": "huggingface:org/gated-nc-model",
            "license_id": "CC-BY-NC-4.0"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);

    // w2 (different worker, offline) can enqueue immediately -> queued
    let (status, w2_job) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w2_id}/model-downloads"),
        Some(gated_download_payload.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(w2_job["data"]["status"], "queued");
    let (status, text_job) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w2_id}/model-downloads"),
        Some(text_download),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(text_job["data"]["engine_id"], "llama.cpp");
    assert_eq!(text_job["data"]["status"], "queued");

    // 3. w1 (online) enqueues Job 1 -> immediately transitions to `running` & dispatches ModelDownloadStart with transient gated token!
    let (status, job1) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads"),
        Some(gated_download_payload.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let job1_id = job1["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(job1["data"]["status"], "running");

    // CRITICAL SECRET HYGIENE: inspect DB row `request_spec_json` -> ZERO secret token!
    let db_job1 = gw
        .storage
        .workers()
        .get_download_job(&job1_id)
        .await?
        .unwrap();
    let spec_str = serde_json::to_string(&db_job1.request_spec_json)?;
    assert!(!spec_str.contains(secret_hf_token));
    assert!(!spec_str.contains("gated_credential"));
    assert!(!spec_str.contains("hf_token"));

    // Verify WS frame received by w1 HAS transient gated_credential!
    let frame1 = tokio::time::timeout(Duration::from_secs(3), w1_stream.source.recv())
        .await??
        .expect("expected ModelDownloadStart frame");
    let ControlFrame::Text(txt1) = frame1 else {
        anyhow::bail!("expected text frame");
    };
    let msg1: PlatformToWorkerMessage = serde_json::from_str(&txt1)?;
    match msg1 {
        PlatformToWorkerMessage::ModelDownloadStart(start) => {
            assert_eq!(start.job_id.as_str(), job1_id);
            let cred = start
                .gated_credential
                .expect("gated repo must receive transient gated_credential");
            assert_eq!(cred.token.expose_secret(), secret_hf_token);
            assert_eq!(cred.allowed_official_hosts, vec!["huggingface.co"]);
        }
        other => anyhow::bail!("expected ModelDownloadStart, got {other:?}"),
    }

    // 4. Active download deduplication -> 409 resource_in_use
    let (status, dup_err) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads"),
        Some(gated_download_payload),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(dup_err["code"], "resource_in_use");

    // 5. Enqueue Job 2 (commercial model) on w1 -> stays `queued` while Job 1 is `running`!
    let (status, job2) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads"),
        Some(serde_json::json!({
            "engine_id": "audio.cpp",
            "worker_model_id": "audiocpp/kokoro_second",
            "license_id": "Apache-2.0",
            "license_class": "commercial_allowed",
            "files": [
                {
                    "file_key": "kokoro.gguf",
                    "size_bytes": 1000000,
                    "checksum": { "kind": "sha256", "sha256": "cafebabe" }
                }
            ]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let job2_id = job2["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(job2["data"]["status"], "queued");

    // 6. Pause Job 1 -> Job 1 becomes `paused` AND Job 2 auto-starts (`running`)!
    let (status, paused1) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads/{job1_id}/pause"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paused1["data"]["status"], "paused");

    let db_job2 = gw
        .storage
        .workers()
        .get_download_job(&job2_id)
        .await?
        .unwrap();
    assert_eq!(
        db_job2.status,
        stravia_worker::WorkerDownloadJobStatus::Running
    );

    // Drain ModelDownloadPause(job1) and ModelDownloadStart(job2)
    let _ = tokio::time::timeout(Duration::from_secs(2), w1_stream.source.recv()).await??;
    let frame2 = tokio::time::timeout(Duration::from_secs(2), w1_stream.source.recv())
        .await??
        .expect("expected ModelDownloadStart for job2");
    if let ControlFrame::Text(txt2) = frame2 {
        let msg2: PlatformToWorkerMessage = serde_json::from_str(&txt2)?;
        match msg2 {
            PlatformToWorkerMessage::ModelDownloadStart(start) => {
                assert_eq!(start.job_id.as_str(), job2_id);
                assert!(
                    start.gated_credential.is_none(),
                    "non-gated repo must NOT receive gated_credential"
                );
            }
            other => anyhow::bail!("expected ModelDownloadStart(job2), got {other:?}"),
        }
    }

    // 7. Reconnect deduplication + crash-restart auto-resume + 5-failure retry cap on Job 2
    // While Worker still reports job2 active, online reconciliation must NOT burn a retry.
    gw.worker_download_scheduler()
        .handle_worker_online(&w1_id)
        .await?;
    let unchanged = gw
        .storage
        .workers()
        .get_download_job(&job2_id)
        .await?
        .unwrap();
    assert_eq!(unchanged.retry_count, 0);

    // Now simulate 4 real Worker restarts where `Hello.active_download_jobs` is empty.
    for expected_retry in 1..=4u32 {
        drop(w1_stream);
        w1_stream = connect_mock_worker_session(
            &gw,
            w1_auth.clone(),
            "dl-w1",
            true,
            &format!("rt-dl-w1-restart-{expected_retry}"),
        )
        .await?;
        // Worker receives auto-resume ModelDownloadStart from the scheduler event loop
        let resumed_frame = tokio::time::timeout(Duration::from_secs(3), w1_stream.source.recv())
            .await??
            .expect("expected auto-resume ModelDownloadStart for job2");
        let ControlFrame::Text(resumed_txt) = resumed_frame else {
            anyhow::bail!("expected text ModelDownloadStart on reconnect {expected_retry}");
        };
        let resumed_msg: PlatformToWorkerMessage = serde_json::from_str(&resumed_txt)?;
        match resumed_msg {
            PlatformToWorkerMessage::ModelDownloadStart(start) => {
                assert_eq!(start.job_id.as_str(), job2_id);
            }
            other => anyhow::bail!("expected ModelDownloadStart(job2), got {other:?}"),
        }
        let j = gw
            .storage
            .workers()
            .get_download_job(&job2_id)
            .await?
            .unwrap();
        assert_eq!(j.status, stravia_worker::WorkerDownloadJobStatus::Running);
        assert_eq!(j.retry_count, expected_retry);
    }

    // 5th consecutive crash-restart -> transitions to `failed` (preserving .part for manual retry)
    drop(w1_stream);
    let _w1_stream_final =
        connect_mock_worker_session(&gw, w1_auth.clone(), "dl-w1", true, "rt-dl-w1-restart-5")
            .await?;
    let failed_j2 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let job = gw
                .storage
                .workers()
                .get_download_job(&job2_id)
                .await?
                .unwrap();
            if job.status == stravia_worker::WorkerDownloadJobStatus::Failed {
                return anyhow::Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(
        failed_j2.status,
        stravia_worker::WorkerDownloadJobStatus::Failed
    );
    assert_eq!(failed_j2.retry_count, 5);
    assert_eq!(
        failed_j2.error_code.as_deref(),
        Some("max_retries_exceeded")
    );

    // 8. Manual retry re-enqueues & starts Job 2 again!
    let (status, retried) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads/{job2_id}/retry"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retried["data"]["status"], "running");

    // 9. Cancel Job 2 -> cancelled, then Resume Job 1 -> running
    let (status, cancelled2) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads/{job2_id}/cancel"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled2["data"]["status"], "cancelled");

    let (status, resumed1) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{w1_id}/model-downloads/{job1_id}/resume"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed1["data"]["status"], "running");

    Ok(())
}
