//! 在 0108 留下真实凭据与项目绑定；由主 HTTP 应用升级同一库后重连旧协议节点。
use super::*;
use stravia_core::test_support::IsolatedPostgresSchema;
use stravia_worker_contract::FEATURE_TEXT_RETRIEVAL;

const LEGACY: &str = "
    INSERT INTO projects(id,name,allow_all_models) VALUES ('legacy','Legacy',FALSE);
    INSERT INTO api_keys(id,token,name,project_id) VALUES ('old','legacy-client-key','Old','legacy');
    INSERT INTO models(id,model_id,purpose) VALUES ('tts','Speech','audio_speech');
    INSERT INTO project_models(project_id,model_id) VALUES ('legacy','tts');
    INSERT INTO workers(id,deployment_mode,name,admin_state,created_at,updated_at)
        VALUES ('audio','remote','Audio','active',1,1);
    INSERT INTO model_backends(id,model_id,backend_kind,worker_id,worker_engine_id,model)
        VALUES ('backend','tts','worker','audio','audio_cpp','kokoro-82m');";
const CREDENTIAL: &str =
    "INSERT INTO worker_credentials(key_id,worker_id,secret_hash,status,created_at)
    VALUES ($1,'audio',$2,'active',1)";

async fn through_http(config: GatewayConfig, credential: String) -> anyhow::Result<()> {
    let (gateway, server) = start_in(config).await?;
    let addr = server.local_addr();
    let mut caps = default_streaming_caps();
    caps.supports_streaming = false;
    let mut hello = tts_hello("legacy", "audio_cpp", "kokoro-82m", caps);
    let WorkerToPlatformMessage::Hello(node) = &mut hello else {
        unreachable!()
    };
    node.protocol_version = ProtocolVersion::new(1, 0);
    node.snapshot.runtime.protocol_version = node.protocol_version;
    node.supported_features
        .retain(|feature| feature != FEATURE_TEXT_RETRIEVAL);
    node.snapshot
        .runtime
        .supported_features
        .clone_from(&node.supported_features);
    let mut ws = connect_mock_worker(addr, &credential, hello).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    let catalog = client
        .get(format!("http://{addr}/v1/models"))
        .bearer_auth("legacy-client-key")
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    assert_eq!(catalog["data"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["data"][0]["id"], "Speech");
    assert_eq!(catalog["data"][0]["stravia"]["purpose"], "audio_speech");
    let wav = valid_wav_bytes();
    let serve = async {
        let Some(Ok(WsMessage::Text(frame))) =
            tokio::time::timeout(Duration::from_secs(5), ws.next()).await?
        else {
            anyhow::bail!("missing legacy audio dispatch")
        };
        let PlatformToWorkerMessage::TaskSubmit(task) = decode_platform_message(&frame)? else {
            anyhow::bail!("expected speech task")
        };
        assert_eq!(task.engine_id.as_str(), "audio_cpp");
        assert_eq!(task.model_id.as_str(), "kokoro-82m");
        assert!(
            matches!(task.payload, TaskPayload::Tts(tts) if tts.text == "hello" && tts.voice == "af_heart" && !tts.stream)
        );
        let reply = WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: task.task_id,
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline {
                    payload: json!({"audio_base64":encode_audio_base64(&wav)}),
                    content_type: Some("audio/wav".into()),
                },
                usage: TaskUsageMetrics {
                    audio_duration_ms: Some(1),
                    ..Default::default()
                },
            },
        }));
        ws.send(WsMessage::Text(encode_worker_message(&reply)?.into()))
            .await?;
        anyhow::Ok(())
    };
    let speech = async {
        anyhow::Ok(client.post(format!("http://{addr}/v1/audio/speech")).bearer_auth("legacy-client-key")
            .json(&json!({"model":"Speech","input":"hello","voice":"af_heart","response_format":"wav"}))
            .send().await?.error_for_status()?)
    };
    let (response, ()) = tokio::try_join!(speech, serve)?;
    assert_eq!(response.headers()["content-type"], "audio/wav");
    assert_eq!(response.bytes().await?.as_ref(), wav);
    drop(ws);
    server.shutdown().await?;
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_text_upgrade_legacy_audio_http() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = stravia_core::data_paths::DataPaths::new(dir.path());
    paths.prepare()?;
    stravia_core::test_support::seed_sqlite_file_through(&paths.database(), 108).await?;
    let pool = stravia_core::db::init_pool(dir.path()).await?;
    let (id, credential, hash) = stravia_worker::crypto::generate_worker_credential();
    let mut tx = pool.begin_write().await?;
    sqlx::raw_sql(LEGACY).execute(&mut *tx).await?;
    sqlx::query(CREDENTIAL)
        .bind(id)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    pool.close().await;
    through_http(
        GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        },
        credential,
    )
    .await
}

#[tokio::test]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL and STRAVIA_TEST_REDIS_URL"]
async fn postgres_text_upgrade_legacy_audio_http() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = IsolatedPostgresSchema::connect_through(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        "text_audio",
        108,
        2,
    )
    .await?;
    let result = async {
        let (id, credential, hash) = stravia_worker::crypto::generate_worker_credential();
        sqlx::raw_sql(LEGACY).execute(&db.pool).await?;
        sqlx::query(CREDENTIAL)
            .bind(id)
            .bind(hash)
            .execute(&db.pool)
            .await?;
        let mut config = GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        };
        config.storage.backend = stravia_core::config::StorageBackendKind::Postgres;
        config.storage.postgres.url = Some(db.isolated_url()?);
        config.cache.redis_url = Some(std::env::var("STRAVIA_TEST_REDIS_URL")?);
        tokio::spawn(through_http(config, credential)).await?
    }
    .await;
    db.close().await?;
    result
}
