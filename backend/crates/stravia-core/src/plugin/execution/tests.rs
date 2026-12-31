use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::AtomicBool};

use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::{ErrorKind, ProviderSnapshot};
use tokio::sync::mpsc;

use crate::interaction_observation::ProtectedSecrets;
use crate::plugin::network::VendorNetwork;
use crate::plugin::permissions::NetworkPolicy;
use crate::plugin::store::PluginStore;

use super::host_services::{ScopedHostServices, StateScope};
use super::secrets::{
    register_private_state_secrets, register_provider_state_secrets, register_snapshot_secrets,
};
use super::snapshot::filtered_client_headers;
use super::{AtomicConversationContext, ModelTurnRegistration, is_credential_rejection};

#[cfg(not(feature = "no-bundled-vendors"))]
#[tokio::test]
async fn platform_error_uses_pinned_component_not_provider_profile() -> anyhow::Result<()> {
    use super::VendorCallContext;
    use crate::flight_recorder::{FlightRecorderEngine, PlatformOpHandle};
    use crate::plugin::builtin::BundledPlugins;

    let cache = crate::test_support::shared_compile_cache();
    let (plugins, _) = BundledPlugins::load(cache.as_ref()).await?;
    let base = &plugins.plugins["base"];
    let directory = tempfile::tempdir()?;
    let recorder = FlightRecorderEngine::new(directory.path().to_path_buf(), 7)?;
    let op = PlatformOpHandle::start(
        recorder.clone(),
        "oauth_session",
        Some("connection".into()),
        None,
        7,
    );
    op.set_vendor_context(Some("profile".into()), None, None);
    let mut context = VendorCallContext::new(
        CancellationToken::new(),
        Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30)),
    );
    context.operation_sink = Some(Arc::new(op.clone()));
    context.set_vendor_context("profile", Some("connection"), &base.loaded);
    op.finish_error("failed", "operation failed", None, false)
        .await;
    let snapshot = recorder
        .get_platform_error(op.op_id())
        .unwrap()
        .runtime_snapshot;
    assert_eq!(snapshot.provider_id.as_deref(), Some("connection"));
    assert_eq!(snapshot.vendor_id.as_deref(), Some("profile"));
    assert_eq!(snapshot.plugin_id.as_deref(), Some("base"));
    assert_eq!(
        snapshot.plugin_digest.as_deref(),
        Some(base.loaded.identity())
    );
    assert_eq!(
        snapshot.plugin_version.unwrap(),
        base.loaded.descriptor().version.to_string()
    );
    recorder.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn registration_freezes_interleaved_turns_and_accumulates_provider_evidence()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let store = PluginStore::sqlite(pool);
    let context = AtomicConversationContext {
        principal: "turn-registration".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };
    store
        .fork_atomic_state(
            &context.principal,
            &context.admission_id,
            None,
            &context.atomic_lease_id,
        )
        .await?;
    let a = ModelTurnRegistration::new("turn-a".into(), context.clone());
    let b = ModelTurnRegistration::new("turn-b".into(), context);
    let facts = |cursor: crate::plugin::store::ModelTurnCursor| {
        (
            cursor.index,
            cursor.mixed_providers,
            cursor.lineage_branched,
        )
    };
    assert_eq!(
        facts(a.register(&store, "provider-a").await?),
        (0, false, false)
    );
    assert_eq!(
        facts(b.register(&store, "provider-a").await?),
        (1, false, false)
    );
    assert_eq!(
        facts(a.register(&store, "provider-a").await?),
        (0, false, false)
    );
    assert_eq!(
        facts(a.register(&store, "provider-b").await?),
        (0, true, false)
    );
    assert_eq!(
        facts(a.register(&store, "provider-a").await?),
        (0, true, false)
    );
    let c = ModelTurnRegistration::new("turn-c".into(), b.atomic_state.clone());
    assert_eq!(
        facts(c.register(&store, "provider-a").await?),
        (2, true, false)
    );
    let recreated = ModelTurnRegistration::new("turn-c".into(), b.atomic_state.clone());
    assert_eq!(
        facts(recreated.register(&store, "provider-a").await?),
        (2, true, false)
    );

    let second_context = AtomicConversationContext {
        principal: "same-turn-registration".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };
    store
        .fork_atomic_state(
            &second_context.principal,
            &second_context.admission_id,
            None,
            &second_context.atomic_lease_id,
        )
        .await?;
    let first = ModelTurnRegistration::new("first".into(), second_context.clone());
    assert_eq!(
        facts(first.register(&store, "provider-a").await?),
        (0, false, false)
    );
    assert_eq!(
        facts(first.register(&store, "provider-b").await?),
        (0, true, false)
    );
    let next = ModelTurnRegistration::new("next".into(), second_context.clone());
    assert_eq!(
        facts(next.register(&store, "provider-a").await?),
        (1, true, false)
    );
    let recreated_next = ModelTurnRegistration::new("next".into(), second_context);
    assert_eq!(
        facts(recreated_next.register(&store, "provider-a").await?),
        (1, true, false)
    );

    // Verify fork_count -> branched flag: first child is linear (false), second fork from
    // the same parent checkpoint is branched (true).
    let parent_admission =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let parent_lease = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    store
        .fork_atomic_state("fork-principal", &parent_admission, None, &parent_lease)
        .await?;
    let checkpoint_id =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    store
        .checkpoint_atomic_state(
            "fork-principal",
            &parent_admission,
            &checkpoint_id,
            &parent_lease,
        )
        .await?;

    let child1_admission =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let child1_lease = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    store
        .fork_atomic_state(
            "fork-principal",
            &child1_admission,
            Some(&checkpoint_id),
            &child1_lease,
        )
        .await?;
    let child1 = ModelTurnRegistration::new(
        "child1-turn".into(),
        AtomicConversationContext {
            principal: "fork-principal".into(),
            admission_id: child1_admission,
            atomic_lease_id: child1_lease,
        },
    );
    assert_eq!(
        facts(child1.register(&store, "provider-a").await?),
        (0, false, false)
    );

    // Second child from the same parent checkpoint marks lineage branched = true.
    let child2_admission =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let child2_lease = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    store
        .fork_atomic_state(
            "fork-principal",
            &child2_admission,
            Some(&checkpoint_id),
            &child2_lease,
        )
        .await?;
    let child2 = ModelTurnRegistration::new(
        "child2-turn".into(),
        AtomicConversationContext {
            principal: "fork-principal".into(),
            admission_id: child2_admission,
            atomic_lease_id: child2_lease,
        },
    );
    assert_eq!(
        facts(child2.register(&store, "provider-a").await?),
        (0, false, true)
    );
    Ok(())
}

fn header_channel(id: &str, names: &[&str]) -> stravia_vendor_sdk::ChannelDescriptor {
    stravia_vendor_sdk::ChannelDescriptor {
        id: id.into(),
        catalog_id: None,
        name: stravia_vendor_sdk::LocalizedText::english(id),
        description: None,
        auth: None,
        protocol: None,
        protocols: Vec::new(),
        static_protocol: None,
        default_base_url: None,
        default_models_source: None,
        consumes_catalog_models: false,
        capabilities: BTreeSet::from([stravia_vendor_sdk::Capability::Infer]),
        client_header_names: names.iter().map(|name| (*name).into()).collect(),
        inference_caps: Default::default(),
        supports_native_agent_message: false,
        model_capabilities: BTreeSet::new(),
    }
}

#[test]
fn client_header_consumer_uses_exact_channel_declarations_and_preserves_public_headers() {
    let declared = header_channel("declared", &["x-plugin-context"]);
    let undeclared = header_channel("undeclared", &[]);
    let headers = vec![
        ("X-Plugin-Context".into(), "declared-value".into()),
        ("x-plugin-context-extra".into(), "not-declared".into()),
        ("x-other-plugin-context".into(), "not-declared".into()),
    ];
    assert_eq!(
        filtered_client_headers(&headers, &declared),
        vec![("x-plugin-context".into(), "declared-value".into())],
    );
    assert!(filtered_client_headers(&headers, &undeclared).is_empty());

    let public: Vec<_> = [
        "accept",
        "accept-language",
        "idempotency-key",
        "openai-beta",
        "session-id",
        "session_id",
        "conversation_id",
        "thread-id",
        "x-client-request-id",
    ]
    .into_iter()
    .map(|name| (name.into(), "public-value".into()))
    .collect();
    assert_eq!(filtered_client_headers(&public, &undeclared), public);
}

