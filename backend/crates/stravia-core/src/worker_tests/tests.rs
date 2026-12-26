use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use stravia_worker_contract::{
    ActiveExtSessionSummary, DeploymentMode, ExtEvent, ExtOutcome, ExtResponse, ExtSessionId,
    HelloRejectCode, HubKind, MirrorPreference, NodePolicy, OfficialGrantEnvelope, RedactedSecret,
    RequestId, RuntimeId, StreamId, WorkerAdminState,
};

use crate::config::GatewayConfig;
use crate::error::ResourceBlocker;
use crate::gateway::{Gateway, GatewayExtension, GatewayExtensions};
use crate::storage::MemoryStorage;
use stravia_worker::*;

#[tokio::test]
async fn instance_id_is_persistent_and_distinct_from_client_installation_id() -> anyhow::Result<()>
{
    let storage = MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
    let client_id = uuid::Uuid::new_v4().to_string();
    storage
        .settings()
        .set("client_installation_id", &client_id)
        .await?;

    let first = load_instance_id(storage.settings(), &client_id).await?;
    let second = load_instance_id(storage.settings(), &client_id).await?;
    assert_eq!(first, second);
    assert_ne!(first.as_ref(), client_id);
    assert!(uuid::Uuid::parse_str(&first).is_ok());

    storage.settings().set(INSTANCE_ID_KEY, &client_id).await?;
    assert!(
        load_instance_id(storage.settings(), &client_id)
            .await
            .is_err(),
        "instance_id matching client_installation_id must be rejected"
    );
    Ok(())
}

