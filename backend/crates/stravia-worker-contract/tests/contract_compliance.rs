use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use stravia_worker_contract::{
    AcceleratorBackend, ActiveDownloadJobSnapshot, ActiveExtSessionSummary, AudioFormat,
    CapabilitySlot, CapacityUpdate, ComponentDrainMode, ComponentFinished, ComponentId,
    ComponentInstall, ComponentInstallSource, ComponentOutcome, ComponentPreflight,
    ComponentPreflightResult, ComponentProgress, ComponentProgressStage, ComponentUninstall,
    ControlFrameError, CredentialRotate, CredentialRotated, DeviceId, DownloadJobState,
    DrainNotice, EXIT_CODE_PROTOCOL_INCOMPATIBLE, EffectiveEntitlementBundle, EnrollResponse,
    EntitlementUpdate, ExtCancel, ExtEvent, ExtOutcome, ExtRequest, ExtResponse, ExtSessionId,
    FileChecksum, GpuDeviceSnapshot, GpuDeviceTelemetry, HardwareSnapshot, Heartbeat, Hello,
    HelloAck, HelloRejectCode, HubFileEntry, HubGatedCredential, HubKind, HubRepoSummary,
    HubResolveOutcome, HubResolveQuery, HubResolveRequest, HubResolveResponse,
    InstalledComponentSnapshot, InstalledEngineRuntimeSnapshot, InstanceId, InventoryUpdate, JobId,
    LocalModelCandidate, MAX_CONTROL_FRAME_BYTES, MirrorCandidate, MirrorPreference,
    ModelCapabilityMetadata, ModelDeleteRequest, ModelDeleteResponse, ModelDownloadAck,
    ModelDownloadCancel, ModelDownloadFile, ModelDownloadFinished, ModelDownloadOutcome,
    ModelDownloadPause, ModelDownloadProgress, ModelDownloadResume, ModelDownloadStage,
    ModelDownloadStart, ModelImportLocalRequest, ModelImportLocalResponse, ModelInstallState,
    ModelLicenseClass, ModelProbeLocalRequest, ModelProbeLocalResponse, ModelPurposeKind,
    ModelSourceKind, ModelSourceMetadata, NegotiatedProtocol, NodePolicy, NodeSnapshot,
    OfficialGrantEnvelope, OpenStream, OpenStreamAck, OpenStreamRejected, OutboundProxyPolicy,
    PayloadEncoding, PlatformProcessId, PlatformToWorkerMessage, PreflightCheck, PreflightSeverity,
    ProtocolNegotiationError, ProtocolVersion, REDACTED_PLACEHOLDER, ReconcileDirectives,
    RedactedSecret, RequestId, RuntimeId, RuntimeSnapshot, ServerGoingAway, StorageGcRequest,
    StorageGcResponse, StorageSnapshot, StreamId, TaskAck, TaskCancel, TaskCancelReason, TaskError,
    TaskErrorCategory, TaskErrorCode, TaskFinished, TaskId, TaskOutcome, TaskPayload, TaskProgress,
    TaskProgressStage, TaskResultOutput, TaskSubmit, TaskUsageMetrics, TelemetrySnapshot,
    TranscriptStreamEvent, TransferAuthMode, TransferGrant, TransferMethod, TtsTaskPayload,
    UploadReceipt, UpstreamCompanionArchive, WorkerCapability, WorkerEngineId, WorkerId,
    WorkerModelId, WorkerModelSnapshot, WorkerToPlatformMessage, decode_control_frame,
    decode_platform_message, decode_worker_message, encode_control_frame, encode_platform_message,
    encode_worker_message, negotiate_protocol,
};

fn sample_model_snapshot() -> WorkerModelSnapshot {
    WorkerModelSnapshot {
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
        install_state: ModelInstallState::Ready,
        capabilities: ModelCapabilityMetadata {
            supported_purposes: vec![ModelPurposeKind::AudioSpeech],
            supports_streaming: true,
            supports_timestamps: false,
            supports_word_timestamps: false,
            supports_diarization: false,
            supports_instructions: true,
            supports_speed: true,
            supports_logprobs: false,
            languages: vec!["en".to_string(), "zh".to_string()],
            builtin_voices: vec!["af_heart".to_string()],
            default_voice: Some("af_heart".to_string()),
            sample_rate_hz: Some(24_000),
            estimated_vram_bytes: Some(512 * 1024 * 1024),
            extra: Some(json!({ "quant": "q8_0" })),
        },
        disk_bytes: 96_000_000,
        shared_blob_bytes: Some(12_000_000),
        source: Some(ModelSourceMetadata {
            source_kind: ModelSourceKind::EngineSpec,
            source_repo: Some("example-org/kokoro-82m".to_string()),
            source_revision: Some("main".to_string()),
            license_id: Some("Apache-2.0".to_string()),
            license_class: Some(ModelLicenseClass::CommercialAllowed),
            gated: false,
            manifest_digest: Some("sha256:abcd".to_string()),
        }),
    }
}

fn sample_node_snapshot() -> NodeSnapshot {
    NodeSnapshot {
        hardware: HardwareSnapshot {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            hostname: Some("worker-node-01".to_string()),
            cpu_model: "AMD EPYC 9354".to_string(),
            cpu_cores: 32,
            total_memory_bytes: 64 * 1024 * 1024 * 1024,
            available_memory_bytes: 48 * 1024 * 1024 * 1024,
            gpu_devices: vec![GpuDeviceSnapshot {
                device_id: DeviceId::new("cuda:0"),
                vendor: "nvidia".to_string(),
                name: "RTX 4090".to_string(),
                backend: AcceleratorBackend::Cuda,
                total_vram_bytes: 24 * 1024 * 1024 * 1024,
                free_vram_bytes: 20 * 1024 * 1024 * 1024,
                driver_version: Some("560.35".to_string()),
                unified_memory: false,
            }],
            storage: StorageSnapshot {
                runtime_root_total_bytes: 500 * 1024 * 1024 * 1024,
                runtime_root_available_bytes: 320 * 1024 * 1024 * 1024,
                state_dir_available_bytes: Some(100 * 1024 * 1024 * 1024),
            },
        },
        runtime: RuntimeSnapshot {
            worker_software_version: "1.0.0".to_string(),
            protocol_version: ProtocolVersion::CURRENT,
            supported_features: vec![
                "binary_streams".to_string(),
                "transfer_grants".to_string(),
                "extension_channel".to_string(),
            ],
            installed_components: vec![InstalledComponentSnapshot {
                component_id: ComponentId::new("engine-audio"),
                version: "0.4.2".to_string(),
                variant: Some("cuda12".to_string()),
                active: true,
                disk_bytes: Some(128 * 1024 * 1024),
            }],
            installed_engines: vec![InstalledEngineRuntimeSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                version: "0.4.2".to_string(),
                variant: "cuda12".to_string(),
                abi_version: Some("1".to_string()),
                source_sha256: Some("deadbeef".to_string()),
                supported_backends: vec![AcceleratorBackend::Cuda, AcceleratorBackend::Cpu],
                disk_bytes: Some(64 * 1024 * 1024),
            }],
        },
        models: vec![sample_model_snapshot()],
        capability_slots: vec![CapabilitySlot {
            capability: WorkerCapability::Tts,
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
            total_slots: 4,
            used_slots: 1,
            available_slots: 3,
            loaded_models: vec![WorkerModelId::new("audiocpp/kokoro_82m_q8_0")],
        }],
        available_capabilities: vec![WorkerCapability::Tts, WorkerCapability::Stt],
    }
}

fn sample_entitlement_bundle(proxy_secret: &str, grant_secret: &str) -> EffectiveEntitlementBundle {
    let mut extension_policies = BTreeMap::new();
    extension_policies.insert("example.ext.v1".to_string(), json!({ "max_tabs": 4 }));

    EffectiveEntitlementBundle {
        generation: 7,
        node_policy: NodePolicy {
            disabled_capabilities: vec![WorkerCapability::ImageGeneration],
            allowed_capabilities: Some(vec![WorkerCapability::Tts, WorkerCapability::Stt]),
            max_vram_mb: Some(16_384),
            max_concurrent_sessions: Some(8),
            max_concurrent_tasks: Some(16),
            max_download_bytes_per_sec: Some(50 * 1024 * 1024),
            idle_unload_secs: Some(300),
            keep_warm: Some(true),
            keep_warm_models: vec![WorkerModelId::new("audiocpp/kokoro_82m_q8_0")],
            proxy_override: Some(OutboundProxyPolicy::Explicit {
                url: RedactedSecret::new(proxy_secret),
                no_proxy: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            }),
            extension_policies,
        },
        official_grant: Some(OfficialGrantEnvelope {
            format: "stravia2".to_string(),
            token: RedactedSecret::new(grant_secret),
            issued_at_unix: Some(1_735_689_600),
            expires_at_unix: Some(1_738_281_600),
        }),
    }
}