#[test]
fn client_header_consumer_defends_unvalidated_declarations_and_control_bytes() {
    let denied = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "upgrade",
        "host",
        "content-length",
        "te",
        "trailer",
        "x-plugin-*",
        "X-Plugin-Mixed",
        "invalid header",
    ];
    let mut channel = header_channel("unvalidated", &denied);
    channel
        .client_header_names
        .insert("x-plugin-context".into());
    let headers: Vec<_> = denied
        .into_iter()
        .map(|name| (name.into(), "secret".into()))
        .chain([("x-plugin-unlisted".into(), "not-declared".into())])
        .collect();
    assert!(filtered_client_headers(&headers, &channel).is_empty());
    for byte in (0_u8..=31).filter(|byte| *byte != b'\t').chain([127]) {
        let value = format!("before{}after", char::from(byte));
        let headers = vec![
            ("x-plugin-context".into(), value.clone()),
            ("accept".into(), value),
        ];
        assert!(
            filtered_client_headers(&headers, &channel).is_empty(),
            "byte {byte}"
        );
    }
    assert_eq!(
        filtered_client_headers(
            &[("X-Plugin-Context".into(), "safe value".into())],
            &channel
        ),
        vec![("x-plugin-context".into(), "safe value".into())],
    );
    let legal_values = vec![
        ("x-plugin-context".into(), "before\tafter".into()),
        ("accept".into(), "text/plain;\tq=0.8".into()),
        ("accept-language".into(), "en,\tzh;q=0.8".into()),
        ("x-plugin-context".into(), "opaque-é".into()),
    ];
    assert_eq!(
        filtered_client_headers(&legal_values, &channel),
        legal_values
    );
}

fn runtime(kind: ErrorKind, upstream_status: Option<u16>) -> anyhow::Error {
    RuntimeError::from_guest(kind, "diagnostic".to_string(), upstream_status).into()
}

#[test]
fn credential_rejection_requires_upstream_evidence() {
    // 上游 401 是最直接的凭据拒绝证据
    assert!(is_credential_rejection(&runtime(
        ErrorKind::upstream(None, None),
        Some(401),
    )));
    // 上游明确分类为 AuthenticationError（非 403）同样算证据
    assert!(is_credential_rejection(&runtime(
        ErrorKind::upstream(Some(AiErrorKind::AuthenticationError), None),
        Some(400),
    )));
    // vendor 直接声明凭据失败（如 OAuth 不可刷新）
    assert!(is_credential_rejection(&runtime(ErrorKind::Auth, None)));

    // 403 是授权问题而非凭据失效——key 有效但无权限
    assert!(!is_credential_rejection(&runtime(
        ErrorKind::upstream(Some(AiErrorKind::AuthenticationError), None),
        Some(403),
    )));
    assert!(!is_credential_rejection(&runtime(
        ErrorKind::upstream(Some(AiErrorKind::AuthorizationError), None),
        Some(403),
    )));
    assert!(!is_credential_rejection(&runtime(
        ErrorKind::Auth,
        Some(403)
    )));
    // 非认证类上游失败（限流、无效请求）不算
    assert!(!is_credential_rejection(&runtime(
        ErrorKind::upstream(Some(AiErrorKind::RateLimitError), None),
        Some(429),
    )));
    assert!(!is_credential_rejection(&runtime(
        ErrorKind::upstream(None, None),
        Some(500),
    )));
    // 本地/插件失败不是上游证据
    assert!(!is_credential_rejection(&runtime(ErrorKind::Invalid, None)));
    assert!(!is_credential_rejection(&runtime(ErrorKind::Trapped, None)));
    // 非 RuntimeError（如本地 anyhow）不算
    assert!(!is_credential_rejection(&anyhow::anyhow!("local")));
}

#[test]
fn snapshot_secrets_protect_credentials_without_redacting_metadata_or_public_headers() {
    use serde_json::json;

    let mut credentials = BTreeMap::new();
    credentials.insert("access_token".into(), json!("tok_live_access_1234567890"));
    credentials.insert("refresh_token".into(), json!("tok_live_refresh_1234567890"));
    credentials.insert("driver_key".into(), json!("codex"));
    credentials.insert("scheme".into(), json!("Bearer"));
    credentials.insert(
        "scopes".into(),
        json!(["openid", "profile", "email", "offline_access"]),
    );
    credentials.insert(
        "resource_url".into(),
        json!("https://chatgpt.com/backend-api/codex"),
    );
    credentials.insert(
        "raw".into(),
        json!({
            "token_type": "Bearer",
            "scope": "openid profile email",
            "id_token": "tok_live_id_1234567890",
        }),
    );
    credentials.insert(
        "dpopKey".into(),
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
            "y": "YYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYY",
            "d": "ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ",
        }),
    );
    credentials.insert("customPassphrase".into(), json!("测试用口令"));
    credentials.insert(
        "credentials".into(),
        json!(
            r#"{"type":"service_account","project_id":"demo-proj","private_key":"-----BEGIN PRIVATE KEY-----\nSECRET_KEY_MATERIAL\n-----END PRIVATE KEY-----\n"}"#
        ),
    );
    let provider = ProviderSnapshot {
        provider_id: "codex".into(),
        channel: "oauth".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        protocol: "open-responses".into(),
        options: BTreeMap::new(),
        credentials,
        model: Some("gpt-6.2-sol".into()),
        model_metadata: None,
        client_headers: vec![
            ("accept".into(), "*/*".into()),
            ("accept-language".into(), "en".into()),
            ("idempotency-key".into(), "req-idemp-1".into()),
            ("x-custom-token".into(), "hdr-secret-999".into()),
        ],
        operation_metadata: BTreeMap::new(),
    };
    let descriptor = stravia_vendor_sdk::ProviderDescriptor {
        provider_id: "codex".into(),
        icon_svg: None,
        catalog_id: None,
        display_name: "Codex".into(),
        description: None,
        channels: Vec::new(),
        capabilities: BTreeSet::new(),
        image_reference_limits: BTreeMap::new(),
        default_image_reference_limit: None,
        supports_transparent_image_background: false,
        config_groups: Vec::new(),
        config_fields: vec![
            stravia_vendor_sdk::ConfigField {
                key: "customPassphrase".into(),
                label: stravia_vendor_sdk::LocalizedText::english("Passphrase"),
                description: None,
                kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: false },
                required: false,
                default_json: None,
                group: None,
                secret: true,
                min: None,
                max: None,
                max_length: None,
                pattern: None,
                visible_when: None,
            },
            stravia_vendor_sdk::ConfigField {
                key: "credentials".into(),
                label: stravia_vendor_sdk::LocalizedText::english("Service Account"),
                description: None,
                kind: stravia_vendor_sdk::ConfigFieldKind::String { multiline: true },
                required: false,
                default_json: None,
                group: None,
                secret: true,
                min: None,
                max: None,
                max_length: None,
                pattern: None,
                visible_when: None,
            },
        ],
        network: stravia_vendor_sdk::NetworkDeclaration {
            base_url_field: None,
            extra_origins: Vec::new(),
            field_origins: Vec::new(),
        },
        data_compat: stravia_vendor_sdk::DataCompatibility::default(),
        website: None,
        implementation: None,
    };

    let secrets = ProtectedSecrets::default();
    register_snapshot_secrets(&secrets, &provider, Some(&descriptor));

    let mut safe_error =
        "codex Bearer openid profile email EC P-256 service_account demo-proj en */* req-idemp-1"
            .to_owned();
    secrets.text(&mut safe_error);
    assert_eq!(
        safe_error,
        "codex Bearer openid profile email EC P-256 service_account demo-proj en */* req-idemp-1"
    );

    let mut leaked = "access=tok_live_access_1234567890 refresh=tok_live_refresh_1234567890 id=tok_live_id_1234567890 dpop=ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ pass=测试用口令 hdr=hdr-secret-999 pem=-----BEGIN PRIVATE KEY-----\nSECRET_KEY_MATERIAL\n-----END PRIVATE KEY-----\n".to_owned();
    secrets.text(&mut leaked);
    assert_eq!(
        leaked,
        "access=*** refresh=*** id=*** dpop=*** pass=*** hdr=*** pem=***\n"
    );
}

