use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use stravia_runtime_contract::Principal;
use stravia_runtime_contract::artifact::{ArtifactError, ArtifactStore};
use stravia_worker::ephemeral_store::EphemeralTransferStore;
use stravia_worker::seams::OrphanEphemeralFileCleaner;
use stravia_worker::transfers::*;
use stravia_worker::types::*;
use stravia_worker_contract::{TransferAuthMode, WORKER_TRANSFERS_PATH_PREFIX};

async fn spawn_mock_s3_server(
    objects: Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>>,
) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let objects = Arc::clone(&objects);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let mut lines = header_str.split("\r\n");
                let request_line = lines.next().unwrap_or("");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let raw_target = parts.next().unwrap_or("/");
                let path = raw_target.split('?').next().unwrap_or("/");
                let query = raw_target.split('?').nth(1).unwrap_or("");

                let mut content_length = 0usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = &buf[header_end..buf.len().min(header_end + content_length)];

                // Require AWS SigV4 query parameters on both PUT and GET.
                if !query.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256")
                    || !query.contains("X-Amz-Signature=")
                    || !query.contains("X-Amz-Credential=")
                {
                    let _ = stream
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }

                if method == "PUT" {
                    objects.lock().insert(path.to_owned(), body.to_vec());
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nETag: \"mock-etag\"\r\nContent-Length: 0\r\n\r\n",
                        )
                        .await;
                } else if method == "GET" {
                    let found = objects.lock().get(path).cloned();
                    match found {
                        Some(data) => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\r\n",
                                data.len()
                            );
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(&data).await;
                        }
                        None => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    }
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
            });
        }
    });
    Ok((format!("http://{addr}"), handle))
}