#[tokio::test]
async fn worker_download_settings_normalizes_validates_and_persists() -> anyhow::Result<()> {
    let storage = MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
    let defaults = WorkerDownloadSettings::load(storage.settings()).await?;
    assert_eq!(defaults.mirror_preference, MirrorPreference::Auto);
    assert_eq!(defaults.hf_mirrors, vec!["https://hf-mirror.com"]);
    assert_eq!(defaults.shard_concurrency, Some(4));

    let saved = WorkerDownloadSettings::save(
        storage.settings(),
        &WorkerDownloadSettings {
            mirror_preference: MirrorPreference::PreferCn,
            hf_mirrors: vec![" https://hf-mirror.com/ ".to_owned(), "".to_owned()],
            modelscope_repo_mappings: [(
                " audio-cpp/audio.cpp-gguf ".to_owned(),
                " HereIsMark/audio.cpp-gguf ".to_owned(),
            )]
            .into_iter()
            .collect(),
            max_download_bytes_per_sec: Some(10_000_000),
            shard_concurrency: Some(8),
        },
    )
    .await?;
    assert_eq!(saved.hf_mirrors, vec!["https://hf-mirror.com"]);
    let reloaded = WorkerDownloadSettings::load(storage.settings()).await?;
    assert_eq!(reloaded, saved);

    assert!(
        WorkerDownloadSettings::save(
            storage.settings(),
            &WorkerDownloadSettings {
                hf_mirrors: vec!["ftp://invalid.example".to_owned()],
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(
        WorkerDownloadSettings::save(
            storage.settings(),
            &WorkerDownloadSettings {
                max_download_bytes_per_sec: Some(0),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(
        WorkerDownloadSettings::save(
            storage.settings(),
            &WorkerDownloadSettings {
                shard_concurrency: Some(32),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn worker_hub_credentials_encrypt_at_rest_and_redact_summaries() -> anyhow::Result<()> {
    let storage = MemoryStorage::new(Vec::new(), Vec::new(), Vec::new());
    let initial = get_hub_credential_summaries(storage.settings()).await?;
    assert!(!initial.huggingface.configured);
    assert!(!initial.modelscope.configured);

    assert!(
        set_hub_credential(storage.settings(), HubKind::Custom, "tok", 1_000)
            .await
            .is_err(),
        "custom hub must not store global hub credentials"
    );

    let hf_secret = "hf_super_secret_token_value";
    let ms_secret = "ms_super_secret_token_value";
    let hf_sum =
        set_hub_credential(storage.settings(), HubKind::HuggingFace, hf_secret, 10_000).await?;
    assert!(hf_sum.configured);
    assert_eq!(hf_sum.updated_at, Some(10_000));

    let ms_sum =
        set_hub_credential(storage.settings(), HubKind::ModelScope, ms_secret, 20_000).await?;
    assert!(ms_sum.configured);

    let raw_stored = storage
        .settings()
        .get(WORKER_HUB_CREDENTIALS_KEY)
        .await?
        .expect("encrypted envelope stored");
    assert!(!raw_stored.contains(hf_secret));
    assert!(!raw_stored.contains(ms_secret));

    let summaries = get_hub_credential_summaries(storage.settings()).await?;
    assert!(summaries.huggingface.configured);
    assert_eq!(summaries.huggingface.updated_at, Some(10_000));
    assert!(summaries.modelscope.configured);
    assert_eq!(summaries.modelscope.updated_at, Some(20_000));

    let decrypted_hf = get_hub_credential_secret(storage.settings(), HubKind::HuggingFace)
        .await?
        .expect("hf token present");
    assert_eq!(decrypted_hf.expose_secret(), hf_secret);
    assert!(!format!("{decrypted_hf:?}").contains(hf_secret));
    assert!(!format!("{decrypted_hf}").contains(hf_secret));

    assert!(delete_hub_credential(storage.settings(), HubKind::HuggingFace).await?);
    assert!(!delete_hub_credential(storage.settings(), HubKind::HuggingFace).await?);
    assert!(
        get_hub_credential_secret(storage.settings(), HubKind::HuggingFace)
            .await?
            .is_none()
    );
    let ms_still_present = get_hub_credential_secret(storage.settings(), HubKind::ModelScope)
        .await?
        .expect("deleting hf preserves modelscope");
    assert_eq!(ms_still_present.expose_secret(), ms_secret);
    Ok(())
}

#[tokio::test]
async fn ce_seams_and_extension_registry_enforce_neutral_contracts() -> anyhow::Result<()> {
    let admission = CeSingleWorkerAdmissionPolicy;
    assert_eq!(admission.max_online_workers(), Some(1));
    admission
        .evaluate_connect(&WorkerAdmissionRequest {
            worker_id: "w1".to_owned(),
            deployment_mode: DeploymentMode::Remote,
            admin_state: WorkerAdminState::Active,
            other_online_worker_count: 0,
            runtime_id: RuntimeId::new("rt-1"),
        })
        .await
        .expect("single worker allowed");

    let quota_err = admission
        .evaluate_connect(&WorkerAdmissionRequest {
            worker_id: "w2".to_owned(),
            deployment_mode: DeploymentMode::Remote,
            admin_state: WorkerAdminState::Active,
            other_online_worker_count: 1,
            runtime_id: RuntimeId::new("rt-2"),
        })
        .await
        .expect_err("second concurrent worker blocked in CE");
    assert_eq!(quota_err.code, HelloRejectCode::WorkerQuotaExceeded);

    let revoked_err = admission
        .evaluate_connect(&WorkerAdmissionRequest {
            worker_id: "w1".to_owned(),
            deployment_mode: DeploymentMode::Remote,
            admin_state: WorkerAdminState::Revoked,
            other_online_worker_count: 0,
            runtime_id: RuntimeId::new("rt-1"),
        })
        .await
        .expect_err("revoked worker rejected");
    assert_eq!(revoked_err.code, HelloRejectCode::WorkerRevoked);

    let entitlement = CeWorkerEntitlementProvider;
    let worker = WorkerRecord {
        id: "w1".to_owned(),
        deployment_mode: DeploymentMode::ManagedSidecar,
        name: "Local".to_owned(),
        notes: String::new(),
        tags: Vec::new(),
        admin_state: WorkerAdminState::Active,
        node_policy: NodePolicy::default(),
        cost_config_json: None,
        hardware_snapshot: None,
        runtime_snapshot: None,
        last_seen_at: None,
        created_at: 0,
        updated_at: 0,
    };
    let bundle = entitlement
        .build_effective_bundle(
            &WorkerEntitlementContext {
                worker: &worker,
                instance_id: "inst-1",
            },
            7,
        )
        .await?;
    assert_eq!(bundle.generation, 7);
    assert!(bundle.official_grant.is_none());

    #[derive(Default)]
    struct TestExtHandler {
        ns: String,
        disconnect_order: Option<Arc<AtomicU64>>,
        events: AtomicU64,
        responses: AtomicU64,
        disconnected: AtomicBool,
    }

    #[async_trait]
    impl WorkerExtensionHandler for TestExtHandler {
        fn namespace(&self) -> &str {
            &self.ns
        }

        async fn handle_event(
            &self,
            _ctx: &WorkerExtensionContext,
            _event: ExtEvent,
        ) -> anyhow::Result<()> {
            self.events.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn handle_response(
            &self,
            _ctx: &WorkerExtensionContext,
            _response: ExtResponse,
        ) -> anyhow::Result<()> {
            self.responses.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn handle_stream(
            &self,
            _info: WorkerExtensionStreamInfo,
            mut stream: WorkerStream,
        ) -> anyhow::Result<()> {
            if let Some(WorkerStreamFrame::Text(msg)) = stream.source.recv().await? {
                stream
                    .sink
                    .send(WorkerStreamFrame::Text(format!("echo:{msg}")))
                    .await?;
            }
            stream.sink.close().await
        }

        async fn reconcile_sessions(
            &self,
            _ctx: &WorkerExtensionContext,
            sessions: &[ActiveExtSessionSummary],
        ) -> anyhow::Result<WorkerExtensionReconcileDecision> {
            Ok(WorkerExtensionReconcileDecision {
                retain_session_ids: sessions.iter().map(|s| s.session_id.clone()).collect(),
                terminate_session_ids: Vec::new(),
            })
        }

        async fn on_worker_disconnected(
            &self,
            _worker_id: &str,
            _runtime_id: Option<&RuntimeId>,
            epoch: Option<u64>,
        ) -> anyhow::Result<()> {
            assert_eq!(epoch, None);
            self.disconnected.store(true, Ordering::SeqCst);
            // 注册表不保证遍历顺序，令实际第一个执行者失败。
            if let Some(order) = &self.disconnect_order {
                anyhow::ensure!(
                    order.fetch_add(1, Ordering::SeqCst) != 0,
                    "first cleanup failed"
                );
            }
            Ok(())
        }
    }

    let handler = Arc::new(TestExtHandler {
        ns: "custom.ext".to_owned(),
        ..Default::default()
    });
    assert!(
        WorkerExtensionRegistry::new(vec![
            handler.clone(),
            Arc::new(TestExtHandler {
                ns: "custom.ext".to_owned(),
                ..Default::default()
            })
        ])
        .is_err(),
        "duplicate extension namespaces must be rejected"
    );

    let registry = WorkerExtensionRegistry::new(vec![handler.clone()])?;
    let ctx = WorkerExtensionContext {
        worker_id: "w1".to_owned(),
        runtime_id: RuntimeId::new("rt-1"),
    };
    registry
        .handle_event(
            &ctx,
            ExtEvent {
                namespace: "custom.ext".to_owned(),
                session_id: None,
                event: "ping".to_owned(),
                payload: serde_json::json!({}),
            },
        )
        .await?;
    registry
        .handle_response(
            &ctx,
            ExtResponse {
                namespace: "custom.ext".to_owned(),
                request_id: RequestId::new("req-1"),
                outcome: ExtOutcome::Ok {
                    payload: serde_json::json!({}),
                    encoding: None,
                    compressed_bytes: None,
                    decompressed_bytes: None,
                },
            },
        )
        .await?;
    let (mut client_stream, server_stream) = WorkerStream::duplex(4);
    client_stream
        .sink
        .send(WorkerStreamFrame::Text("hello".to_owned()))
        .await?;
    registry
        .handle_stream(
            WorkerExtensionStreamInfo {
                stream_id: StreamId::new("s1"),
                namespace: "custom.ext".to_owned(),
                worker_id: "w1".to_owned(),
                runtime_id: RuntimeId::new("rt-1"),
                metadata: None,
            },
            server_stream,
        )
        .await?;
    assert_eq!(
        client_stream.source.recv().await?,
        Some(WorkerStreamFrame::Text("echo:hello".to_owned()))
    );
    let decision = registry
        .reconcile_sessions(
            &ctx,
            &[
                ActiveExtSessionSummary {
                    namespace: "custom.ext".to_owned(),
                    session_id: ExtSessionId::new("keep-1"),
                    metadata: Some(serde_json::json!({})),
                },
                ActiveExtSessionSummary {
                    namespace: "unknown.ext".to_owned(),
                    session_id: ExtSessionId::new("drop-1"),
                    metadata: Some(serde_json::json!({})),
                },
            ],
        )
        .await?;
    assert_eq!(
        decision.retain_session_ids,
        vec![ExtSessionId::new("keep-1")]
    );
    assert_eq!(
        decision.terminate_session_ids,
        vec![ExtSessionId::new("drop-1")]
    );

    let rt_id = RuntimeId::new("rt-1");
    registry
        .on_worker_disconnected("w1", Some(&rt_id), None)
        .await?;
    assert_eq!(handler.events.load(Ordering::SeqCst), 1);
    assert_eq!(handler.responses.load(Ordering::SeqCst), 1);
    assert!(handler.disconnected.load(Ordering::SeqCst));

    let calls = Arc::new(AtomicU64::new(0));
    let handlers = ["custom.a", "custom.b"].map(|ns| {
        Arc::new(TestExtHandler {
            ns: ns.into(),
            disconnect_order: Some(calls.clone()),
            ..Default::default()
        })
    });
    let registry = WorkerExtensionRegistry::new(vec![handlers[0].clone(), handlers[1].clone()])?;
    let error = registry
        .on_worker_disconnected("w1", Some(&rt_id), None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "first cleanup failed");
    assert!(
        handlers
            .iter()
            .all(|handler| handler.disconnected.load(Ordering::SeqCst))
    );

    let eph_dir = tempfile::tempdir()?;
    let cleaner = LocalEphemeralTransferCleaner::new(eph_dir.path());
    assert!(
        cleaner
            .delete_ephemeral_file("../escape.txt")
            .await
            .is_err()
    );
    let file_path = eph_dir.path().join("ephemeral-1.wav");
    tokio::fs::write(&file_path, b"audio").await?;
    cleaner.delete_ephemeral_file("ephemeral-1.wav").await?;
    assert!(!file_path.exists());
    cleaner.delete_ephemeral_file("missing.wav").await?;
    Ok(())
}

#[tokio::test]
async fn gateway_wires_persistent_instance_id_seams_and_dual_period_ttl_sweeps()
-> anyhow::Result<()> {
    struct CustomGuard;
    #[async_trait]
    impl WorkerDeleteGuard for CustomGuard {
        async fn check_delete(&self, worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            Ok(vec![ResourceBlocker {
                kind: "custom_session".to_owned(),
                id: format!("sess-{worker_id}"),
                label: "Active Custom Session".to_owned(),
                detail: None,
            }])
        }
    }

    struct CustomSweepHook {
        short_calls: AtomicU64,
        retention_calls: AtomicU64,
    }
    #[async_trait]
    impl MaintenanceSweepHook for CustomSweepHook {
        async fn sweep_short_lived(&self, _now_ms: i64) -> anyhow::Result<()> {
            self.short_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn sweep_retention(&self, _now_ms: i64, _retention: Duration) -> anyhow::Result<()> {
            self.retention_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct CustomEntitlement;
    #[async_trait]
    impl WorkerEntitlementProvider for CustomEntitlement {
        async fn official_grant(
            &self,
            _ctx: &WorkerEntitlementContext<'_>,
        ) -> anyhow::Result<Option<OfficialGrantEnvelope>> {
            Ok(Some(OfficialGrantEnvelope {
                format: "stravia2".to_owned(),
                token: RedactedSecret::new("grant-secret-token"),
                issued_at_unix: Some(1_000),
                expires_at_unix: Some(2_000),
            }))
        }
    }

    struct CustomAdmission;
    #[async_trait]
    impl WorkerAdmissionPolicy for CustomAdmission {
        fn max_online_workers(&self) -> Option<usize> {
            Some(8)
        }

        async fn evaluate_connect(
            &self,
            _request: &WorkerAdmissionRequest,
        ) -> Result<(), WorkerAdmissionRejection> {
            Ok(())
        }
    }

    let sweep_hook = Arc::new(CustomSweepHook {
        short_calls: AtomicU64::new(0),
        retention_calls: AtomicU64::new(0),
    });

    struct TestFactory(Arc<CustomSweepHook>);
    #[async_trait]
    impl GatewayExtension for TestFactory {
        async fn install(
            &self,
            _: &Gateway,
            extensions: &mut GatewayExtensions,
        ) -> anyhow::Result<()> {
            extensions.worker_delete_guards.push(Arc::new(CustomGuard));
            extensions.maintenance_sweep_hooks.push(self.0.clone());
            extensions.worker_entitlement_provider = Some(Arc::new(CustomEntitlement));
            extensions.worker_admission_policy = Some(Arc::new(CustomAdmission));
            Ok(())
        }
    }

    let dir = tempfile::tempdir()?;
    let config = GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };

    let prepared = Gateway::prepare(config.clone()).await?;
    let gateway = prepared
        .start_with_extensions(vec![Arc::new(TestFactory(sweep_hook.clone()))])
        .await?;

    let first_instance_id = gateway.instance_id().to_owned();
    assert!(!first_instance_id.is_empty());
    assert_ne!(first_instance_id, gateway.client_installation_id.as_ref());
    assert_eq!(
        gateway.worker_admission_policy().max_online_workers(),
        Some(8)
    );

    // Seed expired short-lived worker artifacts + an ephemeral transfer file + expired terminal job.
    let worker = gateway
        .storage
        .workers()
        .create_worker(CreateWorker {
            deployment_mode: DeploymentMode::Remote,
            name: "Sweep Target".to_owned(),
            notes: String::new(),
            tags: Vec::new(),
            admin_state: WorkerAdminState::Pending,
            node_policy: NodePolicy::default(),
            cost_config_json: None,
        })
        .await?;
    let eph_dir = dir.path().join("artifacts").join("worker-ephemeral");
    tokio::fs::create_dir_all(&eph_dir).await?;
    let eph_path = eph_dir.join("expired-sweep.wav");
    tokio::fs::write(&eph_path, b"wav").await?;

    let token = gateway
        .storage
        .workers()
        .issue_enrollment_token(&worker.id, 1_000, 1_000_000)
        .await?;
    let _grant = gateway
        .storage
        .workers()
        .issue_transfer_grant(
            IssueTransferGrant::Download {
                worker_id: worker.id.clone(),
                task_id: "t-sweep".to_owned(),
                principal: None,
                source: DownloadTransferSource::EphemeralFile {
                    ephemeral_key: "expired-sweep.wav".to_owned(),
                },
                ttl_ms: 1_000,
            },
            1_000_000,
        )
        .await?;
    let job = gateway
        .storage
        .workers()
        .create_download_job(
            CreateWorkerModelDownloadJob {
                worker_id: worker.id.clone(),
                engine_id: "llama.cpp".to_owned(),
                worker_model_id: "sweep-model".to_owned(),
                request_spec_json: serde_json::json!({ "repo": "org/model" }),
                total_bytes: 100,
                selected_mirror: None,
            },
            1_000_000,
        )
        .await?;
    gateway
        .storage
        .workers()
        .transition_download_job(
            &job.id,
            TransitionDownloadJob {
                expected_statuses: vec![WorkerDownloadJobStatus::Queued],
                next_status: WorkerDownloadJobStatus::Cancelled,
                stage: None,
                downloaded_bytes: None,
                total_bytes: None,
                selected_mirror: None,
                increment_retry_count: false,
                error_code: None,
                error_message: None,
            },
            1_001_000,
        )
        .await?;

    // Short-lived sweep deletes expired token, grant, orphan ephemeral file, and invokes hook.
    let short_now = 1_005_000;
    gateway.run_short_lived_worker_sweep_at(short_now).await?;
    assert!(sweep_hook.short_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        gateway
            .storage
            .workers()
            .list_enrollment_tokens(&worker.id)
            .await?
            .is_empty(),
        "expired enrollment token must be swept"
    );
    assert!(
        gateway
            .storage
            .workers()
            .get_transfer_grant_by_hash(&token.record.token_hash)
            .await?
            .is_none()
    );
    assert!(
        !eph_path.exists(),
        "orphan ephemeral file must be removed when expired transfer grant is swept"
    );

    // Retention sweep deletes terminal download jobs past retention window and invokes hook.
    let retention_ms = i64::try_from(gateway.retention().window().as_millis()).unwrap();
    gateway
        .run_retention_worker_sweep_at(1_001_000 + retention_ms + 1_000)
        .await?;
    assert!(sweep_hook.retention_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        gateway
            .storage
            .workers()
            .get_download_job(&job.id)
            .await?
            .is_none(),
        "terminal download job past retention must be swept"
    );

    // Custom delete guard blocks delete with ResourceInUseError.
    let guard = gateway.worker_delete_guard();
    assert!(
        gateway
            .storage
            .workers()
            .delete_worker(&worker.id, guard.as_ref())
            .await
            .is_err()
    );

    gateway.shutdown().await;

    // Reopening from the same SQLite database preserves instance_id identically.
    let reopened = Gateway::new(config).await?;
    assert_eq!(reopened.instance_id(), first_instance_id);
    reopened.shutdown().await;
    Ok(())
}