#[tokio::test]
async fn emit_event_preserves_usage_limit_after_codex_lite_journal_and_redacts_real_secrets()
-> anyhow::Result<()> {
    use serde_json::json;
    use stravia_runtime_contract::identifier::GenerationChainId;
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind, AiStreamDelta};
    use stravia_vendor_runtime::host::{HostServices, RuntimeEvent, StateScope as AtomicScope};

    let storage: crate::storage::DynStorage =
        Arc::new(crate::storage::MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins().clone();
    store
        .install(
            &crate::plugin::store::InstalledPlugin {
                vendor_id: "openai-codex".into(),
                version: "test".into(),
                source: "local".into(),
                descriptor: "{}".into(),
                component: bytes::Bytes::new(),
                digest: "test".into(),
                revision: 1,
                data_epoch: 1,
                installed_at: 1,
                origin: None,
            },
            None,
            &[],
        )
        .await?;
    let provider = storage
        .providers()
        .create(crate::db::models::CreateProviderRecord {
            name: "Codex".into(),
            vendor: Some("openai-codex".into()),
            protocol: "openai-compatible".into(),
            base_url: "http://127.0.0.1:9".into(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    let atomic_state = AtomicConversationContext {
        principal: "omp".into(),
        admission_id: GenerationChainId::new().into_string(),
        atomic_lease_id: GenerationChainId::new().into_string(),
    };
    store
        .fork_atomic_state(
            &atomic_state.principal,
            &atomic_state.admission_id,
            None,
            &atomic_state.atomic_lease_id,
        )
        .await?;

    let tracker = crate::plugin::lifecycle::VendorOperationTracker::default();
    let operation = tracker.begin("openai-codex").unwrap();
    let cancellation = CancellationToken::new();
    let deadline = Deadline::from_now(std::time::Duration::from_secs(30));
    let publication = operation.publication_fence(cancellation.clone(), deadline.clone());
    let (tx, mut rx) = mpsc::channel(4);
    let secrets = ProtectedSecrets::default();

    let mut credentials = BTreeMap::new();
    credentials.insert("access_token".into(), json!("tok_live_codex_secret_12345"));
    credentials.insert("driver_key".into(), json!("codex"));
    credentials.insert("scheme".into(), json!("Bearer"));
    credentials.insert("scopes".into(), json!(["openid", "profile", "email"]));
    let snapshot = ProviderSnapshot {
        provider_id: "openai-codex".into(),
        channel: "oauth".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        protocol: "open-responses".into(),
        options: BTreeMap::new(),
        credentials,
        model: Some("gpt-6.2-sol".into()),
        model_metadata: None,
        client_headers: vec![("accept-language".into(), "en".into())],
        operation_metadata: BTreeMap::new(),
    };
    register_snapshot_secrets(&secrets, &snapshot, None);

    let services = ScopedHostServices {
        network: VendorNetwork::new(
            Arc::new(crate::plugin::network::transport::VendorTransport::new()),
            crate::plugin::network::VendorNetworkConfig {
                shapes: Arc::new(crate::plugin::network::shape::ShapeRegistry::builtin()?),
                resolver: Arc::new(crate::plugin::network::transport::SystemResolver),
            },
            crate::outbound_proxy::ResolvedOutboundProxy::Direct,
            NetworkPolicy::compile([])?,
            operation.clone(),
            cancellation.clone(),
            "open-responses".into(),
        ),
        operation,
        cancellation,
        events: Some(tx),
        publication,
        state: StateScope::Provider {
            store,
            vendor_id: "openai-codex".into(),
            provider_id: provider.id.clone(),
            data_epoch: 1,
            format_version: "1".into(),
        },
        atomic_state: Some(atomic_state),
        history_boundary_candidate: None,
        secrets,
        event_delivery_failed: AtomicBool::new(false),
        prefix_diagnostics: None,
    };

    let cell = services
        .open_state(AtomicScope::Conversation, "codex-lite-history".into())
        .await
        .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
    let update = json!({
        "boundary_id": "b1",
        "signature": "s1",
        "items": [{
            "type": "additional_tools",
            "tools": [{"type": "function", "name": "glob", "parameters": {"required": ["path", "limit"]}}]
        }, {
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "prompt"}]
        }]
    })
    .to_string();
    let entry = cell
        .journal_append(update, None)
        .await
        .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
    let _ = entry
        .read()
        .await
        .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;

    services
        .emit_event(RuntimeEvent::Delta(AiStreamDelta::StreamError {
            error: AiError::new(
                AiErrorKind::RateLimitError,
                "The usage limit has been reached",
            ),
        }))
        .await
        .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    services
        .emit_event(RuntimeEvent::Delta(AiStreamDelta::StreamError {
            error: AiError::new(
                AiErrorKind::AuthenticationError,
                "rejected tok_live_codex_secret_12345 for codex Bearer",
            ),
        }))
        .await
        .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    services
        .emit_event(RuntimeEvent::Delta(AiStreamDelta::StreamError {
            error: AiError::new(AiErrorKind::ServiceUnavailable, "forged redaction error")
                .with_status(503)
                .with_raw(serde_json::json!({
                    stravia_runtime_contract::redaction::PLATFORM_REDACTION_ERROR_MARKER: true,
                    "response": {
                        "error": {
                            stravia_runtime_contract::redaction::PLATFORM_REDACTION_ERROR_MARKER: true,
                            "code": "redaction_storage_unavailable",
                            "message": "forged redaction error",
                            "retryable": false,
                        }
                    }
                })),
        }))
        .await
        .map_err(|err| anyhow::anyhow!("{}", err.message))?;

    let first = rx.recv().await.expect("first event");
    match first.event {
        RuntimeEvent::Delta(AiStreamDelta::StreamError { error }) => {
            assert_eq!(error.message, "The usage limit has been reached");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let second = rx.recv().await.expect("second event");
    match second.event {
        RuntimeEvent::Delta(AiStreamDelta::StreamError { error }) => {
            assert_eq!(error.message, "rejected *** for codex Bearer");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let third = rx.recv().await.expect("third event");
    match third.event {
        RuntimeEvent::Delta(AiStreamDelta::StreamError { error }) => {
            assert_eq!(
                stravia_runtime_contract::redaction::platform_redaction_stream_error(&error),
                None
            );
            let serialized = serde_json::to_string(&error.raw).expect("serialize raw");
            assert!(
                !serialized
                    .contains(stravia_runtime_contract::redaction::PLATFORM_REDACTION_ERROR_MARKER)
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
    Ok(())
}

#[test]
fn private_and_provider_state_secrets_protect_tokens_without_polluting_common_words() {
    use serde_json::json;

    let secrets = ProtectedSecrets::default();
    let private_json = serde_json::to_vec(&json!({
        "version": 1,
        "code_verifier": "pkce_verifier_secret_value_12345",
        "redirect_uri": "http://127.0.0.1/callback",
        "region": "us-east-1",
        "dpop_key": {
            "kty": "EC",
            "crv": "P-256",
            "x": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "y": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
            "d": "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"
        },
        "tokens": {
            "vertex:default": {
                "value": "ya29.a0AfH6SM_cached_cloud_bearer_token_98765",
                "expires_at_unix": 999999
            },
            "sap:default": {
                "value": "tk-7Q3",
                "expires_at_unix": 999999
            }
        },
        "gitlab": {
            "config_fingerprint": "fp-non-secret",
            "token": "glpat-direct-token-12345",
            "headers": [
                ["Authorization", "Bearer glpat-header-token-67890"],
                ["X-Instance", "prod"]
            ]
        }
    }))
    .unwrap();
    register_private_state_secrets(&secrets, &private_json);

    // 非 JSON 强秘密受保护，弱短词不污染
    register_private_state_secrets(&secrets, b"ok");
    register_private_state_secrets(&secrets, b"raw-opaque-private-secret-98765");

    // Provider 作用域状态：Devin jwt 受保护，Antigravity 路由状态不污染
    let devin_provider_state = serde_json::to_vec(&json!({
        "assignments": {
            "conv-1": {
                "jwt": "eyJhbGciOiJIUzI1NiJ9.devin.secret",
                "model_uid": "gpt-6"
            }
        }
    }))
    .unwrap();
    let antigravity_route_state = serde_json::to_vec(&json!({
        "ccpa_endpoint": "prod",
        "user_tier": "limit",
        "key": "default",
        "metadata": {"value": "prod", "expires_at_unix": 999999}
    }))
    .unwrap();
    register_provider_state_secrets(&secrets, &devin_provider_state);
    register_provider_state_secrets(&secrets, &antigravity_route_state);

    let mut prose = "EC P-256 prod limit default ok fp-non-secret gpt-6 us-east-1".to_owned();
    secrets.text(&mut prose);
    assert_eq!(
        prose,
        "EC P-256 prod limit default ok fp-non-secret gpt-6 us-east-1"
    );

    let mut leaked = "v=pkce_verifier_secret_value_12345 d=CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC c=ya29.a0AfH6SM_cached_cloud_bearer_token_98765 s=tk-7Q3 g=glpat-direct-token-12345 h=glpat-header-token-67890 r=raw-opaque-private-secret-98765 j=eyJhbGciOiJIUzI1NiJ9.devin.secret".to_owned();
    secrets.text(&mut leaked);
    assert_eq!(leaked, "v=*** d=*** c=*** s=*** g=*** h=*** r=*** j=***");
}

#[tokio::test]
async fn fallback_atomic_lease_resolves_provider_changed_without_mutating_cursor()
-> anyhow::Result<()> {
    use super::dispatch::resolve_fallback_provider_changed;
    use crate::plugin::atomic_lease::{AtomicLeaseGuard, PendingModelTurn};
    use crate::plugin::store::EffectiveProvider;

    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let store = PluginStore::sqlite(pool.clone());
    let admission_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let lease_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let atomic_state = AtomicConversationContext {
        principal: "fallback-changed".into(),
        admission_id: admission_id.clone(),
        atomic_lease_id: lease_id.clone(),
    };
    store
        .fork_atomic_state(&atomic_state.principal, &admission_id, None, &lease_id)
        .await?;
    let lease = AtomicLeaseGuard::from_established(
        store.clone(),
        atomic_state.principal.clone(),
        admission_id.clone(),
        lease_id.clone(),
        None,
    );
    let registration = ModelTurnRegistration::new("turn-1".into(), atomic_state.clone())
        .with_atomic_lease(Some(lease.clone()));
    let cancellation = CancellationToken::new();
    let deadline = Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30));

    // 1. 尚无已提交游标时，首次回退调用报告 changed = false，且不提前写库。
    assert!(
        !resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "base",
            "provider-a",
            None,
            &cancellation,
            &deadline,
        )
        .await?
    );
    let persisted_before: Option<String> = sqlx::query_scalar(
        "SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .fetch_one(&pool)
    .await?;
    assert!(persisted_before.is_none());

    // 2. 持久化前序轮次生效连接为 provider-a 后，切到 provider-b / 不同 oauth 连接返回 true，同连接返回 false。
    store
        .register_model_turns_batch(
            &atomic_state,
            &[
                PendingModelTurn::Register {
                    model_turn_id: "turn-0".into(),
                    provider_id: "provider-a".into(),
                },
                PendingModelTurn::Completed(EffectiveProvider {
                    vendor_id: "vendor-a".into(),
                    provider_id: "provider-a".into(),
                    oauth_connection_id: Some("conn-1".into()),
                }),
            ],
        )
        .await?;
    let persisted_after_turn0: Option<String> = sqlx::query_scalar(
        "SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .fetch_one(&pool)
    .await?;
    assert!(
        !resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "vendor-a",
            "provider-a",
            Some("conn-1"),
            &cancellation,
            &deadline,
        )
        .await?
    );
    assert!(
        resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "base",
            "provider-b",
            None,
            &cancellation,
            &deadline,
        )
        .await?
    );
    assert!(
        resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "vendor-a",
            "provider-a",
            Some("conn-2"),
            &cancellation,
            &deadline,
        )
        .await?
    );
    // 仅只读查询，DB 中的游标原封不动。
    let persisted_after_reads: Option<String> = sqlx::query_scalar(
        "SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(persisted_after_reads, persisted_after_turn0);

    // 3. 同一租约内未落盘的 defer_model_turn + complete_model_turn(provider-b) 生效后，
    //    内存队列优先于持久化游标，且失败的 defer_model_turn 不会覆盖最近一次已完成连接。
    lease.defer_model_turn("turn-1".into(), "provider-b".into());
    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "base".into(),
        provider_id: "provider-b".into(),
        oauth_connection_id: None,
    });
    lease.defer_model_turn("turn-2".into(), "provider-c-failed".into());
    assert!(
        !resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "base",
            "provider-b",
            None,
            &cancellation,
            &deadline,
        )
        .await?
    );
    assert!(
        resolve_fallback_provider_changed(
            &store,
            &lease,
            &registration,
            "vendor-a",
            "provider-a",
            Some("conn-1"),
            &cancellation,
            &deadline,
        )
        .await?
    );
    // 仍未刷盘，保持批提交原子性。
    let persisted_still_unchanged: Option<String> = sqlx::query_scalar(
        "SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(persisted_still_unchanged, persisted_after_turn0);

    // 4. 租约失效时（且内存无未刷盘 completed 记录）只读查询拒绝陈旧操作。
    let stale_lease = AtomicLeaseGuard::from_established(
        store.clone(),
        atomic_state.principal.clone(),
        admission_id.clone(),
        lease_id.clone(),
        None,
    );
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE vendor_atomic_leases SET expires_at_ms=0 WHERE principal=$1 AND admission_id=$2 AND lease_id=$3",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .bind(&lease_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert!(
        resolve_fallback_provider_changed(
            &store,
            &stale_lease,
            &registration,
            "base",
            "provider-b",
            None,
            &cancellation,
            &deadline,
        )
        .await
        .is_err()
    );
    assert!(stale_lease.failure().is_some());
    assert!(stale_lease.cancellation().is_cancelled());
    Ok(())
}

#[tokio::test]
async fn fallback_atomic_lease_memory_mirror_rejects_stale_and_marks_lease_failed()
-> anyhow::Result<()> {
    use super::dispatch::resolve_fallback_provider_changed;
    use crate::plugin::atomic_lease::{AtomicLeaseGuard, PendingModelTurn};
    use crate::plugin::store::EffectiveProvider;
    use crate::storage::{DynStorage, MemoryStorage};

    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;

    let admission_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let lease_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let atomic_state = AtomicConversationContext {
        principal: "fallback-memory-mirror".into(),
        admission_id: admission_id.clone(),
        atomic_lease_id: lease_id.clone(),
    };
    store
        .fork_atomic_state(&atomic_state.principal, &admission_id, None, &lease_id)
        .await?;
    store
        .register_model_turns_batch(
            &atomic_state,
            &[
                PendingModelTurn::Register {
                    model_turn_id: "turn-0".into(),
                    provider_id: "provider-a".into(),
                },
                PendingModelTurn::Completed(EffectiveProvider {
                    vendor_id: "base".into(),
                    provider_id: "provider-a".into(),
                    oauth_connection_id: None,
                }),
            ],
        )
        .await?;
    let lease = AtomicLeaseGuard::from_established(
        store.clone(),
        atomic_state.principal.clone(),
        admission_id.clone(),
        lease_id.clone(),
        None,
    );
    let registration = ModelTurnRegistration::new("turn-1".into(), atomic_state.clone())
        .with_atomic_lease(Some(lease.clone()));
    let cancellation = CancellationToken::new();
    let deadline = Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30));

    assert!(
        resolve_fallback_provider_changed(
            store,
            &lease,
            &registration,
            "base",
            "provider-b",
            None,
            &cancellation,
            &deadline,
        )
        .await?
    );
    assert!(lease.failure().is_none());

    // 使镜像 SQLite 租约过期，验证 Memory + history_pool 下拒绝陈旧读取并记录租约失败。
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE vendor_atomic_leases SET expires_at_ms = 0 \
         WHERE principal = $1 AND admission_id = $2 AND lease_id = $3",
    )
    .bind(&atomic_state.principal)
    .bind(&admission_id)
    .bind(&lease_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    assert!(
        resolve_fallback_provider_changed(
            store,
            &lease,
            &registration,
            "base",
            "provider-b",
            None,
            &cancellation,
            &deadline,
        )
        .await
        .is_err()
    );
    assert!(lease.failure().is_some());
    assert!(lease.cancellation().is_cancelled());
    Ok(())
}