#[tokio::test]
async fn s3_presigned_download_grant_and_fallback_modes() -> anyhow::Result<()> {
    use crate::agent::LocalArtifactStore;
    use crate::storage::SqliteStorage;
    use crate::storage::traits::Storage;
    use stravia_runtime_contract::artifact::{ArtifactS3Settings, ArtifactSettings};
    use stravia_worker::CreateWorker;
    use stravia_worker::seams::LocalEphemeralTransferCleaner;
    use stravia_worker_contract::{DeploymentMode, NodePolicy, WorkerAdminState};

    let objects = Arc::new(parking_lot::Mutex::new(HashMap::new()));
    let (endpoint, s3_task) = spawn_mock_s3_server(Arc::clone(&objects)).await?;

    let dir = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::from_pool(pool.clone()));
    let artifact_store: Arc<dyn ArtifactStore> = Arc::new(LocalArtifactStore::sqlite(
        pool.clone(),
        dir.path().join("artifacts"),
    ));
    let ephemeral_store = EphemeralTransferStore::new(dir.path().join("worker-ephemeral"));
    let cleaner: Arc<arc_swap::ArcSwap<Arc<dyn OrphanEphemeralFileCleaner>>> =
        Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
            LocalEphemeralTransferCleaner::new(ephemeral_store.root().to_path_buf()),
        )));

    let service = WorkerTransferService::new(
        Arc::clone(&storage) as stravia_worker::DynWorkerStorage,
        Some(Arc::clone(&artifact_store)),
        ephemeral_store,
        cleaner,
    );

    let worker = storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "w-s3-test".to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Active,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;

    let owner = Principal::new("s3-worker-user");

    // 1. Ingest a local artifact first ("internal" backend).
    let local_art = artifact_store
        .ingest(
            &owner,
            "audio/wav",
            None,
            Box::pin(futures::stream::once(async {
                Ok::<_, ArtifactError>(bytes::Bytes::from_static(b"RIFF\x04\x00\x00\x00WAVE"))
            })),
            Duration::from_secs(300),
        )
        .await?;

    // 2. Enable S3 + worker_s3_presigned_downloads and ingest an S3-backed artifact.
    let mut settings = ArtifactSettings {
        worker_s3_presigned_downloads: true,
        s3: Some(ArtifactS3Settings {
            endpoint: endpoint.clone(),
            region: "us-east-1".to_owned(),
            bucket: "test-bucket".to_owned(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: None,
            credentials_expires_at: None,
        }),
        ..Default::default()
    };
    storage
        .settings()
        .set("artifact_settings", &serde_json::to_string(&settings)?)
        .await?;

    let s3_payload = b"RIFF\x10\x00\x00\x00WAVEfmt s3-audio-bytes";
    let s3_art = artifact_store
        .ingest(
            &owner,
            "audio/wav",
            None,
            Box::pin(futures::stream::once(async {
                Ok::<_, ArtifactError>(bytes::Bytes::from_static(s3_payload))
            })),
            Duration::from_secs(300),
        )
        .await?;
    assert!(!objects.lock().is_empty());

    // Case A: flag enabled + S3 artifact -> PresignedUrl with SigV4 query & no bearer needed.
    let issued_presigned = service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: worker.id.clone(),
            task_id: "task-s3-1".to_owned(),
            principal: Some(owner.continuation_key()),
            source: DownloadTransferSource::Artifact {
                artifact_id: s3_art.id.as_str().to_owned(),
            },
            expected_sha256: None,
            ttl_ms: None,
        })
        .await?;
    assert_eq!(
        issued_presigned.grant.auth_mode,
        TransferAuthMode::PresignedUrl
    );
    assert!(issued_presigned.raw_token.is_none());
    assert!(issued_presigned.token_hash.is_none());
    assert!(issued_presigned.grant.url.starts_with(&endpoint));
    assert!(
        issued_presigned
            .grant
            .url
            .contains("X-Amz-Algorithm=AWS4-HMAC-SHA256")
    );
    assert!(issued_presigned.grant.url.contains("X-Amz-Signature="));
    assert_eq!(
        issued_presigned.grant.max_bytes,
        Some(s3_payload.len() as u64)
    );

    // Direct HTTP GET without Authorization header fetches exact bytes from S3.
    let fetched = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(&issued_presigned.grant.url)
        .send()
        .await?;
    assert_eq!(fetched.status(), reqwest::StatusCode::OK);
    assert_eq!(fetched.bytes().await?.as_ref(), s3_payload);

    // Case B: local-disk artifact when worker_s3_presigned_downloads=true -> falls back to WorkerBearer.
    let issued_local = service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: worker.id.clone(),
            task_id: "task-s3-2".to_owned(),
            principal: Some(owner.api_key_id().unwrap().to_owned()),
            source: DownloadTransferSource::Artifact {
                artifact_id: local_art.id.as_str().to_owned(),
            },
            expected_sha256: None,
            ttl_ms: None,
        })
        .await?;
    assert_eq!(issued_local.grant.auth_mode, TransferAuthMode::WorkerBearer);
    assert!(
        issued_local
            .grant
            .url
            .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
    );
    assert!(issued_local.raw_token.is_some());

    // Case C: admin flag disabled even for S3 artifact -> falls back to WorkerBearer.
    settings.worker_s3_presigned_downloads = false;
    storage
        .settings()
        .set("artifact_settings", &serde_json::to_string(&settings)?)
        .await?;
    let issued_disabled = service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: worker.id.clone(),
            task_id: "task-s3-3".to_owned(),
            principal: Some(owner.continuation_key()),
            source: DownloadTransferSource::Artifact {
                artifact_id: s3_art.id.as_str().to_owned(),
            },
            expected_sha256: None,
            ttl_ms: None,
        })
        .await?;
    assert_eq!(
        issued_disabled.grant.auth_mode,
        TransferAuthMode::WorkerBearer
    );
    assert!(
        issued_disabled
            .grant
            .url
            .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
    );

    // Case D: STS credentials expire in < 60s -> gracefully falls back to WorkerBearer.
    settings.worker_s3_presigned_downloads = true;
    settings.s3.as_mut().unwrap().credentials_expires_at =
        Some(chrono::Utc::now().timestamp_millis() + 30_000);
    storage
        .settings()
        .set("artifact_settings", &serde_json::to_string(&settings)?)
        .await?;
    let issued_short_creds = service
        .issue_download_grant(IssueDownloadGrantRequest {
            worker_id: worker.id.clone(),
            task_id: "task-s3-4".to_owned(),
            principal: Some(owner.continuation_key()),
            source: DownloadTransferSource::Artifact {
                artifact_id: s3_art.id.as_str().to_owned(),
            },
            expected_sha256: None,
            ttl_ms: None,
        })
        .await?;
    assert_eq!(
        issued_short_creds.grant.auth_mode,
        TransferAuthMode::WorkerBearer
    );
    assert!(
        issued_short_creds
            .grant
            .url
            .starts_with(WORKER_TRANSFERS_PATH_PREFIX)
    );

    s3_task.abort();
    Ok(())
}
