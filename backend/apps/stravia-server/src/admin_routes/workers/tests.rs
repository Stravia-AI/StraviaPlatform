use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::Sse;
use futures::{StreamExt, stream};
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{
    AdminAction, AdminAuth, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
};
use stravia_admin::worker_events::WorkerEventThrottleState;
use stravia_admin::workers::{CreateWorkerRequest, WorkerAdminError};
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::identity::RouteId;
use stravia_core::db::models::{CreateTarget, PutRoute, RoutePurpose, TargetConfigMode};
use stravia_core::error::ResourceBlocker;
use stravia_worker::{
    ControlFrame, CreateWorkerModelDownloadJob, WorkerControlStream, WorkerDeleteGuard,
    WorkerEvent, WorkerRuntimeConnectionState,
};
use stravia_worker_contract::{
    AcceleratorBackend, CapabilitySlot, ComponentId, DeviceId, GpuDeviceSnapshot, HardwareSnapshot,
    Hello, InstalledComponentSnapshot, JobId, ModelCapabilityMetadata, ModelDownloadFinished,
    ModelDownloadOutcome, ModelDownloadProgress, ModelDownloadStage, ModelInstallState,
    ModelLicenseClass, ModelSourceKind, ModelSourceMetadata, NodeSnapshot, PlatformToWorkerMessage,
    ProtocolVersion, RuntimeId, RuntimeSnapshot, StorageSnapshot, WorkerAdminState,
    WorkerCapability, WorkerEngineId, WorkerModelId, WorkerModelSnapshot, WorkerToPlatformMessage,
};
use tower::ServiceExt;

use super::events::encode_worker_sse_event;
use super::models::model_data;
use super::nodes::{SwitchRemoteWorker, authorize_switch};
use super::{Access, worker_err};
use crate::AdminMode;
use crate::admin_routes::{AdminHttpState, create_router};

mod components;
mod downloads;
mod events_and_telemetry;
mod lifecycle;
mod models;

struct MockDeleteGuard {
    blockers: Vec<ResourceBlocker>,
}

async fn bound_worker(
    gw: &Gateway,
    name: &str,
) -> anyhow::Result<stravia_worker::AuthenticatedWorker> {
    let worker = gw
        .admin()
        .create_worker(CreateWorkerRequest {
            name: name.into(),
            ..Default::default()
        })
        .await?;
    let enrolled = gw
        .worker_auth()
        .enroll_worker(&worker.enrollment_token.token, None)
        .await?;
    gw.worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await
        .map_err(Into::into)
}

fn gguf_download(engine: &str) -> serde_json::Value {
    serde_json::json!({
        "engine_id": engine,
        "worker_model_id": "q8",
        "license_id": "MIT",
        "license_class": "commercial_allowed",
        "files": [{
            "file_key": "model-q8.gguf",
            "size_bytes": 4096,
            "checksum": { "kind": "sha256", "sha256": "a".repeat(64) },
            "candidate_urls": ["https://example.invalid/model-q8.gguf"]
        }]
    })
}

#[async_trait]
impl WorkerDeleteGuard for MockDeleteGuard {
    async fn check_delete(&self, _worker_id: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
        Ok(self.blockers.clone())
    }
}

async fn http_fixture(
    dir: &std::path::Path,
    guard: Option<Arc<dyn WorkerDeleteGuard>>,
) -> anyhow::Result<(Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let mut builder = Gateway::builder(GatewayConfig {
        data_dir: dir.to_path_buf(),
        ..Default::default()
    });
    if let Some(g) = guard {
        builder = builder.worker_delete_guard(g);
    }
    router_fixture(builder.build().await?).await
}

async fn router_fixture(gateway: Gateway) -> anyhow::Result<(Gateway, axum::Router, String)> {
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = create_router(
        gateway.clone(),
        AdminHttpState::single_admin(auth, AdminMode::Desktop),
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    Ok((gateway, app, tokens.access_token))
}

async fn send_json(
    app: &axum::Router,
    token: &str,
    method: &str,
    uri: &str,
    payload: Option<serde_json::Value>,
) -> anyhow::Result<(StatusCode, serde_json::Value)> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = if let Some(val) = payload {
        req = req.header("content-type", "application/json");
        Body::from(serde_json::to_vec(&val)?)
    } else {
        Body::empty()
    };
    let resp = app.clone().oneshot(req.body(body)?).await?;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await?;
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, json))
}