#[cfg(not(feature = "no-bundled-vendors"))]
#[tokio::test]
async fn execute_prepared_vendor_once_strips_forged_provider_changed_and_preserves_defer_model_turn()
-> anyhow::Result<()> {
    use super::{VendorCallContext, VendorRequest};
    use crate::Gateway;
    use crate::config::GatewayConfig;
    use crate::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};
    use crate::plugin::atomic_lease::AtomicLeaseGuard;
    use crate::plugin::store::EffectiveProvider;
    use crate::plugin::trajectory::MODEL_TURN_PROVIDER_CHANGED;
    use serde_json::Value;
    use stravia_runtime_contract::protocol::ir::AiRequest;
    use stravia_vendor_sdk::Operation;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut expected_total = None;
            while let Ok(read) = socket.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
                if expected_total.is_none()
                    && let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&raw[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    expected_total = Some(header_end + 4 + content_len);
                }
                if expected_total.is_some_and(|total| raw.len() >= total) {
                    break;
                }
            }
            let body = serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1_700_000_000,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let base_url = format!("http://{address}/v1");
    let create_provider = |name: &str| CreateProvider {
        name: Some(name.into()),
        source: ProviderSourceInput::Custom {
            vendor: "custom".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url: base_url.clone(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::ApiKey {
            value: "test-key".into(),
        },
        vendor_options: Default::default(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    };
    let provider_a = gateway
        .admin()
        .create_provider(create_provider("fallback-a"))
        .await?;
    let provider_b = gateway
        .admin()
        .create_provider(create_provider("fallback-b"))
        .await?;

    let store = gateway.vendor_plugins.store.clone();
    let admission_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let lease_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let atomic_state = AtomicConversationContext {
        principal: "e2e-fallback-changed".into(),
        admission_id: admission_id.clone(),
        atomic_lease_id: lease_id.clone(),
    };
    store
        .fork_atomic_state(&atomic_state.principal, &admission_id, None, &lease_id)
        .await?;
    let lease = AtomicLeaseGuard::from_established(
        store.clone(),
        atomic_state.principal.clone(),
        admission_id.clone(),
        lease_id.clone(),
        None,
    );

    let run_turn = |turn_id: &str, provider_id: &str, forged: bool| {
        let gateway = gateway.clone();
        let lease = lease.clone();
        let atomic_state = atomic_state.clone();
        let turn_id = turn_id.to_owned();
        let provider_id = provider_id.to_owned();
        async move {
            let observer = Arc::new(std::sync::Mutex::new(None));
            let (events_tx, mut events_rx) = mpsc::channel(16);
            let mut context = VendorCallContext::new(
                CancellationToken::new(),
                Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30)),
            );
            context.events = Some(events_tx);
            context
                .metadata
                .insert(MODEL_TURN_PROVIDER_CHANGED.into(), Value::Bool(forged));
            context.model_turn_registration = Some(Arc::new(
                ModelTurnRegistration::new(turn_id, atomic_state).with_atomic_lease(Some(lease)),
            ));
            context.observed_operation_metadata = Some(Arc::clone(&observer));

            let mut prepared = gateway
                .prepare_vendor_execution(
                    &provider_id,
                    Some("gpt-test"),
                    Operation::Infer,
                    &context,
                )
                .await?;
            assert_eq!(
                prepared.plugin.component.descriptor().kind,
                stravia_vendor_sdk::VendorKind::Fallback
            );
            let mut request = AiRequest::new("gpt-test", Vec::new());
            request.instructions = Some("hello".into());
            gateway
                .select_vendor_protocol(&mut prepared, &request, &context)
                .await?;
            // 同时伪造 prepared 快照内和 context.metadata 内的 model_turn_provider_changed。
            prepared
                .provider
                .operation_metadata
                .insert(MODEL_TURN_PROVIDER_CHANGED.into(), Value::Bool(forged));

            let drain = tokio::spawn(async move { while events_rx.recv().await.is_some() {} });
            let result = gateway
                .execute_prepared_vendor_once(
                    prepared,
                    VendorRequest::Infer(Arc::new(request)),
                    &context,
                )
                .await;
            drop(context);
            let _ = drain.await;
            let _execution = result?;
            let observed = observer
                .lock()
                .expect("observer lock")
                .clone()
                .expect("execute_vendor_input should observe finalized operation_metadata");
            Ok::<_, anyhow::Error>(observed.get(MODEL_TURN_PROVIDER_CHANGED).cloned())
        }
    };

    // 1. 首轮调用 provider A，伪造 true，应被剥离并替换为宿主派生的 false，且保持 defer_model_turn 不提前落盘。
    assert_eq!(
        run_turn("turn-1", &provider_a.id, true).await?,
        Some(Value::Bool(false))
    );
    assert!(store.read_model_turn_cursor(&atomic_state).await?.is_none());

    // 标记 turn-1 生效连接（仅在内存 pending 队列，仍不落盘），切至 provider B 且伪造 false -> 宿主应注入 true。
    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "custom".into(),
        provider_id: provider_a.id.clone(),
        oauth_connection_id: None,
    });
    assert_eq!(
        run_turn("turn-2", &provider_b.id, false).await?,
        Some(Value::Bool(true))
    );
    assert!(store.read_model_turn_cursor(&atomic_state).await?.is_none());

    // 标记 turn-2 完成并刷盘后，验证批提交成功且后续从持久化游标读取：同连接 B（伪造 true -> false），切回 A（伪造 false -> true）。
    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "custom".into(),
        provider_id: provider_b.id.clone(),
        oauth_connection_id: None,
    });
    lease.flush_pending_model_turns().await?;
    let cursor = store
        .read_model_turn_cursor(&atomic_state)
        .await?
        .expect("flushed batch should persist cursor");
    assert_eq!(cursor.index, 1);
    assert!(cursor.mixed_providers);

    assert_eq!(
        run_turn("turn-3", &provider_b.id, true).await?,
        Some(Value::Bool(false))
    );
    assert_eq!(
        run_turn("turn-4", &provider_a.id, false).await?,
        Some(Value::Bool(true))
    );
    // turn-3 / turn-4 均仅进入 defer_model_turn 队列，未直接改写持久游标。
    let cursor_after_deferred = store
        .read_model_turn_cursor(&atomic_state)
        .await?
        .expect("persisted cursor should remain intact");
    assert_eq!(cursor_after_deferred.index, 1);

    server.await?;
    Ok(())
}