#[test]
fn control_handshake_reconcile_and_ops_messages_roundtrip() {
    let hello = Hello {
        protocol_version: ProtocolVersion::CURRENT,
        supported_features: vec![
            "binary_streams".to_string(),
            "model_download".to_string(),
            "future_ext_v2".to_string(),
        ],
        worker_software_version: "1.0.0".to_string(),
        runtime_id: RuntimeId::new("rt-01960000-0000-7000-8000-000000000001"),
        snapshot: sample_node_snapshot(),
        active_task_ids: vec![TaskId::new("task-active-1")],
        completed_unacked_task_ids: vec![TaskId::new("task-done-2")],
        active_ext_sessions: vec![ActiveExtSessionSummary {
            namespace: "example.ext.v1".to_string(),
            session_id: ExtSessionId::new("ext-sess-1"),
            metadata: Some(json!({ "role": "primary" })),
        }],
        active_download_jobs: vec![ActiveDownloadJobSnapshot {
            job_id: JobId::new("job-dl-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("hf/example/voice@q8"),
            state: DownloadJobState::Running,
            stage: Some(ModelDownloadStage::Downloading),
            downloaded_bytes: 1024,
            total_bytes: 4096,
            selected_mirror: Some("official".to_string()),
        }],
    };
    let hello_json = serde_json::to_value(&hello).unwrap();
    assert_eq!(serde_json::from_value::<Hello>(hello_json).unwrap(), hello);

    let accepted = HelloAck::Accepted {
        negotiated_minor: 0,
        enabled_features: vec!["binary_streams".to_string(), "model_download".to_string()],
        instance_id: InstanceId::new("inst-01"),
        platform_process_id: PlatformProcessId::new("pproc-01"),
        entitlement: Box::new(sample_entitlement_bundle(
            "http://proxyuser:proxypass@proxy.internal:8080",
            "stravia2.secret-grant-token",
        )),
        reconcile: Box::new(ReconcileDirectives {
            retain_task_ids: vec![TaskId::new("task-active-1")],
            resend_completed_task_ids: vec![TaskId::new("task-done-2")],
            cancel_task_ids: vec![TaskId::new("task-stale-3")],
            retain_ext_sessions: vec![ExtSessionId::new("ext-sess-1")],
            terminate_ext_sessions: vec![ExtSessionId::new("ext-sess-old")],
            resume_download_job_ids: vec![JobId::new("job-dl-1")],
            resend_completed_download_job_ids: vec![JobId::new("job-dl-done-2")],
            cancel_download_job_ids: vec![JobId::new("job-dl-old")],
        }),
    };
    let accepted_json = serde_json::to_value(&accepted).unwrap();
    assert_eq!(accepted_json["status"], "accepted");
    assert_eq!(
        serde_json::from_value::<HelloAck>(accepted_json).unwrap(),
        accepted
    );

    let rejected = HelloAck::Rejected {
        code: HelloRejectCode::ProtocolVersionMismatch,
        message: "major version 2 unsupported".to_string(),
        platform_protocol_version: ProtocolVersion::new(1, 3),
        retryable: false,
    };
    let rejected_json = serde_json::to_value(&rejected).unwrap();
    assert_eq!(rejected_json["status"], "rejected");
    assert_eq!(
        serde_json::from_value::<HelloAck>(rejected_json).unwrap(),
        rejected
    );

    let heartbeat = Heartbeat {
        seq: 42,
        telemetry: Some(TelemetrySnapshot {
            gpu_devices: vec![GpuDeviceTelemetry {
                device_id: DeviceId::new("cuda:0"),
                used_vram_bytes: 4 * 1024 * 1024 * 1024,
                free_vram_bytes: 20 * 1024 * 1024 * 1024,
                utilization_percent: Some(35),
                temperature_celsius: Some(58),
            }],
            active_tasks: 2,
            queued_tasks: 1,
            active_downloads: 1,
            runtime_root_available_bytes: Some(300 * 1024 * 1024 * 1024),
            available_memory_bytes: Some(40 * 1024 * 1024 * 1024),
        }),
    };
    assert_eq!(
        serde_json::from_value::<Heartbeat>(serde_json::to_value(&heartbeat).unwrap()).unwrap(),
        heartbeat
    );

    let cap_update = CapacityUpdate {
        seq: 9,
        capability_slots: sample_node_snapshot().capability_slots,
    };
    assert_eq!(
        serde_json::from_value::<CapacityUpdate>(serde_json::to_value(&cap_update).unwrap())
            .unwrap(),
        cap_update
    );

    let inv_update = InventoryUpdate {
        seq: 10,
        installed_components: sample_node_snapshot().runtime.installed_components,
        installed_engines: sample_node_snapshot().runtime.installed_engines,
        models: sample_node_snapshot().models,
        available_capabilities: sample_node_snapshot().available_capabilities,
    };
    assert_eq!(
        serde_json::from_value::<InventoryUpdate>(serde_json::to_value(&inv_update).unwrap())
            .unwrap(),
        inv_update
    );

    let ent_update = EntitlementUpdate {
        entitlement: sample_entitlement_bundle(
            "http://u:p@proxy.internal:8080",
            "stravia2.secret-grant-2",
        ),
    };
    assert_eq!(
        serde_json::from_value::<EntitlementUpdate>(serde_json::to_value(&ent_update).unwrap())
            .unwrap(),
        ent_update
    );

    let secret_cred = "swk_super_secret_rotated_credential_999";
    let rotate = CredentialRotate {
        new_key_id: "key-2026-12".to_string(),
        new_credential: RedactedSecret::new(secret_cred),
        grace_period_secs: 300,
    };
    let rotate_dbg = format!("{rotate:?}");
    let rotate_disp = format!("{rotate}");
    assert!(!rotate_dbg.contains(secret_cred));
    assert!(!rotate_disp.contains(secret_cred));
    assert!(rotate_dbg.contains(REDACTED_PLACEHOLDER));
    assert!(rotate_disp.contains(REDACTED_PLACEHOLDER));
    assert_eq!(
        serde_json::from_value::<CredentialRotate>(serde_json::to_value(&rotate).unwrap()).unwrap(),
        rotate
    );

    let rotated = CredentialRotated {
        key_id: "key-2026-12".to_string(),
    };
    assert_eq!(
        serde_json::from_value::<CredentialRotated>(serde_json::to_value(&rotated).unwrap())
            .unwrap(),
        rotated
    );

    let drain = DrainNotice {
        draining: true,
        reason: Some("scheduled maintenance".to_string()),
    };
    assert_eq!(
        serde_json::from_value::<DrainNotice>(serde_json::to_value(&drain).unwrap()).unwrap(),
        drain
    );

    let going_away = ServerGoingAway {
        reconnect_after_ms: 2_500,
        reason: Some("rolling platform restart".to_string()),
    };
    assert_eq!(
        serde_json::from_value::<ServerGoingAway>(serde_json::to_value(&going_away).unwrap())
            .unwrap(),
        going_away
    );
}

fn expected_platform_message_tag(msg: &PlatformToWorkerMessage) -> &'static str {
    match msg {
        PlatformToWorkerMessage::HelloAck(_) => "hello_ack",
        PlatformToWorkerMessage::Heartbeat(_) => "heartbeat",
        PlatformToWorkerMessage::EntitlementUpdate(_) => "entitlement_update",
        PlatformToWorkerMessage::CredentialRotate(_) => "credential_rotate",
        PlatformToWorkerMessage::DrainNotice(_) => "drain_notice",
        PlatformToWorkerMessage::ServerGoingAway(_) => "server_going_away",
        PlatformToWorkerMessage::OpenStream(_) => "open_stream",
        PlatformToWorkerMessage::TaskSubmit(_) => "task_submit",
        PlatformToWorkerMessage::TaskCancel(_) => "task_cancel",
        PlatformToWorkerMessage::TaskAck(_) => "task_ack",
        PlatformToWorkerMessage::ComponentPreflight(_) => "component_preflight",
        PlatformToWorkerMessage::ComponentInstall(_) => "component_install",
        PlatformToWorkerMessage::ComponentUninstall(_) => "component_uninstall",
        PlatformToWorkerMessage::ExtRequest(_) => "ext_request",
        PlatformToWorkerMessage::ExtCancel(_) => "ext_cancel",
        PlatformToWorkerMessage::HubResolveRequest(_) => "hub_resolve_request",
        PlatformToWorkerMessage::ModelDownloadStart(_) => "model_download_start",
        PlatformToWorkerMessage::ModelDownloadPause(_) => "model_download_pause",
        PlatformToWorkerMessage::ModelDownloadResume(_) => "model_download_resume",
        PlatformToWorkerMessage::ModelDownloadCancel(_) => "model_download_cancel",
        PlatformToWorkerMessage::ModelDownloadAck(_) => "model_download_ack",
        PlatformToWorkerMessage::ModelDeleteRequest(_) => "model_delete_request",
        PlatformToWorkerMessage::ModelProbeLocalRequest(_) => "model_probe_local_request",
        PlatformToWorkerMessage::ModelImportLocalRequest(_) => "model_import_local_request",
        PlatformToWorkerMessage::StorageGcRequest(_) => "storage_gc_request",
    }
}

fn expected_worker_message_tag(msg: &WorkerToPlatformMessage) -> &'static str {
    match msg {
        WorkerToPlatformMessage::Hello(_) => "hello",
        WorkerToPlatformMessage::Heartbeat(_) => "heartbeat",
        WorkerToPlatformMessage::CapacityUpdate(_) => "capacity_update",
        WorkerToPlatformMessage::InventoryUpdate(_) => "inventory_update",
        WorkerToPlatformMessage::CredentialRotated(_) => "credential_rotated",
        WorkerToPlatformMessage::OpenStreamAck(_) => "open_stream_ack",
        WorkerToPlatformMessage::OpenStreamRejected(_) => "open_stream_rejected",
        WorkerToPlatformMessage::TaskProgress(_) => "task_progress",
        WorkerToPlatformMessage::TaskFinished(_) => "task_finished",
        WorkerToPlatformMessage::ComponentPreflightResult(_) => "component_preflight_result",
        WorkerToPlatformMessage::ComponentProgress(_) => "component_progress",
        WorkerToPlatformMessage::ComponentFinished(_) => "component_finished",
        WorkerToPlatformMessage::ExtResponse(_) => "ext_response",
        WorkerToPlatformMessage::ExtEvent(_) => "ext_event",
        WorkerToPlatformMessage::HubResolveResponse(_) => "hub_resolve_response",
        WorkerToPlatformMessage::ModelDownloadProgress(_) => "model_download_progress",
        WorkerToPlatformMessage::ModelDownloadFinished(_) => "model_download_finished",
        WorkerToPlatformMessage::ModelDeleteResponse(_) => "model_delete_response",
        WorkerToPlatformMessage::ModelProbeLocalResponse(_) => "model_probe_local_response",
        WorkerToPlatformMessage::ModelImportLocalResponse(_) => "model_import_local_response",
        WorkerToPlatformMessage::StorageGcResponse(_) => "storage_gc_response",
    }
}