async fn enroll_and_connect(
    gw: &Gateway,
    raw_enrollment_token: &str,
    runtime_id: &str,
) -> anyhow::Result<(
    WorkerControlStream,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)> {
    let enrolled = gw
        .worker_auth()
        .enroll_worker(raw_enrollment_token, None)
        .await?;
    let auth = gw
        .worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;

    connect_legacy_worker(gw, auth, runtime_id, Vec::new()).await
}

async fn connect_legacy_worker(
    gw: &Gateway,
    auth: stravia_worker::AuthenticatedWorker,
    runtime_id: &str,
    active_download_jobs: Vec<stravia_worker_contract::ActiveDownloadJobSnapshot>,
) -> anyhow::Result<(
    WorkerControlStream,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)> {
    let (mut client_stream, server_stream) = WorkerControlStream::duplex(32);
    let registry = gw.worker_connection_registry().clone();
    let handle = tokio::spawn(async move { registry.serve_connection(auth, server_stream).await });

    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        runtime_id: RuntimeId::new(runtime_id),
        protocol_version: ProtocolVersion::new(1, 0),
        worker_software_version: "0.2.0-test".to_owned(),
        supported_features: vec![],
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                hostname: Some("node-http".to_owned()),
                cpu_model: "Ryzen".to_owned(),
                cpu_cores: 8,
                total_memory_bytes: 32 * 1024 * 1024 * 1024,
                available_memory_bytes: 24 * 1024 * 1024 * 1024,
                gpu_devices: vec![GpuDeviceSnapshot {
                    device_id: DeviceId::new("gpu-0"),
                    vendor: "NVIDIA".to_owned(),
                    name: "RTX 4080".to_owned(),
                    backend: AcceleratorBackend::Cuda,
                    total_vram_bytes: 16 * 1024 * 1024 * 1024,
                    free_vram_bytes: 12 * 1024 * 1024 * 1024,
                    driver_version: Some("550.1".to_owned()),
                    unified_memory: false,
                }],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 500_000_000_000,
                    runtime_root_available_bytes: 400_000_000_000,
                    state_dir_available_bytes: None,
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "0.2.0-test".to_owned(),
                protocol_version: ProtocolVersion::new(1, 0),
                supported_features: vec![],
                installed_components: vec![InstalledComponentSnapshot {
                    component_id: ComponentId::new("engine-audio"),
                    version: "1.0.0".to_owned(),
                    variant: Some("cuda".to_owned()),
                    active: true,
                    disk_bytes: Some(40_000_000),
                }],
                installed_engines: vec![],
            },
            models: vec![WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                model_id: WorkerModelId::new("kokoro-82m"),
                install_state: ModelInstallState::Ready,
                capabilities: ModelCapabilityMetadata::default(),
                disk_bytes: 320_000_000,
                shared_blob_bytes: Some(32_000_000),
                source: Some(ModelSourceMetadata {
                    source_kind: ModelSourceKind::HuggingFace,
                    source_repo: Some("hexgrad/Kokoro-82M".to_owned()),
                    source_revision: Some("main".to_owned()),
                    license_id: Some("Apache-2.0".to_owned()),
                    license_class: Some(ModelLicenseClass::CommercialAllowed),
                    gated: false,
                    manifest_digest: None,
                }),
            }],
            capability_slots: vec![CapabilitySlot {
                capability: WorkerCapability::Tts,
                engine_id: Some(WorkerEngineId::new("audio.cpp")),
                total_slots: 2,
                used_slots: 0,
                available_slots: 2,
                loaded_models: vec![WorkerModelId::new("kokoro-82m")],
            }],
            available_capabilities: vec![WorkerCapability::Tts],
        },
        active_task_ids: vec![],
        completed_unacked_task_ids: vec![],
        active_ext_sessions: vec![],
        active_download_jobs,
    }));

    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hello)?))
        .await?;
    let ack = tokio::time::timeout(Duration::from_secs(3), client_stream.source.recv())
        .await??
        .expect("expected HelloAck");
    let ControlFrame::Text(ack_txt) = ack else {
        panic!("expected HelloAck text frame");
    };
    let msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
    let PlatformToWorkerMessage::HelloAck(ack) = msg else {
        anyhow::bail!("expected HelloAck");
    };
    let stravia_worker_contract::HelloAck::Accepted { reconcile, .. } = *ack else {
        anyhow::bail!("legacy worker was rejected");
    };
    assert!(reconcile.resume_download_job_ids.is_empty());

    Ok((client_stream, handle))
}