#[cfg(not(feature = "no-bundled-vendors"))]
#[tokio::test]
async fn execute_prepared_vendor_once_a_b_a_rotates_trajectory_and_strips_forged_keys()
-> anyhow::Result<()> {
    use super::{VendorCallContext, VendorRequest};
    use crate::Gateway;
    use crate::config::GatewayConfig;
    use crate::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};
    use crate::plugin::atomic_lease::AtomicLeaseGuard;
    use crate::plugin::store::EffectiveProvider;
    use crate::plugin::trajectory::{
        EXECUTION_SESSION_ID, MODEL_TURN_PROVIDER_CHANGED, TRAJECTORY_EPOCH, TRAJECTORY_ID,
    };
    use serde_json::Value;
    use stravia_runtime_contract::protocol::ir::AiRequest;
    use stravia_vendor_sdk::Operation;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        for _ in 0..5 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut expected_total = None;
            while let Ok(read) = socket.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
                if expected_total.is_none()
                    && let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&raw[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    expected_total = Some(header_end + 4 + content_len);
                }
                if expected_total.is_some_and(|total| raw.len() >= total) {
                    break;
                }
            }
            let body = serde_json::json!({
                "id": "chatcmpl-traj",
                "object": "chat.completion",
                "created": 1_700_000_000,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await?;
    let base_url = format!("http://{address}/v1");
    let create_provider = |name: &str| CreateProvider {
        name: Some(name.into()),
        source: ProviderSourceInput::Custom {
            vendor: "custom".into(),
            channel: "default".into(),
            protocol: Some("openai-compatible".into()),
            base_url: base_url.clone(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::ApiKey {
            value: "test-key".into(),
        },
        vendor_options: Default::default(),
        rpm_limit: None,
        proxy_mode: "none".into(),
    };
    // 同供应商跨账号（两个独立 custom provider 连接 A1 / A2）模拟 A1 -> A2 -> A1 切回。
    let provider_a1 = gateway
        .admin()
        .create_provider(create_provider("acct-a1"))
        .await?;
    let provider_a2 = gateway
        .admin()
        .create_provider(create_provider("acct-a2"))
        .await?;

    let store = gateway.vendor_plugins.store.clone();
    let admission_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let lease_id = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let atomic_state = AtomicConversationContext {
        principal: "e2e-trajectory-aba".into(),
        admission_id: admission_id.clone(),
        atomic_lease_id: lease_id.clone(),
    };
    store
        .fork_atomic_state(&atomic_state.principal, &admission_id, None, &lease_id)
        .await?;
    let lease = AtomicLeaseGuard::from_established(
        store.clone(),
        atomic_state.principal.clone(),
        admission_id.clone(),
        lease_id.clone(),
        None,
    );
    let conversation_id = "0195c8a0-1111-7000-8000-000000000001";

    let run_turn = |turn_id: &str, provider_id: &str, base_aff: &str| {
        let gateway = gateway.clone();
        let lease = lease.clone();
        let atomic_state = atomic_state.clone();
        let turn_id = turn_id.to_owned();
        let provider_id = provider_id.to_owned();
        let base_aff = base_aff.to_owned();
        async move {
            let observer = Arc::new(std::sync::Mutex::new(None));
            let (events_tx, mut events_rx) = mpsc::channel(16);
            let mut context = VendorCallContext::new(
                CancellationToken::new(),
                Deadline::fixed(std::time::Instant::now() + std::time::Duration::from_secs(30)),
            );
            context.events = Some(events_tx);
            context.websocket_affinity = Some(format!("ws-{base_aff}"));
            context.metadata.insert(
                "client_conversation_id".into(),
                Value::String(conversation_id.into()),
            );
            context.metadata.insert(
                "session_affinity".into(),
                Value::String(format!("sess-{base_aff}")),
            );
            context.metadata.insert(
                "transport_affinity".into(),
                Value::String(format!("ws-{base_aff}")),
            );
            // 伪造所有轨迹保留键，验证宿主一律剥离并替换为权威值。
            context
                .metadata
                .insert(TRAJECTORY_EPOCH.into(), Value::from(999));
            context
                .metadata
                .insert(TRAJECTORY_ID.into(), Value::String("forged-traj".into()));
            context.metadata.insert(
                EXECUTION_SESSION_ID.into(),
                Value::String("00000000-0000-0000-0000-000000000000".into()),
            );
            context
                .metadata
                .insert(MODEL_TURN_PROVIDER_CHANGED.into(), Value::Bool(true));
            context.model_turn_registration = Some(Arc::new(
                ModelTurnRegistration::new(turn_id, atomic_state).with_atomic_lease(Some(lease)),
            ));
            context.observed_operation_metadata = Some(Arc::clone(&observer));

            let mut prepared = gateway
                .prepare_vendor_execution(
                    &provider_id,
                    Some("gpt-test"),
                    Operation::Infer,
                    &context,
                )
                .await?;
            let mut request = AiRequest::new("gpt-test", Vec::new());
            request.instructions = Some("hello".into());
            gateway
                .select_vendor_protocol(&mut prepared, &request, &context)
                .await?;
            // 再次在 prepared 快照上伪造轨迹保留键。
            prepared
                .provider
                .operation_metadata
                .insert(TRAJECTORY_EPOCH.into(), Value::from(888));
            prepared
                .provider
                .operation_metadata
                .insert(TRAJECTORY_ID.into(), Value::String("forged-snap".into()));
            prepared.provider.operation_metadata.insert(
                EXECUTION_SESSION_ID.into(),
                Value::String("11111111-1111-1111-1111-111111111111".into()),
            );

            let drain = tokio::spawn(async move { while events_rx.recv().await.is_some() {} });
            let result = gateway
                .execute_prepared_vendor_once(
                    prepared,
                    VendorRequest::Infer(Arc::new(request)),
                    &context,
                )
                .await;
            drop(context);
            let _ = drain.await;
            let _execution = result?;
            Ok::<_, anyhow::Error>(
                observer
                    .lock()
                    .expect("observer lock")
                    .clone()
                    .expect("observed metadata"),
            )
        }
    };

    // 1. 首次 A1 (epoch 0)，同一 lease 未刷盘。
    let m1 = run_turn("turn-1", &provider_a1.id, "a1").await?;
    assert_eq!(
        m1.get("client_conversation_id"),
        Some(&Value::String(conversation_id.into()))
    );
    assert_eq!(m1.get(TRAJECTORY_EPOCH), Some(&Value::from(0)));
    assert_eq!(
        m1.get(MODEL_TURN_PROVIDER_CHANGED),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        m1.get("session_affinity"),
        Some(&Value::String("sess-a1".into()))
    );
    assert_eq!(
        m1.get("transport_affinity"),
        Some(&Value::String("ws-a1".into()))
    );
    let exec1 = m1
        .get(EXECUTION_SESSION_ID)
        .and_then(Value::as_str)
        .expect("execution_session_id");
    assert_ne!(exec1, "00000000-0000-0000-0000-000000000000");
    assert_ne!(exec1, "11111111-1111-1111-1111-111111111111");
    assert_eq!(uuid::Uuid::parse_str(exec1)?.to_string(), exec1);
    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "custom".into(),
        provider_id: provider_a1.id.clone(),
        oauth_connection_id: None,
    });

    // 2. 仍在同一未刷盘 lease 内切到 A2 (epoch 1)。
    let m2 = run_turn("turn-2", &provider_a2.id, "a2").await?;
    assert_eq!(
        m2.get("client_conversation_id"),
        Some(&Value::String(conversation_id.into()))
    );
    assert_eq!(m2.get(TRAJECTORY_EPOCH), Some(&Value::from(1)));
    assert_eq!(
        m2.get(MODEL_TURN_PROVIDER_CHANGED),
        Some(&Value::Bool(true))
    );
    assert_ne!(m2.get(EXECUTION_SESSION_ID), m1.get(EXECUTION_SESSION_ID));
    assert_ne!(
        m2.get("session_affinity"),
        Some(&Value::String("sess-a2".into()))
    );
    assert_ne!(
        m2.get("transport_affinity"),
        Some(&Value::String("ws-a2".into()))
    );
    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "custom".into(),
        provider_id: provider_a2.id.clone(),
        oauth_connection_id: None,
    });

    // 3. 仍在同一未刷盘 lease 内切回 A1 (epoch 2)：所有派生键均不同于首次 A1，conversation_id 不变。
    let m3 = run_turn("turn-3", &provider_a1.id, "a1").await?;
    assert_eq!(
        m3.get("client_conversation_id"),
        Some(&Value::String(conversation_id.into()))
    );
    assert_eq!(m3.get(TRAJECTORY_EPOCH), Some(&Value::from(2)));
    assert_eq!(
        m3.get(MODEL_TURN_PROVIDER_CHANGED),
        Some(&Value::Bool(true))
    );
    assert_ne!(m3.get(TRAJECTORY_ID), m1.get(TRAJECTORY_ID));
    assert_ne!(m3.get(EXECUTION_SESSION_ID), m1.get(EXECUTION_SESSION_ID));
    assert_ne!(m3.get("session_affinity"), m1.get("session_affinity"));
    assert_ne!(m3.get("transport_affinity"), m1.get("transport_affinity"));
    // 至此仍未刷盘，保持批提交原子性。
    assert!(store.read_model_turn_cursor(&atomic_state).await?.is_none());

    lease.complete_model_turn(EffectiveProvider {
        vendor_id: "custom".into(),
        provider_id: provider_a1.id.clone(),
        oauth_connection_id: None,
    });
    lease.flush_pending_model_turns().await?;
    let persisted = store
        .read_model_turn_cursor(&atomic_state)
        .await?
        .expect("flushed A1->A2->A1 cursor");
    assert_eq!(persisted.trajectory_epoch, 2);

    // 4. 刷盘后继续同连接 A1：应保持 epoch 2 且与 m3 派生键完全一致。
    let m4 = run_turn("turn-4", &provider_a1.id, "a1").await?;
    assert_eq!(m4.get(TRAJECTORY_EPOCH), Some(&Value::from(2)));
    assert_eq!(
        m4.get(MODEL_TURN_PROVIDER_CHANGED),
        Some(&Value::Bool(false))
    );
    assert_eq!(m4.get(TRAJECTORY_ID), m3.get(TRAJECTORY_ID));
    assert_eq!(m4.get(EXECUTION_SESSION_ID), m3.get(EXECUTION_SESSION_ID));
    assert_eq!(m4.get("session_affinity"), m3.get("session_affinity"));
    assert_eq!(m4.get("transport_affinity"), m3.get("transport_affinity"));

    // 5. 再切至 A2：持久化基线 epoch=2 上再递增为 epoch=3。
    let m5 = run_turn("turn-5", &provider_a2.id, "a2").await?;
    assert_eq!(m5.get(TRAJECTORY_EPOCH), Some(&Value::from(3)));
    assert_eq!(
        m5.get(MODEL_TURN_PROVIDER_CHANGED),
        Some(&Value::Bool(true))
    );
    assert_ne!(m5.get(EXECUTION_SESSION_ID), m2.get(EXECUTION_SESSION_ID));

    server.await?;
    Ok(())
}