fn sample_bearer_grant() -> TransferGrant {
    TransferGrant {
        url: "/worker/v1/transfers/tr_tok_0196_secret".to_string(),
        method: TransferMethod::Get,
        auth_mode: TransferAuthMode::WorkerBearer,
        expires_in_ms: 900_000,
        expires_at_unix_ms: Some(1_735_689_600_000),
        expected_sha256: Some("0123456789abcdef".to_string()),
        max_bytes: Some(25 * 1024 * 1024),
        allowed_mime_prefixes: vec!["audio/".to_string()],
    }
}

#[test]
fn platform_to_worker_envelope_all_25_variants_roundtrip() {
    let mut task_grants = BTreeMap::new();
    task_grants.insert("output".to_string(), sample_bearer_grant());

    let mut ext_grants = BTreeMap::new();
    ext_grants.insert("upload".to_string(), sample_bearer_grant());

    let messages: Vec<PlatformToWorkerMessage> = vec![
        PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Accepted {
            negotiated_minor: 0,
            enabled_features: vec!["binary_streams".to_string(), "transfer_grants".to_string()],
            instance_id: InstanceId::new("inst-01"),
            platform_process_id: PlatformProcessId::new("pproc-01"),
            entitlement: Box::new(sample_entitlement_bundle(
                "http://user:pass@proxy.local:8080",
                "stravia2.official-token",
            )),
            reconcile: Box::new(ReconcileDirectives {
                retain_task_ids: vec![TaskId::new("t-retain")],
                resend_completed_task_ids: vec![TaskId::new("t-resend")],
                cancel_task_ids: vec![TaskId::new("t-cancel")],
                retain_ext_sessions: vec![ExtSessionId::new("ext-retain")],
                terminate_ext_sessions: vec![ExtSessionId::new("ext-term")],
                resume_download_job_ids: vec![JobId::new("dl-resume")],
                resend_completed_download_job_ids: vec![JobId::new("dl-resend")],
                cancel_download_job_ids: vec![JobId::new("dl-cancel")],
            }),
        })),
        PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Rejected {
            code: HelloRejectCode::WorkerRevoked,
            message: "worker credential has been revoked".to_string(),
            platform_protocol_version: ProtocolVersion::CURRENT,
            retryable: false,
        })),
        PlatformToWorkerMessage::Heartbeat(Heartbeat {
            seq: 1,
            telemetry: None,
        }),
        PlatformToWorkerMessage::EntitlementUpdate(Box::new(EntitlementUpdate {
            entitlement: sample_entitlement_bundle(
                "http://user:pass@proxy.local:8080",
                "stravia2.updated-token",
            ),
        })),
        PlatformToWorkerMessage::CredentialRotate(CredentialRotate {
            new_key_id: "key-2".to_string(),
            new_credential: RedactedSecret::new("swk_rotated_token_xyz"),
            grace_period_secs: 300,
        }),
        PlatformToWorkerMessage::DrainNotice(DrainNotice {
            draining: true,
            reason: Some("node maintenance".to_string()),
        }),
        PlatformToWorkerMessage::ServerGoingAway(ServerGoingAway {
            reconnect_after_ms: 5_000,
            reason: Some("graceful upgrade".to_string()),
        }),
        PlatformToWorkerMessage::OpenStream(OpenStream {
            stream_id: StreamId::new("st-01"),
            namespace: "core.tts".to_string(),
            stream_path: "/worker/v1/streams/st_tok_secret_01".to_string(),
            expires_in_ms: 30_000,
            task_id: Some(TaskId::new("task-01")),
            params: Some(json!({ "codec": "mp3" })),
        }),
        PlatformToWorkerMessage::TaskSubmit(Box::new(TaskSubmit {
            task_id: TaskId::new("task-01"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            timeout_ms: 60_000,
            transfer_grants: task_grants,
            stream_id: Some(StreamId::new("st-01")),
            payload: TaskPayload::Tts(TtsTaskPayload {
                text: "hello worker".to_string(),
                voice: "af_heart".to_string(),
                instructions: Some("calm tone".to_string()),
                speed: Some(1.0),
                response_format: AudioFormat::Mp3,
                stream: true,
                engine_params: Some(json!({ "threads": 4 })),
            }),
        })),
        PlatformToWorkerMessage::TaskCancel(TaskCancel {
            task_id: TaskId::new("task-01"),
            reason: TaskCancelReason::CallerDisconnected,
        }),
        PlatformToWorkerMessage::TaskAck(TaskAck {
            task_id: TaskId::new("task-01"),
        }),
        PlatformToWorkerMessage::ComponentPreflight(ComponentPreflight {
            request_id: RequestId::new("req-pf-1"),
            component_id: ComponentId::new("engine-audio"),
            variant: Some("cuda12".to_string()),
            version: Some("0.5.0".to_string()),
            required_disk_bytes: Some(256 * 1024 * 1024),
        }),
        PlatformToWorkerMessage::ComponentInstall(Box::new(ComponentInstall {
            job_id: JobId::new("job-comp-1"),
            component_id: ComponentId::new("engine-audio"),
            version: "0.5.0".to_string(),
            variant: Some("cuda12".to_string()),
            source: ComponentInstallSource::UpstreamRelease {
                download_urls: vec!["https://releases.example.com/engine-audio.tar.gz".to_string()],
                expected_sha256: "aaaaaaaaaaaaaaaa".to_string(),
                companion: Some(UpstreamCompanionArchive {
                    download_urls: vec![
                        "https://updates.example.com/audio-cpp/specs-bundle.json".to_string(),
                    ],
                    expected_sha256: "cccccccccccccccc".to_string(),
                }),
                expected_abi_major: Some(1),
                accelerator_credential: Some(RedactedSecret::new("acc_secret_key")),
            },
            drain_mode: ComponentDrainMode::Graceful,
        })),
        PlatformToWorkerMessage::ComponentUninstall(ComponentUninstall {
            job_id: JobId::new("job-comp-2"),
            component_id: ComponentId::new("engine-audio"),
            drain_mode: ComponentDrainMode::Force,
        }),
        PlatformToWorkerMessage::ExtRequest(Box::new(ExtRequest {
            request_id: RequestId::new("req-ext-1"),
            namespace: "example.ext.v1".to_string(),
            op: "ping".to_string(),
            timeout_ms: 15_000,
            payload: json!({ "echo": "hello" }),
            transfer_grants: ext_grants,
        })),
        PlatformToWorkerMessage::ExtCancel(ExtCancel {
            request_id: RequestId::new("req-ext-1"),
            namespace: "example.ext.v1".to_string(),
            reason: TaskCancelReason::ExecutionTimeout,
        }),
        PlatformToWorkerMessage::HubResolveRequest(Box::new(HubResolveRequest {
            request_id: RequestId::new("req-hub-1"),
            hub: HubKind::HuggingFace,
            endpoint_base_url: None,
            query: HubResolveQuery::InspectRepo {
                repo_id: "example-org/kokoro-82m".to_string(),
                revision: Some("main".to_string()),
                include_readme: true,
            },
            gated_credential: Some(HubGatedCredential {
                token: RedactedSecret::new("hf_secret_resolve_token"),
                allowed_official_hosts: vec!["huggingface.co".to_string()],
            }),
            timeout_ms: 20_000,
        })),
        PlatformToWorkerMessage::ModelDownloadStart(Box::new(ModelDownloadStart {
            job_id: JobId::new("job-dl-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("hf/example-org/kokoro-82m@q8"),
            files: vec![ModelDownloadFile {
                file_key: "model.gguf".to_string(),
                size_bytes: 96_000_000,
                checksum: FileChecksum::Sha256 {
                    sha256: "bbbbbbbbbbbbbbbb".to_string(),
                },
                candidate_urls: vec![
                    "https://huggingface.co/example-org/kokoro-82m/resolve/main/model.gguf"
                        .to_string(),
                ],
                hub_path: Some("model.gguf".to_string()),
            }],
            mirror_preference: MirrorPreference::Auto,
            candidate_mirrors: vec![MirrorCandidate {
                name: "official".to_string(),
                base_url: "https://huggingface.co".to_string(),
                official: true,
                mapped_repo_id: None,
            }],
            concurrency: Some(4),
            max_download_bytes_per_sec: Some(10 * 1024 * 1024),
            gated_credential: Some(HubGatedCredential {
                token: RedactedSecret::new("hf_secret_download_token"),
                allowed_official_hosts: vec!["huggingface.co".to_string()],
            }),
            source_metadata: sample_model_snapshot().source,
        })),
        PlatformToWorkerMessage::ModelDownloadPause(ModelDownloadPause {
            job_id: JobId::new("job-dl-1"),
        }),
        PlatformToWorkerMessage::ModelDownloadResume(ModelDownloadResume {
            job_id: JobId::new("job-dl-1"),
        }),
        PlatformToWorkerMessage::ModelDownloadCancel(ModelDownloadCancel {
            job_id: JobId::new("job-dl-1"),
            cleanup_staging: true,
        }),
        PlatformToWorkerMessage::ModelDownloadAck(ModelDownloadAck {
            job_id: JobId::new("job-dl-1"),
        }),
        PlatformToWorkerMessage::ModelDeleteRequest(ModelDeleteRequest {
            request_id: RequestId::new("req-del-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            run_gc: true,
        }),
        PlatformToWorkerMessage::ModelProbeLocalRequest(ModelProbeLocalRequest {
            request_id: RequestId::new("req-probe-1"),
            path: "/var/lib/models".to_string(),
            engine_id: Some(WorkerEngineId::new("audio.cpp")),
        }),
        PlatformToWorkerMessage::ModelImportLocalRequest(ModelImportLocalRequest {
            request_id: RequestId::new("req-import-1"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("local/kokoro-custom"),
            source_paths: vec!["/var/lib/models/kokoro.gguf".to_string()],
            copy_into_pool: true,
        }),
        PlatformToWorkerMessage::StorageGcRequest(StorageGcRequest {
            request_id: RequestId::new("req-gc-1"),
            dry_run: false,
            prune_stale_staging: true,
        }),
    ];

    assert_eq!(
        messages.len(),
        26,
        "25 variants including both HelloAck arms"
    );

    let mut seen_tags = BTreeSet::new();
    for msg in &messages {
        let expected_tag = expected_platform_message_tag(msg);
        seen_tags.insert(expected_tag);

        let value = serde_json::to_value(msg).unwrap();
        assert_eq!(value["type"], expected_tag);
        assert!(
            value.get("data").is_some(),
            "missing data field for {expected_tag}"
        );

        let encoded = encode_platform_message(msg).unwrap();
        let decoded = decode_platform_message(&encoded).unwrap();
        assert_eq!(&decoded, msg, "round-trip mismatch for {expected_tag}");
    }

    assert_eq!(seen_tags.len(), 25);
}

#[test]
fn worker_to_platform_envelope_all_21_variants_roundtrip() {
    let snapshot = sample_node_snapshot();
    let model = sample_model_snapshot();

    let messages: Vec<WorkerToPlatformMessage> = vec![
        WorkerToPlatformMessage::Hello(Box::new(Hello {
            protocol_version: ProtocolVersion::CURRENT,
            supported_features: vec!["binary_streams".to_string()],
            worker_software_version: "1.0.0".to_string(),
            runtime_id: RuntimeId::new("rt-01"),
            snapshot: snapshot.clone(),
            active_task_ids: vec![TaskId::new("task-1")],
            completed_unacked_task_ids: vec![TaskId::new("task-2")],
            active_ext_sessions: vec![ActiveExtSessionSummary {
                namespace: "example.ext.v1".to_string(),
                session_id: ExtSessionId::new("ext-1"),
                metadata: None,
            }],
            active_download_jobs: vec![ActiveDownloadJobSnapshot {
                job_id: JobId::new("job-dl-1"),
                engine_id: WorkerEngineId::new("audio.cpp"),
                worker_model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
                state: DownloadJobState::Running,
                stage: Some(ModelDownloadStage::Downloading),
                downloaded_bytes: 512,
                total_bytes: 1024,
                selected_mirror: Some("official".to_string()),
            }],
        })),
        WorkerToPlatformMessage::Heartbeat(Heartbeat {
            seq: 2,
            telemetry: Some(TelemetrySnapshot {
                gpu_devices: vec![GpuDeviceTelemetry {
                    device_id: DeviceId::new("cuda:0"),
                    used_vram_bytes: 2 * 1024 * 1024 * 1024,
                    free_vram_bytes: 22 * 1024 * 1024 * 1024,
                    utilization_percent: Some(15),
                    temperature_celsius: Some(50),
                }],
                active_tasks: 1,
                queued_tasks: 0,
                active_downloads: 0,
                runtime_root_available_bytes: Some(200 * 1024 * 1024 * 1024),
                available_memory_bytes: Some(32 * 1024 * 1024 * 1024),
            }),
        }),
        WorkerToPlatformMessage::CapacityUpdate(CapacityUpdate {
            seq: 3,
            capability_slots: snapshot.capability_slots.clone(),
        }),
        WorkerToPlatformMessage::InventoryUpdate(Box::new(InventoryUpdate {
            seq: 4,
            installed_components: snapshot.runtime.installed_components.clone(),
            installed_engines: snapshot.runtime.installed_engines.clone(),
            models: snapshot.models.clone(),
            available_capabilities: snapshot.available_capabilities.clone(),
        })),
        WorkerToPlatformMessage::CredentialRotated(CredentialRotated {
            key_id: "key-2".to_string(),
        }),
        WorkerToPlatformMessage::OpenStreamAck(OpenStreamAck {
            stream_id: StreamId::new("st-01"),
        }),
        WorkerToPlatformMessage::OpenStreamRejected(OpenStreamRejected {
            stream_id: StreamId::new("st-02"),
            error: TaskError::new(TaskErrorCode::SlotBusy, "no stream slots free"),
        }),
        WorkerToPlatformMessage::TaskProgress(TaskProgress {
            task_id: TaskId::new("task-01"),
            stage: TaskProgressStage::Running,
            completed: Some(50),
            total: Some(100),
            transcript_event: Some(TranscriptStreamEvent::Delta {
                delta: "hello ".to_string(),
                logprobs: None,
            }),
        }),
        WorkerToPlatformMessage::TaskFinished(Box::new(TaskFinished {
            task_id: TaskId::new("task-01"),
            outcome: TaskOutcome::Succeeded {
                output: TaskResultOutput::UploadReceipt {
                    upload_receipt: UploadReceipt::new("rcpt-01"),
                    content_type: Some("audio/mpeg".to_string()),
                    size_bytes: Some(48_000),
                },
                usage: TaskUsageMetrics {
                    audio_duration_ms: Some(3_000),
                    input_characters: Some(12),
                    image_count: None,
                    compute_duration_ms: Some(180),
                },
            },
        })),
        WorkerToPlatformMessage::ComponentPreflightResult(Box::new(ComponentPreflightResult {
            request_id: RequestId::new("req-pf-1"),
            component_id: ComponentId::new("engine-audio"),
            passed: true,
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            available_disk_bytes: 100 * 1024 * 1024 * 1024,
            detected_backends: vec![AcceleratorBackend::Cuda, AcceleratorBackend::Cpu],
            recommended_variant: Some("cuda12".to_string()),
            checks: vec![PreflightCheck {
                code: "disk_space".to_string(),
                severity: PreflightSeverity::Ok,
                message: "sufficient free space".to_string(),
                remediation: None,
            }],
        })),
        WorkerToPlatformMessage::ComponentProgress(ComponentProgress {
            job_id: JobId::new("job-comp-1"),
            component_id: ComponentId::new("engine-audio"),
            stage: ComponentProgressStage::Downloading,
            downloaded_bytes: 10_000,
            total_bytes: Some(100_000),
            message: Some("fetching archive".to_string()),
        }),
        WorkerToPlatformMessage::ComponentFinished(Box::new(ComponentFinished {
            job_id: JobId::new("job-comp-1"),
            component_id: ComponentId::new("engine-audio"),
            outcome: ComponentOutcome::Installed {
                component: snapshot.runtime.installed_components.first().cloned(),
                engine: snapshot.runtime.installed_engines.first().cloned(),
            },
        })),
        WorkerToPlatformMessage::ExtResponse(Box::new(ExtResponse {
            request_id: RequestId::new("req-ext-1"),
            namespace: "example.ext.v1".to_string(),
            outcome: ExtOutcome::Ok {
                payload: json!({ "pong": true }),
                encoding: Some(PayloadEncoding::Identity),
                compressed_bytes: None,
                decompressed_bytes: None,
            },
        })),
        WorkerToPlatformMessage::ExtEvent(ExtEvent {
            namespace: "example.ext.v1".to_string(),
            event: "session_ready".to_string(),
            session_id: Some(ExtSessionId::new("ext-1")),
            payload: json!({ "ready": true }),
        }),
        WorkerToPlatformMessage::HubResolveResponse(HubResolveResponse {
            request_id: RequestId::new("req-hub-1"),
            outcome: HubResolveOutcome::Ok {
                repos: vec![HubRepoSummary {
                    repo_id: "example-org/kokoro-82m".to_string(),
                    revision: Some("main".to_string()),
                    license_id: Some("Apache-2.0".to_string()),
                    gated: false,
                    tags: vec!["tts".to_string()],
                    downloads: Some(10_000),
                    likes: Some(420),
                    files: vec![HubFileEntry {
                        path: "model.gguf".to_string(),
                        size_bytes: 96_000_000,
                        checksum: Some(FileChecksum::Sha256 {
                            sha256: "bbbbbbbbbbbbbbbb".to_string(),
                        }),
                        lfs: true,
                    }],
                    readme_markdown: Some("# Kokoro".to_string()),
                }],
            },
        }),
        WorkerToPlatformMessage::ModelDownloadProgress(ModelDownloadProgress {
            job_id: JobId::new("job-dl-1"),
            stage: ModelDownloadStage::Downloading,
            downloaded_bytes: 48_000_000,
            total_bytes: 96_000_000,
            bytes_per_sec: Some(12_000_000),
            selected_mirror: Some("official".to_string()),
            completed_files: Some(0),
            total_files: Some(1),
            current_file: Some("model.gguf".to_string()),
        }),
        WorkerToPlatformMessage::ModelDownloadFinished(Box::new(ModelDownloadFinished {
            job_id: JobId::new("job-dl-1"),
            outcome: ModelDownloadOutcome::Completed {
                model: Box::new(model.clone()),
            },
        })),
        WorkerToPlatformMessage::ModelDeleteResponse(ModelDeleteResponse {
            request_id: RequestId::new("req-del-1"),
            deleted: true,
            reclaimed_bytes: 96_000_000,
            error: None,
        }),
        WorkerToPlatformMessage::ModelProbeLocalResponse(ModelProbeLocalResponse {
            request_id: RequestId::new("req-probe-1"),
            candidates: vec![LocalModelCandidate {
                engine_id: WorkerEngineId::new("audio.cpp"),
                suggested_model_id: WorkerModelId::new("local/kokoro-custom"),
                files: vec!["kokoro.gguf".to_string()],
                total_bytes: 96_000_000,
                capabilities: Some(model.capabilities.clone()),
                warnings: vec![],
            }],
            error: None,
        }),
        WorkerToPlatformMessage::ModelImportLocalResponse(ModelImportLocalResponse {
            request_id: RequestId::new("req-import-1"),
            model: Some(Box::new(model)),
            error: None,
        }),
        WorkerToPlatformMessage::StorageGcResponse(StorageGcResponse {
            request_id: RequestId::new("req-gc-1"),
            reclaimed_bytes: 128_000_000,
            removed_blob_count: 5,
            removed_staging_dirs: 2,
            error: None,
        }),
    ];

    assert_eq!(messages.len(), 21);

    let mut seen_tags = BTreeSet::new();
    for msg in &messages {
        let expected_tag = expected_worker_message_tag(msg);
        seen_tags.insert(expected_tag);

        let value = serde_json::to_value(msg).unwrap();
        assert_eq!(value["type"], expected_tag);
        assert!(
            value.get("data").is_some(),
            "missing data field for {expected_tag}"
        );

        let encoded = encode_worker_message(msg).unwrap();
        let decoded = decode_worker_message(&encoded).unwrap();
        assert_eq!(&decoded, msg, "round-trip mismatch for {expected_tag}");
    }

    assert_eq!(seen_tags.len(), 21);
}

fn build_platform_ext_request_with_exact_frame_len(target_len: usize) -> PlatformToWorkerMessage {
    let base = PlatformToWorkerMessage::ExtRequest(Box::new(ExtRequest {
        request_id: RequestId::new("req-boundary"),
        namespace: "example.ext.v1".to_string(),
        op: "blob".to_string(),
        timeout_ms: 5_000,
        payload: json!(""),
        transfer_grants: BTreeMap::new(),
    }));
    let overhead = serde_json::to_string(&base).unwrap().len();
    assert!(target_len >= overhead);
    let pad_len = target_len - overhead;
    PlatformToWorkerMessage::ExtRequest(Box::new(ExtRequest {
        request_id: RequestId::new("req-boundary"),
        namespace: "example.ext.v1".to_string(),
        op: "blob".to_string(),
        timeout_ms: 5_000,
        payload: json!("a".repeat(pad_len)),
        transfer_grants: BTreeMap::new(),
    }))
}

fn build_worker_ext_event_with_exact_frame_len(target_len: usize) -> WorkerToPlatformMessage {
    let base = WorkerToPlatformMessage::ExtEvent(ExtEvent {
        namespace: "example.ext.v1".to_string(),
        event: "blob".to_string(),
        session_id: None,
        payload: json!(""),
    });
    let overhead = serde_json::to_string(&base).unwrap().len();
    assert!(target_len >= overhead);
    let pad_len = target_len - overhead;
    WorkerToPlatformMessage::ExtEvent(ExtEvent {
        namespace: "example.ext.v1".to_string(),
        event: "blob".to_string(),
        session_id: None,
        payload: json!("b".repeat(pad_len)),
    })
}

#[test]
fn control_frame_exact_8mib_boundary_succeeds_encode_and_decode() {
    assert_eq!(MAX_CONTROL_FRAME_BYTES, 8 * 1024 * 1024);

    let platform_msg = build_platform_ext_request_with_exact_frame_len(MAX_CONTROL_FRAME_BYTES);
    let platform_frame = encode_platform_message(&platform_msg).unwrap();
    assert_eq!(platform_frame.len(), MAX_CONTROL_FRAME_BYTES);
    let platform_decoded = decode_platform_message(&platform_frame).unwrap();
    assert_eq!(platform_decoded, platform_msg);

    let worker_msg = build_worker_ext_event_with_exact_frame_len(MAX_CONTROL_FRAME_BYTES);
    let worker_frame = encode_worker_message(&worker_msg).unwrap();
    assert_eq!(worker_frame.len(), MAX_CONTROL_FRAME_BYTES);
    let worker_decoded = decode_worker_message(&worker_frame).unwrap();
    assert_eq!(worker_decoded, worker_msg);

    let generic_frame = encode_control_frame(&worker_msg).unwrap();
    assert_eq!(generic_frame.len(), MAX_CONTROL_FRAME_BYTES);
    let generic_decoded: WorkerToPlatformMessage = decode_control_frame(&generic_frame).unwrap();
    assert_eq!(generic_decoded, worker_msg);
}

#[test]
fn control_frame_8mib_plus_one_fails_encode_and_decode_with_structured_error() {
    let oversized_len = MAX_CONTROL_FRAME_BYTES + 1;

    let platform_msg = build_platform_ext_request_with_exact_frame_len(oversized_len);
    match encode_platform_message(&platform_msg) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert_eq!(actual_bytes, oversized_len);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge on platform encode, got {other:?}"),
    }

    let oversized_platform_wire = serde_json::to_string(&platform_msg).unwrap();
    assert_eq!(oversized_platform_wire.len(), oversized_len);
    match decode_platform_message(&oversized_platform_wire) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert_eq!(actual_bytes, oversized_len);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge on platform decode, got {other:?}"),
    }

    let worker_msg = build_worker_ext_event_with_exact_frame_len(oversized_len);
    match encode_worker_message(&worker_msg) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert_eq!(actual_bytes, oversized_len);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge on worker encode, got {other:?}"),
    }

    let oversized_worker_wire = serde_json::to_string(&worker_msg).unwrap();
    assert_eq!(oversized_worker_wire.len(), oversized_len);
    match decode_worker_message(&oversized_worker_wire) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert_eq!(actual_bytes, oversized_len);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge on worker decode, got {other:?}"),
    }

    // Prove O(1) decode length pre-check triggers BEFORE JSON parsing even on malformed input.
    let mut oversized_invalid = String::with_capacity(oversized_len);
    oversized_invalid.push('{');
    oversized_invalid.extend(std::iter::repeat_n('!', MAX_CONTROL_FRAME_BYTES));
    assert_eq!(oversized_invalid.len(), oversized_len);
    match decode_control_frame::<serde_json::Value>(&oversized_invalid) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert_eq!(actual_bytes, oversized_len);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge before JSON parse, got {other:?}"),
    }

    // Large multi-MiB payload fails early during bounded encoding.
    let huge_msg = WorkerToPlatformMessage::ExtEvent(ExtEvent {
        namespace: "example.ext.v1".to_string(),
        event: "huge".to_string(),
        session_id: None,
        payload: json!("z".repeat(16 * 1024 * 1024)),
    });
    match encode_worker_message(&huge_msg) {
        Err(ControlFrameError::FrameTooLarge {
            actual_bytes,
            max_bytes,
        }) => {
            assert!(actual_bytes > MAX_CONTROL_FRAME_BYTES);
            assert_eq!(max_bytes, MAX_CONTROL_FRAME_BYTES);
        }
        other => panic!("expected FrameTooLarge on huge encode, got {other:?}"),
    }

    // Malformed JSON within size budget returns ControlFrameError::Decode.
    assert!(matches!(
        decode_platform_message("{not valid json"),
        Err(ControlFrameError::Decode(_))
    ));
}