// ── Ticket 13 Integration Tests (Mock Upstream + Real Axum HTTP + Mock WS Worker) ──

struct StubUpstreamSource {
    fail_upstream: std::sync::atomic::AtomicBool,
    release: stravia_worker::UpstreamEngineRelease,
    specs_bundle: stravia_worker::UpstreamEngineSpecsBundle,
    hub_repos: Vec<stravia_worker_contract::HubRepoSummary>,
}

impl StubUpstreamSource {
    fn sample() -> Self {
        use stravia_worker::{
            EngineSpecSourceKind, UpstreamEngineRelease, UpstreamEngineSpecsBundle,
            UpstreamReleaseAsset,
        };
        use stravia_worker_contract::{FileChecksum, HubFileEntry, HubRepoSummary};

        Self {
            fail_upstream: std::sync::atomic::AtomicBool::new(false),
            release: UpstreamEngineRelease {
                engine_id: "audio.cpp".to_owned(),
                tag: "v0.9.8".to_owned(),
                published_at: Some("2026-11-01T00:00:00Z".to_owned()),
                html_url: Some("https://github.com/0xShug0/audio.cpp/releases/tag/v0.9.8".to_owned()),
                source_kind: EngineSpecSourceKind::GithubUpstream,
                assets: vec![
                    UpstreamReleaseAsset {
                        name: "audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz".to_owned(),
                        download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz".to_owned(),
                        sha256: Some("aaaa1111".to_owned()),
                        size_bytes: Some(50_000_000),
                        os: Some("linux".to_owned()),
                        arch: Some("x86_64".to_owned()),
                        variant: Some("cuda".to_owned()),
                        is_companion: false,
                    },
                    UpstreamReleaseAsset {
                        name: "audio-v0.9.8-cudart-linux-x86_64.tar.gz".to_owned(),
                        download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-cudart-linux-x86_64.tar.gz".to_owned(),
                        sha256: Some("bbbb2222".to_owned()),
                        size_bytes: Some(600_000_000),
                        os: Some("linux".to_owned()),
                        arch: Some("x86_64".to_owned()),
                        variant: Some("cuda".to_owned()),
                        is_companion: true,
                    },
                    UpstreamReleaseAsset {
                        name: "audio-v0.9.8-lib-linux-x86_64-cpu.tar.gz".to_owned(),
                        download_url: "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.8/audio-v0.9.8-lib-linux-x86_64-cpu.tar.gz".to_owned(),
                        sha256: Some("cccc3333".to_owned()),
                        size_bytes: Some(25_000_000),
                        os: Some("linux".to_owned()),
                        arch: Some("x86_64".to_owned()),
                        variant: Some("cpu".to_owned()),
                        is_companion: false,
                    },
                ],
            },
            specs_bundle: UpstreamEngineSpecsBundle {
                engine_id: "audio.cpp".to_owned(),
                engine_tag: "v0.9.8".to_owned(),
                specs_json: serde_json::json!([
                    {
                        "family": "kokoro",
                        "display_name": "Kokoro 82M",
                        "description": "Fast open TTS",
                        "tasks": ["tts"],
                        "languages": ["en", "zh"],
                        "modes": ["streaming"],
                        "ui": {
                            "builtin_voices": ["af_heart", "zm_yunjian"],
                            "default_voice": "af_heart"
                        },
                        "source_repo": "audio-cpp/audio.cpp-gguf",
                        "graph_arena_mb": 256,
                        "packages": [
                            {
                                "id": "kokoro_82m_q8_0",
                                "label": "Q8_0",
                                "quant": "q8_0",
                                "weight_bytes": 100_000_000
                            }
                        ]
                    },
                    {
                        "family": "whisper_large_v3",
                        "display_name": "Whisper Large v3",
                        "description": "Multilingual ASR",
                        "tasks": ["asr"],
                        "languages": ["en", "zh", "ja"],
                        "modes": ["batch"],
                        "source_repo": "openai/whisper-large-v3",
                        "graph_arena_mb": 512,
                        "packages": [
                            {
                                "id": "whisper_large_v3_f16",
                                "label": "F16",
                                "quant": "f16",
                                "weight_bytes": 30_000_000_000u64
                            }
                        ]
                    }
                ]),
                licenses_json: serde_json::json!({
                    "kokoro": {
                        "license_id": "Apache-2.0",
                        "commercial_use": "Yes",
                        "license_url": "https://www.apache.org/licenses/LICENSE-2.0"
                    },
                    "whisper_large_v3": {
                        "license_id": "CC-BY-NC-4.0",
                        "commercial_use": "No",
                        "license_url": "https://creativecommons.org/licenses/by-nc/4.0/"
                    }
                }),
                etag: Some("\"etag-v0.9.8\"".to_owned()),
                source_kind: EngineSpecSourceKind::GithubUpstream,
            },
            hub_repos: vec![HubRepoSummary {
                repo_id: "audio-cpp/audio.cpp-gguf".to_owned(),
                revision: Some("rev-2".to_owned()),
                license_id: Some("Apache-2.0".to_owned()),
                gated: false,
                tags: vec!["tts".to_owned()],
                downloads: Some(1000),
                likes: Some(42),
                files: vec![
                    HubFileEntry {
                        path: "kokoro-q8_0.gguf".to_owned(),
                        size_bytes: 100_000_000,
                        checksum: Some(FileChecksum::Sha256 {
                            sha256: "same-blob-hash".to_owned(),
                        }),
                        lfs: true,
                    },
                    HubFileEntry {
                        path: "tokenizer.json".to_owned(),
                        size_bytes: 2048,
                        checksum: Some(FileChecksum::GitBlobSha1 {
                            oid: "new-tokenizer-oid".to_owned(),
                            size: 2048,
                        }),
                        lfs: false,
                    },
                ],
                readme_markdown: Some(
                    concat!(
                        "# Kokoro Card\n\n<script>alert('xss')</script>\n<img src=x onerror=alert(1)>\n![tracker](https://evil.example/track.png)\n[bad](javascript:alert(2))\n[ok](https://huggingface.co/audio-cpp/audio.cpp-gguf)\n[docs](https://private@repo.invalid/path)\n[more](https://repo.invalid/page?private#private)\n`<a href=\"https://private@repo.invalid/x\">` hf_hub_download\n",
                        "[download]:\n  weights.gguf?token=PRIVATE\n",
                        "[angle]:\n  <weights.gguf?token=PRIVATE> \"title\"\n",
                        "[same]: weights.gguf?token=PRIVATE\n",
                        "[encoded]: weights.gguf&#63;token=PRIVATE\n",
                        "[next-encoded]:\n  weights.gguf&#63;token=PRIVATE\n",
                        "[x]:\n  javascript:alert(1)\n",
                        "[empty]:\nNote: why?\n",
                        "[variant]:\n  (fp16)weights.gguf?token=PRIVATE\n",
                        "[double]:\n  weights.gguf?token=PRIVATE \"first\nsecond\"\n",
                        "[single]:\n  weights.gguf?token=PRIVATE 'first\nsecond'\n",
                        "[parens]:\n  weights.gguf?token=PRIVATE (first\nsecond)\n",
                        "[next-title]:\n  weights.gguf?token=PRIVATE\n  \"next line\"\n",
                        "[prose]:\n  Note: \"why?\"\n",
                        "[preview]: https://repo.invalid/file?preview=![p](thumb)&token=PRIVATE\n",
                        "[preview-next]:\n  https://repo.invalid/file?preview=![p](thumb)&token=PRIVATE\n",
                        "[empty]:\nSee \"[bad](javascript:alert(1))\" for details.\n",
                        "[empty]:\nSee \"![pixel](https://repo.invalid/p)\" for details.\n",
                        "[title]:\n  weights.gguf?token=PRIVATE \"[bad](javascript:alert(1)) ![badge](https://repo.invalid/b) first\nsecond\"\n",
                    ).to_owned(),
                ),
            }],
        }
    }
}