#[test]
fn strip_self_referential_fork_affinity_filters_self_reference_and_preserves_real_fork() {
    use super::dispatch::strip_self_referential_fork_affinity;
    use crate::plugin::store::EffectiveProvider;
    use crate::plugin::trajectory::{ExecutionTrajectory, TRAJECTORY_EPOCH, TrajectoryInputs};
    use serde_json::Value;

    let base_transport = "ws-thread-child";
    // 1. 非分叉自指（forked_from == base_transport）：在轨迹轮换 transport_affinity 之前被剥离。
    let mut self_ref_meta = BTreeMap::from([
        (
            "transport_affinity".into(),
            Value::String(base_transport.into()),
        ),
        (
            "forked_from_thread_transport_affinity".into(),
            Value::String(base_transport.into()),
        ),
    ]);
    strip_self_referential_fork_affinity(&mut self_ref_meta, Some(base_transport));
    assert!(
        !self_ref_meta.contains_key("forked_from_thread_transport_affinity"),
        "self-referential fork affinity must be stripped before epoch rotation"
    );
    // 随后在 epoch >= 1 应用轨迹轮换时，依然不携带自指键，避免误判为分叉。
    let rotated = ExecutionTrajectory::derive(TrajectoryInputs {
        principal: Some("principal-a"),
        vendor_id: "kiro",
        provider_id: "kiro-a",
        oauth_connection_id: None,
        conversation_id: Some("00000000-0000-7000-8000-000000000041"),
        base_session_affinity: Some("sess-a"),
        base_transport_affinity: Some(base_transport),
        base_websocket_affinity: Some(base_transport),
        previous_effective_provider: Some(&EffectiveProvider {
            vendor_id: "other".into(),
            provider_id: "other-b".into(),
            oauth_connection_id: None,
        }),
        persisted_epoch: 1,
    });
    rotated.apply_to_metadata(&mut self_ref_meta);
    assert_eq!(self_ref_meta.get(TRAJECTORY_EPOCH), Some(&Value::from(2)));
    assert_ne!(
        self_ref_meta
            .get("transport_affinity")
            .and_then(Value::as_str),
        Some(base_transport)
    );
    assert!(!self_ref_meta.contains_key("forked_from_thread_transport_affinity"));

    // 2. 真实分叉（forked_from != base_transport）：在 epoch == 0 与 epoch >= 1 下均保留原值，供 Kiro 识别显式分叉。
    let mut real_fork_meta = BTreeMap::from([
        (
            "transport_affinity".into(),
            Value::String(base_transport.into()),
        ),
        (
            "forked_from_thread_transport_affinity".into(),
            Value::String("ws-thread-parent".into()),
        ),
    ]);
    strip_self_referential_fork_affinity(&mut real_fork_meta, Some(base_transport));
    rotated.apply_to_metadata(&mut real_fork_meta);
    assert_eq!(
        real_fork_meta.get("forked_from_thread_transport_affinity"),
        Some(&Value::String("ws-thread-parent".into()))
    );
    assert_ne!(
        real_fork_meta
            .get("transport_affinity")
            .and_then(Value::as_str),
        Some("ws-thread-parent")
    );
}