#[test]
fn forward_compat_unknown_fields_and_unknown_features_are_tolerated_while_cross_major_is_rejected()
{
    // 1. Hello envelope with unknown fields, unknown feature names, and unknown open/closed enums.
    let hello_wire = json!({
        "type": "hello",
        "extra_envelope_header": "ignored-v1.5",
        "data": {
            "protocol_version": { "major": 1, "minor": 4, "patch_hint": 9 },
            "supported_features": [
                "binary_streams",
                "future_zero_copy_v9",
                "transfer_grants",
                "binary_streams"
            ],
            "worker_software_version": "1.4.0",
            "runtime_id": "rt-future-01",
            "future_hello_field": { "zone": "edge-a" },
            "snapshot": {
                "hardware": {
                    "os": "linux",
                    "arch": "aarch64",
                    "cpu_model": "neoverse",
                    "cpu_cores": 16,
                    "total_memory_bytes": 32_000_000_000u64,
                    "available_memory_bytes": 24_000_000_000u64,
                    "gpu_devices": [{
                        "device_id": "npu:0",
                        "vendor": "acme",
                        "name": "AcmeNPU",
                        "backend": "npu_v3",
                        "total_vram_bytes": 8_000_000_000u64,
                        "free_vram_bytes": 7_000_000_000u64,
                        "future_gpu_temp": 42
                    }],
                    "storage": {
                        "runtime_root_total_bytes": 200_000_000_000u64,
                        "runtime_root_available_bytes": 150_000_000_000u64,
                        "future_fs": "xfs"
                    }
                },
                "runtime": {
                    "worker_software_version": "1.4.0",
                    "protocol_version": { "major": 1, "minor": 4 },
                    "supported_features": ["binary_streams", "future_zero_copy_v9"]
                },
                "models": [{
                    "engine_id": "audio.cpp",
                    "model_id": "hf/example/next@v2",
                    "install_state": "ready",
                    "capabilities": {
                        "supported_purposes": ["audio_speech", "future_audio_edit"],
                        "future_cap_flag": true
                    },
                    "source": {
                        "source_kind": "future_mirror_registry",
                        "license_class": "future_dual_license"
                    }
                }],
                "available_capabilities": ["tts", "future_video_gen"]
            },
            "active_download_jobs": [{
                "job_id": "job-future-1",
                "engine_id": "audio.cpp",
                "worker_model_id": "hf/example/next@v2",
                "state": "future_migrating_state",
                "stage": "future_post_verify",
                "downloaded_bytes": 128,
                "total_bytes": 256,
                "future_retry_count": 2
            }]
        }
    });

    let decoded_hello = decode_worker_message(&hello_wire.to_string()).unwrap();
    let WorkerToPlatformMessage::Hello(hello) = decoded_hello else {
        panic!("expected Hello envelope");
    };
    assert_eq!(hello.protocol_version, ProtocolVersion::new(1, 4));
    assert_eq!(
        hello.snapshot.hardware.gpu_devices[0].backend,
        AcceleratorBackend::Other("npu_v3".to_string())
    );
    assert_eq!(
        hello.snapshot.models[0].capabilities.supported_purposes,
        vec![
            ModelPurposeKind::AudioSpeech,
            ModelPurposeKind::Other("future_audio_edit".to_string()),
        ]
    );
    assert_eq!(
        hello.snapshot.models[0]
            .source
            .as_ref()
            .unwrap()
            .source_kind,
        ModelSourceKind::Unknown
    );
    assert_eq!(
        hello.snapshot.models[0]
            .source
            .as_ref()
            .unwrap()
            .license_class,
        Some(ModelLicenseClass::Unknown)
    );
    assert_eq!(
        hello.snapshot.available_capabilities,
        vec![
            WorkerCapability::Tts,
            WorkerCapability::Custom("future_video_gen".to_string()),
        ]
    );
    assert_eq!(
        hello.active_download_jobs[0].state,
        DownloadJobState::Unknown
    );
    assert_eq!(
        hello.active_download_jobs[0].stage,
        Some(ModelDownloadStage::Unknown)
    );

    // 2. Protocol negotiation under same major tolerates unknown features cleanly.
    let negotiated = negotiate_protocol(
        ProtocolVersion::new(1, 2),
        ["transfer_grants", "binary_streams", "platform_only_feature"],
        hello.protocol_version,
        &hello.supported_features,
    )
    .unwrap();
    assert_eq!(
        negotiated,
        NegotiatedProtocol {
            major: 1,
            negotiated_minor: 2,
            enabled_features: vec!["binary_streams".to_string(), "transfer_grants".to_string()],
        }
    );

    // 3. Cross-major protocol negotiation MUST explicitly fail.
    let mismatch = negotiate_protocol(
        ProtocolVersion::new(1, 9),
        ["binary_streams"],
        ProtocolVersion::new(2, 0),
        ["binary_streams"],
    )
    .unwrap_err();
    assert_eq!(
        mismatch,
        ProtocolNegotiationError {
            platform: ProtocolVersion::new(1, 9),
            worker: ProtocolVersion::new(2, 0),
        }
    );
    let reverse_mismatch = negotiate_protocol(
        ProtocolVersion::new(2, 0),
        ["binary_streams"],
        ProtocolVersion::new(1, 0),
        ["binary_streams"],
    )
    .unwrap_err();
    assert_eq!(
        reverse_mismatch,
        ProtocolNegotiationError {
            platform: ProtocolVersion::new(2, 0),
            worker: ProtocolVersion::new(1, 0),
        }
    );
    assert_eq!(
        HelloRejectCode::ProtocolVersionMismatch.suggested_exit_code(),
        Some(EXIT_CODE_PROTOCOL_INCOMPATIBLE)
    );

    // 4. Unknown fields and future enum values in Platform -> Worker and Worker -> Platform messages.
    let platform_future_frames = [
        json!({
            "type": "hello_ack",
            "data": {
                "status": "accepted",
                "negotiated_minor": 2,
                "instance_id": "inst-1",
                "platform_process_id": "proc-1",
                "entitlement": { "generation": 3, "future_ent_field": 1 },
                "future_ack_field": "ok"
            }
        }),
        json!({
            "type": "hello_ack",
            "data": {
                "status": "rejected",
                "code": "future_region_policy_block",
                "message": "blocked",
                "platform_protocol_version": { "major": 1, "minor": 5 },
                "retryable": true,
                "future_hint_ms": 5000
            }
        }),
        json!({
            "type": "task_cancel",
            "data": {
                "task_id": "task-1",
                "reason": "future_budget_cap",
                "future_operator": "ops"
            }
        }),
        json!({
            "type": "ext_request",
            "data": {
                "request_id": "req-1",
                "namespace": "example.ext.v1",
                "op": "inspect",
                "timeout_ms": 10_000,
                "future_priority": "high"
            }
        }),
        json!({
            "type": "model_delete_request",
            "data": {
                "request_id": "req-2",
                "engine_id": "audio.cpp",
                "worker_model_id": "audiocpp/kokoro_82m_q8_0",
                "future_force": true
            }
        }),
    ];
    for frame in platform_future_frames {
        decode_platform_message(&frame.to_string()).unwrap();
    }

    let rejected_ack = decode_platform_message(
        &json!({
            "type": "hello_ack",
            "data": {
                "status": "rejected",
                "code": "future_region_policy_block",
                "message": "blocked",
                "platform_protocol_version": { "major": 1, "minor": 5 },
                "retryable": true
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(matches!(
        rejected_ack,
        PlatformToWorkerMessage::HelloAck(ack)
            if matches!(*ack, HelloAck::Rejected { code: HelloRejectCode::Unknown, .. })
    ));

    let future_progress = decode_worker_message(
        &json!({
            "type": "task_progress",
            "data": {
                "task_id": "task-1",
                "stage": "future_postprocessing",
                "future_percent": 99
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(matches!(
        future_progress,
        WorkerToPlatformMessage::TaskProgress(TaskProgress {
            stage: TaskProgressStage::Unknown,
            ..
        })
    ));

    let future_comp_progress = decode_worker_message(
        &json!({
            "type": "component_progress",
            "data": {
                "job_id": "job-1",
                "component_id": "engine-audio",
                "stage": "future_warming_cache",
                "future_detail": "ok"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(matches!(
        future_comp_progress,
        WorkerToPlatformMessage::ComponentProgress(ComponentProgress {
            stage: ComponentProgressStage::Unknown,
            ..
        })
    ));
}

#[test]
fn forward_compat_unknown_task_error_code_preserves_wire_category_routing_classification() {
    let cases = [
        (
            "capacity_or_state",
            TaskErrorCategory::CapacityOrState,
            true,  // allows_fast_failover
            false, // counts_toward_cooldown
            true,  // is_retryable_by_routing
            false, // is_client_error
        ),
        (
            "execution_failure",
            TaskErrorCategory::ExecutionFailure,
            false,
            true,
            true,
            false,
        ),
        (
            "caller_invalid_input",
            TaskErrorCategory::CallerInvalidInput,
            false,
            false,
            false,
            true,
        ),
        (
            "authorization_or_cancelled",
            TaskErrorCategory::AuthorizationOrCancelled,
            false,
            false,
            false,
            false,
        ),
    ];

    for (wire_category, expected_category, fast_failover, cooldown, retryable, client_error) in
        cases
    {
        let frame = json!({
            "type": "task_finished",
            "data": {
                "task_id": "task-future-err",
                "outcome": {
                    "status": "failed",
                    "error": {
                        "code": "future_v1_9_unrecognized_code",
                        "category": wire_category,
                        "message": "new failure mode from newer worker",
                        "future_diagnostic_id": "diag-01"
                    }
                }
            }
        });

        let decoded = decode_worker_message(&frame.to_string()).unwrap();
        let WorkerToPlatformMessage::TaskFinished(finished) = decoded else {
            panic!("expected TaskFinished envelope");
        };
        let TaskOutcome::Failed { error } = finished.outcome else {
            panic!("expected Failed outcome");
        };

        assert_eq!(error.code, TaskErrorCode::Unknown);
        assert_eq!(error.effective_category(), expected_category);
        assert_eq!(error.allows_fast_failover(), fast_failover);
        assert_eq!(error.counts_toward_cooldown(), cooldown);
        assert_eq!(error.is_retryable_by_routing(), retryable);
        assert_eq!(error.is_client_error(), client_error);
    }

    // Without wire category, unknown code conservatively falls back to ExecutionFailure.
    let fallback: TaskError = serde_json::from_value(json!({
        "code": "future_v1_9_without_category",
        "message": "legacy wire error"
    }))
    .unwrap();
    assert_eq!(fallback.code, TaskErrorCode::Unknown);
    assert_eq!(
        fallback.effective_category(),
        TaskErrorCategory::ExecutionFailure
    );
    assert!(!fallback.allows_fast_failover());
    assert!(fallback.counts_toward_cooldown());
    assert!(fallback.is_retryable_by_routing());
    assert!(!fallback.is_client_error());
}

fn assert_redacted(label: &str, formatted: &str, secrets: &[&str]) {
    assert!(
        formatted.contains(REDACTED_PLACEHOLDER),
        "{label} did not include {REDACTED_PLACEHOLDER}: {formatted}"
    );
    for secret in secrets {
        assert!(
            !formatted.contains(secret),
            "{label} leaked secret `{secret}` in output: {formatted}"
        );
    }
}

#[test]
fn full_contract_redaction_covers_all_10_secret_bearing_types_standalone_and_enveloped() {
    // 1. RedactedSecret
    let secret_raw = "raw_secret_value_01";
    let redacted_secret = RedactedSecret::new(secret_raw);
    assert_redacted(
        "RedactedSecret Debug",
        &format!("{redacted_secret:?}"),
        &[secret_raw],
    );
    assert_redacted(
        "RedactedSecret Display",
        &format!("{redacted_secret}"),
        &[secret_raw],
    );

    // 2. EnrollResponse
    let enroll_secret = "swk_enroll_secret_token_02";
    let enroll_resp = EnrollResponse {
        worker_id: WorkerId::new("worker-01"),
        instance_id: InstanceId::new("inst-01"),
        worker_credential: RedactedSecret::new(enroll_secret),
        credential_key_id: Some("key-01".to_string()),
    };
    assert_redacted(
        "EnrollResponse Debug",
        &format!("{enroll_resp:?}"),
        &[enroll_secret],
    );
    assert_redacted(
        "EnrollResponse Display",
        &format!("{enroll_resp}"),
        &[enroll_secret],
    );

    // 3. OfficialGrantEnvelope (standalone + inside EntitlementUpdate/HelloAck envelopes)
    let grant_secret = "stravia2.secret_signed_grant_03";
    let official_grant = OfficialGrantEnvelope {
        format: "stravia2".to_string(),
        token: RedactedSecret::new(grant_secret),
        issued_at_unix: Some(1_735_689_600),
        expires_at_unix: Some(1_738_281_600),
    };
    assert_redacted(
        "OfficialGrantEnvelope Debug",
        &format!("{official_grant:?}"),
        &[grant_secret],
    );
    assert_redacted(
        "OfficialGrantEnvelope Display",
        &format!("{official_grant}"),
        &[grant_secret],
    );

    // 4. OutboundProxyPolicy::Explicit (standalone + inside EntitlementUpdate/HelloAck envelopes)
    let proxy_user = "proxy_secret_user_04";
    let proxy_pass = "proxy_secret_pass_04";
    let proxy_url = format!("http://{proxy_user}:{proxy_pass}@proxy.internal:8080");
    let proxy_policy = OutboundProxyPolicy::Explicit {
        url: RedactedSecret::new(proxy_url.clone()),
        no_proxy: vec!["localhost".to_string()],
    };
    assert_redacted(
        "OutboundProxyPolicy::Explicit Debug",
        &format!("{proxy_policy:?}"),
        &[proxy_user, proxy_pass, &proxy_url],
    );
    assert_redacted(
        "OutboundProxyPolicy::Explicit Display",
        &format!("{proxy_policy}"),
        &[proxy_user, proxy_pass, &proxy_url],
    );

    let ent_env = PlatformToWorkerMessage::EntitlementUpdate(Box::new(EntitlementUpdate {
        entitlement: sample_entitlement_bundle(&proxy_url, grant_secret),
    }));
    assert_redacted(
        "PlatformToWorkerMessage::EntitlementUpdate Debug",
        &format!("{ent_env:?}"),
        &[proxy_user, proxy_pass, grant_secret],
    );

    let hello_ack_env = PlatformToWorkerMessage::HelloAck(Box::new(HelloAck::Accepted {
        negotiated_minor: 0,
        enabled_features: vec![],
        instance_id: InstanceId::new("inst-01"),
        platform_process_id: PlatformProcessId::new("proc-01"),
        entitlement: Box::new(sample_entitlement_bundle(&proxy_url, grant_secret)),
        reconcile: Box::new(ReconcileDirectives::default()),
    }));
    assert_redacted(
        "PlatformToWorkerMessage::HelloAck Debug",
        &format!("{hello_ack_env:?}"),
        &[proxy_user, proxy_pass, grant_secret],
    );

    // 5. OpenStream (standalone + inside PlatformToWorkerMessage::OpenStream)
    let stream_token = "st_tok_secret_05";
    let stream_sig = "sig_secret_05";
    let open_stream = OpenStream {
        stream_id: StreamId::new("st-05"),
        namespace: "core.tts".to_string(),
        stream_path: format!("/worker/v1/streams/{stream_token}?sig={stream_sig}"),
        expires_in_ms: 30_000,
        task_id: Some(TaskId::new("task-05")),
        params: None,
    };
    assert_redacted(
        "OpenStream Debug",
        &format!("{open_stream:?}"),
        &[stream_token, stream_sig],
    );
    let open_stream_env = PlatformToWorkerMessage::OpenStream(open_stream.clone());
    assert_redacted(
        "PlatformToWorkerMessage::OpenStream Debug",
        &format!("{open_stream_env:?}"),
        &[stream_token, stream_sig],
    );

    // 6. TransferGrant (bearer token + presigned signature, standalone + inside TaskSubmit/ExtRequest/ComponentInstall envelopes)
    let transfer_token = "tr_tok_secret_06";
    let bearer_grant = TransferGrant {
        url: format!("/worker/v1/transfers/{transfer_token}"),
        method: TransferMethod::Put,
        auth_mode: TransferAuthMode::WorkerBearer,
        expires_in_ms: 900_000,
        expires_at_unix_ms: None,
        expected_sha256: None,
        max_bytes: Some(1024),
        allowed_mime_prefixes: vec![],
    };
    assert_redacted(
        "TransferGrant bearer Debug",
        &format!("{bearer_grant:?}"),
        &[transfer_token],
    );
    assert_redacted(
        "TransferGrant bearer Display",
        &format!("{bearer_grant}"),
        &[transfer_token],
    );

    let amz_sig = "AmzSigSecret06";
    let presigned_grant = TransferGrant {
        url: format!(
            "https://s3.example.com/bucket/obj.wav?X-Amz-Signature={amz_sig}&X-Amz-Expires=900"
        ),
        method: TransferMethod::Get,
        auth_mode: TransferAuthMode::PresignedUrl,
        expires_in_ms: 900_000,
        expires_at_unix_ms: None,
        expected_sha256: None,
        max_bytes: None,
        allowed_mime_prefixes: vec![],
    };
    assert_redacted(
        "TransferGrant presigned Debug",
        &format!("{presigned_grant:?}"),
        &[amz_sig],
    );
    assert_redacted(
        "TransferGrant presigned Display",
        &format!("{presigned_grant}"),
        &[amz_sig],
    );

    let mut grants = BTreeMap::new();
    grants.insert("in".to_string(), presigned_grant.clone());
    grants.insert("out".to_string(), bearer_grant.clone());

    let task_env = PlatformToWorkerMessage::TaskSubmit(Box::new(TaskSubmit {
        task_id: TaskId::new("task-06"),
        engine_id: WorkerEngineId::new("audio.cpp"),
        model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
        timeout_ms: 30_000,
        transfer_grants: grants.clone(),
        stream_id: None,
        payload: TaskPayload::Custom {
            operation: "noop".to_string(),
            params: json!({}),
        },
    }));
    assert_redacted(
        "PlatformToWorkerMessage::TaskSubmit Debug",
        &format!("{task_env:?}"),
        &[transfer_token, amz_sig],
    );

    let ext_env = PlatformToWorkerMessage::ExtRequest(Box::new(ExtRequest {
        request_id: RequestId::new("req-06"),
        namespace: "example.ext.v1".to_string(),
        op: "run".to_string(),
        timeout_ms: 30_000,
        payload: json!({}),
        transfer_grants: grants,
    }));
    assert_redacted(
        "PlatformToWorkerMessage::ExtRequest Debug",
        &format!("{ext_env:?}"),
        &[transfer_token, amz_sig],
    );

    let comp_grant_env = PlatformToWorkerMessage::ComponentInstall(Box::new(ComponentInstall {
        job_id: JobId::new("job-06"),
        component_id: ComponentId::new("engine-audio"),
        version: "0.5.0".to_string(),
        variant: None,
        source: ComponentInstallSource::TransferGrant {
            grant: Box::new(presigned_grant.clone()),
        },
        drain_mode: ComponentDrainMode::Graceful,
    }));
    assert_redacted(
        "PlatformToWorkerMessage::ComponentInstall(TransferGrant) Debug",
        &format!("{comp_grant_env:?}"),
        &[amz_sig],
    );

    // 7. ResolvedWorkerUrl (stream, bearer transfer, and presigned transfer)
    let resolved_stream = open_stream
        .resolve_url("https://platform.example.com")
        .unwrap();
    assert!(resolved_stream.expose_url().contains(stream_token));
    assert_redacted(
        "ResolvedWorkerUrl stream Debug",
        &format!("{resolved_stream:?}"),
        &[stream_token, stream_sig],
    );
    assert_redacted(
        "ResolvedWorkerUrl stream Display",
        &format!("{resolved_stream}"),
        &[stream_token, stream_sig],
    );

    let resolved_bearer = bearer_grant
        .resolve_url("https://platform.example.com")
        .unwrap();
    assert!(resolved_bearer.expose_url().contains(transfer_token));
    assert_redacted(
        "ResolvedWorkerUrl bearer Debug",
        &format!("{resolved_bearer:?}"),
        &[transfer_token],
    );
    assert_redacted(
        "ResolvedWorkerUrl bearer Display",
        &format!("{resolved_bearer}"),
        &[transfer_token],
    );

    let resolved_presigned = presigned_grant
        .resolve_url("https://platform.example.com")
        .unwrap();
    assert!(resolved_presigned.expose_url().contains(amz_sig));
    assert_redacted(
        "ResolvedWorkerUrl presigned Debug",
        &format!("{resolved_presigned:?}"),
        &[amz_sig],
    );
    assert_redacted(
        "ResolvedWorkerUrl presigned Display",
        &format!("{resolved_presigned}"),
        &[amz_sig],
    );

    // 8. ComponentInstallSource::OfficialSignedManifest & UpstreamRelease (URLs + companion + accelerator_credential, standalone + enveloped)
    let official_manifest_secret = "manifest_tok_08";
    let official_sig_secret = "minisig_tok_08";
    let official_mirror_secret = "mirror_tok_08";
    let official_source = ComponentInstallSource::OfficialSignedManifest {
        manifest_url: format!(
            "https://user_m:pass_m@updates.example.com/manifest.json?sig=s_m&token={official_manifest_secret}"
        ),
        signature_url: format!(
            "https://user_s:pass_s@updates.example.com/manifest.minisig?sig=s_s&token={official_sig_secret}"
        ),
        mirror_urls: vec![format!(
            "https://user_mir:pass_mir@mirror.example.com/manifest.json?sig=s_mir&token={official_mirror_secret}"
        )],
    };
    assert_redacted(
        "ComponentInstallSource::OfficialSignedManifest Debug",
        &format!("{official_source:?}"),
        &[
            "user_m",
            "pass_m",
            official_manifest_secret,
            "user_s",
            "pass_s",
            official_sig_secret,
            "user_mir",
            "pass_mir",
            official_mirror_secret,
        ],
    );
    let comp_official_env = PlatformToWorkerMessage::ComponentInstall(Box::new(ComponentInstall {
        job_id: JobId::new("job-08-official"),
        component_id: ComponentId::new("runtime-core-addon"),
        version: "1.0.0".to_string(),
        variant: None,
        source: official_source,
        drain_mode: ComponentDrainMode::Graceful,
    }));
    assert_redacted(
        "PlatformToWorkerMessage::ComponentInstall(OfficialSignedManifest) Debug",
        &format!("{comp_official_env:?}"),
        &[
            "pass_m",
            official_manifest_secret,
            "pass_s",
            official_sig_secret,
            "pass_mir",
            official_mirror_secret,
        ],
    );

    let accel_secret = "accel_cdn_secret_08";
    let upstream_dl_secret = "upstream_dl_tok_08";
    let companion_dl_secret = "companion_dl_tok_08";
    let companion = UpstreamCompanionArchive {
        download_urls: vec![format!(
            "https://comp_u:comp_p@updates.example.com/specs.json?sig=csig&token={companion_dl_secret}"
        )],
        expected_sha256: "cafebabe".to_string(),
    };
    assert_redacted(
        "UpstreamCompanionArchive Debug",
        &format!("{companion:?}"),
        &["comp_u", "comp_p", "csig", companion_dl_secret],
    );
    let upstream_source = ComponentInstallSource::UpstreamRelease {
        download_urls: vec![format!(
            "https://up_u:up_p@releases.example.com/pkg.tar.gz?sig=usig&token={upstream_dl_secret}"
        )],
        expected_sha256: "deadbeef".to_string(),
        companion: Some(companion),
        expected_abi_major: Some(1),
        accelerator_credential: Some(RedactedSecret::new(accel_secret)),
    };
    assert_redacted(
        "ComponentInstallSource::UpstreamRelease Debug",
        &format!("{upstream_source:?}"),
        &[
            accel_secret,
            "up_u",
            "up_p",
            "usig",
            upstream_dl_secret,
            "comp_u",
            "comp_p",
            "csig",
            companion_dl_secret,
        ],
    );
    let comp_upstream_env = PlatformToWorkerMessage::ComponentInstall(Box::new(ComponentInstall {
        job_id: JobId::new("job-08"),
        component_id: ComponentId::new("engine-audio"),
        version: "0.5.0".to_string(),
        variant: Some("cuda12".to_string()),
        source: upstream_source,
        drain_mode: ComponentDrainMode::Graceful,
    }));
    assert_redacted(
        "PlatformToWorkerMessage::ComponentInstall(UpstreamRelease) Debug",
        &format!("{comp_upstream_env:?}"),
        &[
            accel_secret,
            "up_p",
            upstream_dl_secret,
            "comp_p",
            companion_dl_secret,
        ],
    );

    // 9. HubGatedCredential, HubResolveRequest, MirrorCandidate, ModelDownloadFile, ModelDownloadStart (standalone + enveloped)
    let hub_secret = "hf_gated_secret_token_09";
    let hub_cred = HubGatedCredential {
        token: RedactedSecret::new(hub_secret),
        allowed_official_hosts: vec!["huggingface.co".to_string()],
    };
    assert_redacted(
        "HubGatedCredential Debug",
        &format!("{hub_cred:?}"),
        &[hub_secret],
    );
    assert_redacted(
        "HubGatedCredential Display",
        &format!("{hub_cred}"),
        &[hub_secret],
    );

    let hub_endpoint_secret = "ep_tok_09";
    let hub_resolve = HubResolveRequest {
        request_id: RequestId::new("req-09"),
        hub: HubKind::HuggingFace,
        endpoint_base_url: Some(format!(
            "https://ep_u:ep_p@hub.internal/api?sig=epsig&token={hub_endpoint_secret}"
        )),
        query: HubResolveQuery::InspectRepo {
            repo_id: "private-org/gated-model".to_string(),
            revision: Some("main".to_string()),
            include_readme: false,
        },
        gated_credential: Some(hub_cred.clone()),
        timeout_ms: 15_000,
    };
    assert_redacted(
        "HubResolveRequest Debug",
        &format!("{hub_resolve:?}"),
        &[hub_secret, "ep_u", "ep_p", "epsig", hub_endpoint_secret],
    );
    assert_redacted(
        "HubResolveRequest Display",
        &format!("{hub_resolve}"),
        &[hub_secret, "ep_u", "ep_p", "epsig", hub_endpoint_secret],
    );
    let hub_resolve_env = PlatformToWorkerMessage::HubResolveRequest(Box::new(hub_resolve));
    assert_redacted(
        "PlatformToWorkerMessage::HubResolveRequest Debug",
        &format!("{hub_resolve_env:?}"),
        &[hub_secret, "ep_p", hub_endpoint_secret],
    );

    let mirror_secret = "mirror_tok_09";
    let mirror = MirrorCandidate {
        name: "private-mirror".to_string(),
        base_url: format!("https://mir_u:mir_p@mirror.internal/hf?sig=msig&token={mirror_secret}"),
        official: false,
        mapped_repo_id: None,
    };
    assert_redacted(
        "MirrorCandidate Debug",
        &format!("{mirror:?}"),
        &["mir_u", "mir_p", "msig", mirror_secret],
    );

    let file_secret = "file_tok_09";
    let dl_file = ModelDownloadFile {
        file_key: "model.gguf".to_string(),
        size_bytes: 1024,
        checksum: FileChecksum::Sha256 {
            sha256: "a".repeat(64),
        },
        candidate_urls: vec![format!(
            "https://file_u:file_p@cdn.internal/model.gguf?sig=fsig&token={file_secret}"
        )],
        hub_path: Some("model.gguf".to_string()),
    };
    assert_redacted(
        "ModelDownloadFile Debug",
        &format!("{dl_file:?}"),
        &["file_u", "file_p", "fsig", file_secret],
    );

    let dl_start = ModelDownloadStart {
        job_id: JobId::new("job-09"),
        engine_id: WorkerEngineId::new("audio.cpp"),
        worker_model_id: WorkerModelId::new("hf/private-org/gated-model@main"),
        files: vec![dl_file],
        mirror_preference: MirrorPreference::Auto,
        candidate_mirrors: vec![mirror],
        concurrency: Some(2),
        max_download_bytes_per_sec: None,
        gated_credential: Some(hub_cred),
        source_metadata: None,
    };
    assert_redacted(
        "ModelDownloadStart Debug",
        &format!("{dl_start:?}"),
        &[hub_secret, "mir_p", mirror_secret, "file_p", file_secret],
    );
    assert_redacted(
        "ModelDownloadStart Display",
        &format!("{dl_start}"),
        &[hub_secret],
    );
    let dl_start_env = PlatformToWorkerMessage::ModelDownloadStart(Box::new(dl_start));
    assert_redacted(
        "PlatformToWorkerMessage::ModelDownloadStart Debug",
        &format!("{dl_start_env:?}"),
        &[hub_secret, "mir_p", mirror_secret, "file_p", file_secret],
    );

    // 10. CredentialRotate (standalone + inside PlatformToWorkerMessage::CredentialRotate)
    let rotate_secret = "swk_rotated_secret_token_10";
    let cred_rotate = CredentialRotate {
        new_key_id: "key-10".to_string(),
        new_credential: RedactedSecret::new(rotate_secret),
        grace_period_secs: 300,
    };
    assert_redacted(
        "CredentialRotate Debug",
        &format!("{cred_rotate:?}"),
        &[rotate_secret],
    );
    assert_redacted(
        "CredentialRotate Display",
        &format!("{cred_rotate}"),
        &[rotate_secret],
    );
    let cred_rotate_env = PlatformToWorkerMessage::CredentialRotate(cred_rotate);
    assert_redacted(
        "PlatformToWorkerMessage::CredentialRotate Debug",
        &format!("{cred_rotate_env:?}"),
        &[rotate_secret],
    );
}