#[async_trait]
impl stravia_worker::WorkerEngineUpstreamSource for StubUpstreamSource {
    async fn fetch_release(
        &self,
        engine_id: &str,
        version: Option<&str>,
    ) -> anyhow::Result<stravia_worker::UpstreamEngineRelease> {
        if engine_id == "llama.cpp" {
            return stravia_worker::WorkerEngineUpstreamSource::fetch_release(
                &stravia_worker::GitHubAudioCppSource::new(reqwest::Client::new()),
                engine_id,
                version,
            )
            .await;
        }
        if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("simulated GitHub outage");
        }
        Ok(self.release.clone())
    }

    async fn fetch_engine_specs(
        &self,
        _engine_id: &str,
        _engine_tag: &str,
        _if_none_match: Option<&str>,
    ) -> anyhow::Result<Option<stravia_worker::UpstreamEngineSpecsBundle>> {
        if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("simulated GitHub outage");
        }
        Ok(Some(self.specs_bundle.clone()))
    }

    async fn resolve_hub(
        &self,
        _hub: stravia_worker_contract::HubKind,
        _endpoint_base_url: Option<&str>,
        _query: &stravia_worker_contract::HubResolveQuery,
        _gated_token: Option<&str>,
    ) -> anyhow::Result<Vec<stravia_worker_contract::HubRepoSummary>> {
        if self.fail_upstream.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("private hub diagnostic");
        }
        Ok(self.hub_repos.clone())
    }
}