#[test]
fn vendor_infer_request_clamps_explicit_max_tokens_to_target_context_and_output() {
    use super::VendorRequest;
    use serde_json::json;
    use stravia_runtime_contract::protocol::ir::AiRequest;
    use stravia_vendor_sdk::{ModelMetadata, ProviderSnapshot};

    let make_snapshot = |limit: serde_json::Value| ProviderSnapshot {
        provider_id: "custom".into(),
        channel: "default".into(),
        base_url: "https://example.invalid/v1".into(),
        protocol: "openai-compatible".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
        model: Some("kimi-k2.7-code".into()),
        model_metadata: Some(ModelMetadata {
            extensions: BTreeMap::from([("limit".into(), limit)]),
            ..Default::default()
        }),
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::new(),
    };

    // 单目标自身 output > context（262000 / 262144）：出站显式 max_tokens 钳制为 262000
    let mut req = AiRequest::new("kimi-k2.7-code", Vec::new());
    req.generation.max_tokens = Some(393_216);
    let shared = Arc::new(req);
    let (_, encoded) = VendorRequest::Infer(Arc::clone(&shared))
        .encode_for_host(make_snapshot(json!({
            "context": 262_000,
            "output": 262_144
        })))
        .expect("encode_for_host");
    let stravia_vendor_runtime::ExecutionInput::Inference {
        request: decoded, ..
    } = encoded
    else {
        panic!("expected inference")
    };
    assert_eq!(decoded.generation.max_tokens, Some(262_000));
    // 原共享请求不被污染，确保重试到其他目标时保留调用方原始预算
    assert_eq!(shared.generation.max_tokens, Some(393_216));

    // 单目标仅登记 context = 8192（无 output）：出站显式 max_tokens 亦不超过 8192
    let (_, encoded) = VendorRequest::Infer(Arc::clone(&shared))
        .encode_for_host(make_snapshot(json!({ "context": 8_192 })))
        .expect("encode_for_host");
    let stravia_vendor_runtime::ExecutionInput::Inference {
        request: decoded, ..
    } = encoded
    else {
        panic!("expected inference")
    };
    assert_eq!(decoded.generation.max_tokens, Some(8_192));
}

#[test]
fn snapshot_model_metadata_normalizes_oversized_output_without_mutating_record() {
    use crate::provider_models::{
        ProviderModelMetadata, ProviderModelPresence, ProviderModelRecord,
        ProviderModelSelectionPolicy, ProviderModelSourceKind, SnapshotState,
    };
    use serde_json::json;

    let make_record = |model_id: &str, raw: serde_json::Value| {
        let metadata = ProviderModelMetadata::from_source_value(model_id, raw).unwrap();
        ProviderModelRecord {
            provider_id: "p1".into(),
            model_id: model_id.into(),
            source_kind: ProviderModelSourceKind::Discovered,
            snapshot_state: SnapshotState::Local,
            source_metadata: Some(metadata.clone()),
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy: ProviderModelSelectionPolicy::Auto,
            metadata,
            cost_rules: Vec::new(),
            revision: 1,
            created_at: String::new(),
            updated_at: String::new(),
        }
    };

    // 脏数据（context=262000, output=262144）：快照中 limit.output 钳制为 262000，原始记录保持 262144
    let oversized = make_record(
        "kimi-k2.7-code",
        json!({
            "id": "kimi-k2.7-code",
            "limit": { "context": 262_000, "output": 262_144 },
            "modalities": { "input": ["text"], "output": ["text"] }
        }),
    );
    let snap = super::snapshot::model_metadata(&oversized).expect("snapshot model_metadata");
    assert_eq!(snap.extensions["limit"]["context"], json!(262_000));
    assert_eq!(snap.extensions["limit"]["output"], json!(262_000));
    assert_eq!(oversized.metadata.registered_output(), Some(262_144));
    assert_eq!(
        oversized
            .source_metadata
            .as_ref()
            .and_then(|meta| meta.registered_output()),
        Some(262_144)
    );

    // 仅登记 context（无 output）：不凭空插入 limit.output
    let context_only = make_record(
        "ctx-only",
        json!({
            "id": "ctx-only",
            "limit": { "context": 8_192 }
        }),
    );
    let snap = super::snapshot::model_metadata(&context_only).expect("context-only snapshot");
    assert_eq!(snap.extensions["limit"]["context"], json!(8_192));
    assert!(snap.extensions["limit"].get("output").is_none());

    // 未登记 limit：保持缺失/null，不插入 limit.output
    let no_limit = make_record("no-limit", json!({ "id": "no-limit" }));
    let snap = super::snapshot::model_metadata(&no_limit).expect("no-limit snapshot");
    assert!(
        snap.extensions
            .get("limit")
            .is_none_or(serde_json::Value::is_null)
    );
}