async fn http_fixture_with_upstream(
    dir: &std::path::Path,
    upstream: Arc<dyn stravia_worker::WorkerEngineUpstreamSource>,
) -> anyhow::Result<(Gateway, axum::Router, String)> {
    stravia_core::test_support::enable_shared_test_cache();
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.to_path_buf(),
        catalog_background_refresh: false,
        catalog_base_url: None,
        ..Default::default()
    })
    .worker_engine_upstream_source(upstream)
    .build()
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = crate::build_http_app(
        gateway.clone(),
        crate::HttpAppConfig {
            admin_auth: auth,
            admin_mode: AdminMode::Desktop,
            admin_entry: Default::default(),
            desktop_cors_origins: Vec::new(),
            proxy_cors_origins: Vec::new(),
            serve_embedded_webui: false,
            extensions: Default::default(),
        },
    );
    Ok((gateway, app, tokens.access_token))
}

async fn connect_mock_worker_session(
    gw: &Gateway,
    auth: stravia_worker::AuthenticatedWorker,
    name: &str,
    with_audio_engine: bool,
    runtime_id: &str,
) -> anyhow::Result<WorkerControlStream> {
    let (mut client_stream, server_stream) = WorkerControlStream::duplex(64);
    let reg = Arc::clone(gw.worker_connection_registry());
    tokio::spawn(async move {
        let _ = reg.serve_connection(auth, server_stream).await;
    });

    let installed_engines = if with_audio_engine {
        vec![stravia_worker_contract::InstalledEngineRuntimeSnapshot {
            engine_id: WorkerEngineId::new("audio.cpp"),
            version: "v0.9.8".to_owned(),
            variant: "cuda".to_owned(),
            abi_version: Some("1.0".to_owned()),
            source_sha256: None,
            supported_backends: vec![AcceleratorBackend::Cuda],
            disk_bytes: Some(50_000_000),
        }]
    } else {
        Vec::new()
    };
    let installed_components = if with_audio_engine {
        vec![InstalledComponentSnapshot {
            component_id: ComponentId::new("engine-audio"),
            version: "v0.9.8".to_owned(),
            variant: Some("cuda".to_owned()),
            active: true,
            disk_bytes: Some(50_000_000),
        }]
    } else {
        Vec::new()
    };

    let hello = WorkerToPlatformMessage::Hello(Box::new(Hello {
        runtime_id: RuntimeId::new(runtime_id),
        protocol_version: ProtocolVersion::new(1, 0),
        worker_software_version: "0.1.0".to_owned(),
        supported_features: vec!["text_retrieval".to_owned()],
        snapshot: NodeSnapshot {
            hardware: HardwareSnapshot {
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                hostname: Some(format!("host-{name}")),
                cpu_model: "EPYC".to_owned(),
                cpu_cores: 8,
                total_memory_bytes: 32 * 1024 * 1024 * 1024,
                available_memory_bytes: 28 * 1024 * 1024 * 1024,
                gpu_devices: vec![GpuDeviceSnapshot {
                    device_id: DeviceId::new("cuda:0"),
                    name: "RTX 4090".to_owned(),
                    vendor: "nvidia".to_owned(),
                    backend: AcceleratorBackend::Cuda,
                    total_vram_bytes: 24 * 1024 * 1024 * 1024,
                    free_vram_bytes: 22 * 1024 * 1024 * 1024,
                    unified_memory: false,
                    driver_version: Some("550.0".to_owned()),
                }],
                storage: StorageSnapshot {
                    runtime_root_total_bytes: 500 * 1024 * 1024 * 1024,
                    runtime_root_available_bytes: 200 * 1024 * 1024 * 1024,
                    state_dir_available_bytes: None,
                },
            },
            runtime: RuntimeSnapshot {
                worker_software_version: "0.1.0".to_owned(),
                protocol_version: ProtocolVersion::new(1, 0),
                supported_features: vec!["text_retrieval".to_owned()],
                installed_components,
                installed_engines,
            },
            models: vec![WorkerModelSnapshot {
                engine_id: WorkerEngineId::new("audio.cpp"),
                model_id: WorkerModelId::new("kokoro_82m_q8_0"),
                install_state: ModelInstallState::Ready,
                capabilities: ModelCapabilityMetadata {
                    extra: Some(serde_json::json!({
                        "installed_files": [
                            { "path": "kokoro-q8_0.gguf", "sha256": "same-blob-hash" }
                        ]
                    })),
                    ..Default::default()
                },
                disk_bytes: 100_000_000,
                shared_blob_bytes: Some(10_000_000),
                source: Some(ModelSourceMetadata {
                    source_kind: ModelSourceKind::HuggingFace,
                    source_repo: Some("audio-cpp/audio.cpp-gguf".to_owned()),
                    source_revision: Some("rev-1".to_owned()),
                    license_id: Some("Apache-2.0".to_owned()),
                    license_class: Some(ModelLicenseClass::CommercialAllowed),
                    gated: false,
                    manifest_digest: Some("same-blob-hash".to_owned()),
                }),
            }],
            capability_slots: vec![CapabilitySlot {
                capability: WorkerCapability::Tts,
                engine_id: Some(WorkerEngineId::new("audio.cpp")),
                total_slots: 2,
                used_slots: 0,
                available_slots: 2,
                loaded_models: Vec::new(),
            }],
            available_capabilities: vec![WorkerCapability::Tts],
        },
        active_task_ids: Vec::new(),
        completed_unacked_task_ids: Vec::new(),
        active_download_jobs: Vec::new(),
        active_ext_sessions: Vec::new(),
    }));
    client_stream
        .sink
        .send(ControlFrame::Text(serde_json::to_string(&hello)?))
        .await?;

    // Drain HelloAck
    let ack_frame = tokio::time::timeout(Duration::from_secs(3), client_stream.source.recv())
        .await??
        .expect("expected HelloAck");
    let ControlFrame::Text(ack_txt) = ack_frame else {
        anyhow::bail!("expected text HelloAck");
    };
    let ack_msg: PlatformToWorkerMessage = serde_json::from_str(&ack_txt)?;
    assert!(matches!(ack_msg, PlatformToWorkerMessage::HelloAck(_)));

    Ok(client_stream)
}