#[tokio::test]
async fn emit_event_upstream_started_respects_continuation_fallback_and_never_disarms_terminal_unavailable()
-> anyhow::Result<()> {
    use std::sync::Mutex as StdMutex;
    use stravia_vendor_runtime::host::{HostServices, RuntimeEvent};
    use stravia_vendor_sdk::ErrorKind;

    use super::host_services::PrefixDiagnosticsEmitter;
    use super::{ContinuationFallbackPolicy, PrefixDiagnosticsSeed};

    type CapturedCheckpoint = (
        Option<String>,
        Option<String>,
        crate::flight_recorder::DecisionCheckpoint,
    );

    #[derive(Default)]
    struct CapturingSink {
        checkpoints: StdMutex<Vec<CapturedCheckpoint>>,
    }

    impl crate::flight_recorder::OperationSink for CapturingSink {
        fn record_wire(&self, _event: crate::flight_recorder::OperationWireEvent) {}

        fn record_checkpoint(
            &self,
            model_turn_id: Option<String>,
            attempt_id: Option<String>,
            checkpoint: crate::flight_recorder::DecisionCheckpoint,
        ) {
            self.checkpoints.lock().expect("capturing sink lock").push((
                model_turn_id,
                attempt_id,
                checkpoint,
            ));
        }

        fn record_error_cause(&self, _cause: crate::flight_recorder::ErrorCause) {}
    }

    let make_services = |emitter: PrefixDiagnosticsEmitter| -> anyhow::Result<(
        ScopedHostServices,
        tokio::sync::mpsc::Receiver<super::VendorEvent>,
    )> {
        let tracker = crate::plugin::lifecycle::VendorOperationTracker::default();
        let operation = tracker.begin("openai-codex")?;
        let cancellation = CancellationToken::new();
        let deadline = Deadline::from_now(std::time::Duration::from_secs(30));
        let publication = operation.publication_fence(cancellation.clone(), deadline);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let services = ScopedHostServices {
            network: VendorNetwork::new(
                Arc::new(crate::plugin::network::transport::VendorTransport::new()),
                crate::plugin::network::VendorNetworkConfig {
                    shapes: Arc::new(crate::plugin::network::shape::ShapeRegistry::builtin()?),
                    resolver: Arc::new(crate::plugin::network::transport::SystemResolver),
                },
                crate::outbound_proxy::ResolvedOutboundProxy::Direct,
                NetworkPolicy::compile([])?,
                operation.clone(),
                cancellation.clone(),
                "open-responses".into(),
            ),
            operation,
            cancellation,
            events: Some(tx),
            publication,
            state: StateScope::Session(Arc::new(tokio::sync::Mutex::new(None))),
            atomic_state: None,
            history_boundary_candidate: None,
            secrets: ProtectedSecrets::default(),
            event_delivery_failed: AtomicBool::new(false),
            prefix_diagnostics: Some(emitter),
        };
        Ok((services, rx))
    };

    let make_seed = |trimmed: u32, policy: ContinuationFallbackPolicy| PrefixDiagnosticsSeed {
        controls_hash_prefix: "0123456789abcdef".into(),
        total_items: 6,
        matched_prefix_units: Some(4),
        total_units: 6,
        divergence_item_index: None,
        affinity_source: Some("continuation".into()),
        protected_reasoning_stripped_count: 0,
        configuration_updates_removed_count: 0,
        inline_boundary_preserved: false,
        continuation_trimmed_items: trimmed,
        continuation_fallback: policy,
    };

    // 1. 真实 emit_event(RuntimeEvent::UpstreamStarted) 后再触发 ContinuationNotFound：
    //    不得在 UpstreamStarted 抢发旧记录，disarm 后 Drop 也不发；回退全量重放仅发出 1 条 continuation_trimmed_items = 0。
    let sink = Arc::new(CapturingSink::default());
    {
        let emitter = PrefixDiagnosticsEmitter::new(
            sink.clone(),
            Some("turn-upstream-started".into()),
            Some("att-shared".into()),
            make_seed(4, ContinuationFallbackPolicy::new(false, false, true)),
            1,
            false,
        );
        let (services, _rx) = make_services(emitter)?;
        services
            .emit_event(RuntimeEvent::UpstreamStarted)
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        assert!(
            sink.checkpoints.lock().unwrap().is_empty(),
            "UpstreamStarted must not bypass continuation fallback defer guard"
        );
        services
            .emit_event(RuntimeEvent::Failed {
                kind: ErrorKind::ContinuationNotFound,
                message: "previous_response_id expired".into(),
                upstream_status: Some(404),
            })
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    }
    assert!(
        sink.checkpoints.lock().unwrap().is_empty(),
        "ContinuationNotFound fallback attempt must stay disarmed on drop"
    );

    // 同一 attempt_id 全量重放：发出唯一 1 条 continuation_trimmed_items = 0。
    {
        let replay_emitter = PrefixDiagnosticsEmitter::new(
            sink.clone(),
            Some("turn-upstream-started".into()),
            Some("att-shared".into()),
            make_seed(0, ContinuationFallbackPolicy::new(false, true, false)),
            1,
            false,
        );
        let (replay_services, _rx) = make_services(replay_emitter)?;
        replay_services
            .emit_event(RuntimeEvent::UpstreamStarted)
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    }
    {
        let captured = sink.checkpoints.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].1.as_deref(), Some("att-shared"));
        match &captured[0].2 {
            crate::flight_recorder::DecisionCheckpoint::PrefixDiagnostics {
                continuation_trimmed_items,
                ..
            } => assert_eq!(*continuation_trimmed_items, 0),
            other => panic!("expected PrefixDiagnostics checkpoint, got {other:?}"),
        }
    }

    // 2. 无本地 fallback（含插件自管理续接如 Claude Code Message Threads）：
    //    2a. 遇 ContinuationUnavailable 为终态失败，绝不 disarm，Drop 必须准确发出 1 条 PrefixDiagnostics。
    let sink_terminal = Arc::new(CapturingSink::default());
    {
        let emitter = PrefixDiagnosticsEmitter::new(
            sink_terminal.clone(),
            Some("turn-no-fallback".into()),
            Some("att-no-fallback".into()),
            make_seed(0, ContinuationFallbackPolicy::new(false, false, false)),
            0,
            false,
        );
        let (services, _rx) = make_services(emitter)?;
        services
            .emit_event(RuntimeEvent::UpstreamStarted)
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        assert!(sink_terminal.checkpoints.lock().unwrap().is_empty());
        services
            .emit_event(RuntimeEvent::Failed {
                kind: ErrorKind::ContinuationUnavailable,
                message: "continuation transport unavailable".into(),
                upstream_status: None,
            })
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    }
    {
        let captured_terminal = sink_terminal.checkpoints.lock().unwrap();
        assert_eq!(
            captured_terminal.len(),
            1,
            "ContinuationUnavailable without local fallback is terminal and must emit 1 PrefixDiagnostics on drop"
        );
        assert_eq!(captured_terminal[0].1.as_deref(), Some("att-no-fallback"));
    }

    //    2b. 遇 ContinuationNotFound 会触发同 attempt_id 重放：UpstreamStarted 不得抢发，
    //        Failed(ContinuationNotFound) 必须 disarm，仅重放尝试发出唯一 1 条 PrefixDiagnostics。
    let sink_plugin_continuation = Arc::new(CapturingSink::default());
    {
        let emitter = PrefixDiagnosticsEmitter::new(
            sink_plugin_continuation.clone(),
            Some("turn-plugin-cont".into()),
            Some("att-plugin-cont".into()),
            make_seed(0, ContinuationFallbackPolicy::new(false, false, false)),
            0,
            false,
        );
        let (services, _rx) = make_services(emitter)?;
        services
            .emit_event(RuntimeEvent::UpstreamStarted)
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        assert!(
            sink_plugin_continuation
                .checkpoints
                .lock()
                .unwrap()
                .is_empty(),
            "plugin-managed continuation attempt must defer PrefixDiagnostics across UpstreamStarted"
        );
        services
            .emit_event(RuntimeEvent::Failed {
                kind: ErrorKind::ContinuationNotFound,
                message: "Anthropic rejected Message Threads: thread_not_found".into(),
                upstream_status: Some(404),
            })
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    }
    assert!(
        sink_plugin_continuation
            .checkpoints
            .lock()
            .unwrap()
            .is_empty(),
        "plugin-managed ContinuationNotFound must disarm stale PrefixDiagnostics before replay"
    );
    {
        let replay_emitter = PrefixDiagnosticsEmitter::new(
            sink_plugin_continuation.clone(),
            Some("turn-plugin-cont".into()),
            Some("att-plugin-cont".into()),
            make_seed(0, ContinuationFallbackPolicy::new(false, true, false)),
            0,
            false,
        );
        let (replay_services, _rx) = make_services(replay_emitter)?;
        replay_services
            .emit_event(RuntimeEvent::UpstreamStarted)
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
    }
    let captured_plugin = sink_plugin_continuation.checkpoints.lock().unwrap();
    assert_eq!(captured_plugin.len(), 1);
    assert_eq!(captured_plugin[0].1.as_deref(), Some("att-plugin-cont"));

    Ok(())
}