async fn enroll_and_connect_mock_worker_with_auth(
    gw: &Gateway,
    name: &str,
    with_audio_engine: bool,
) -> anyhow::Result<(
    String,
    stravia_worker::AuthenticatedWorker,
    WorkerControlStream,
)> {
    let created = gw
        .admin()
        .create_worker(CreateWorkerRequest {
            name: name.to_owned(),
            notes: None,
            tags: Some(Vec::new()),
            node_policy: None,
        })
        .await?;
    let worker_id = created.worker.id.clone();
    let enrolled = gw
        .worker_auth()
        .enroll_worker(&created.enrollment_token.token, None)
        .await?;
    let auth = gw
        .worker_auth()
        .authenticate_worker_bearer(enrolled.worker_credential.expose_secret())
        .await?;
    let client_stream = connect_mock_worker_session(
        gw,
        auth.clone(),
        name,
        with_audio_engine,
        &format!("rt-{name}"),
    )
    .await?;
    Ok((worker_id, auth, client_stream))
}

async fn enroll_and_connect_mock_worker(
    gw: &Gateway,
    name: &str,
    with_audio_engine: bool,
) -> anyhow::Result<(String, WorkerControlStream)> {
    let (worker_id, _auth, client_stream) =
        enroll_and_connect_mock_worker_with_auth(gw, name, with_audio_engine).await?;
    Ok((worker_id, client_stream))
}
