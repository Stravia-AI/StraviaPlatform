mod allowance;
mod auth;
mod descriptor;
mod discovery;
mod request;
mod stream;
mod transport;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use serde_json::Value;
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::{
    AiRequest, AiStreamDelta, ConnectionCheckResponse, ConnectionCheckVerification, ErrorKind,
    GuestHost, Operation, OperationInput, OperationOutput, PluginError, ProviderSnapshot,
    VendorDescriptor, VendorGuest,
};
use uuid::Uuid;

const VENDOR_ID: &str = "kiro";
const GOOGLE_CHANNEL: &str = "oauth";
const GITHUB_CHANNEL: &str = "github";
const BUILDER_ID_CHANNEL: &str = "builder-id";
const IDENTITY_CENTER_CHANNEL: &str = "identity-center";
const SYSTEM_PROMPT_USER_INJECTION_OPTION: &str = "system_prompt_user_injection";
const OAUTH_PROTOCOL: &str = "kiro-generate-assistant-response-oauth";
const IDENTITY_CENTER_PROTOCOL: &str = "kiro-generate-assistant-response-sso-oidc";
const DEFAULT_BASE_URL: &str = "https://runtime.us-east-1.kiro.dev";

pub struct Kiro;

impl VendorGuest for Kiro {
    fn descriptor() -> VendorDescriptor {
        descriptor::descriptor()
    }

    fn check_connection(
        host: &GuestHost,
        channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<ConnectionCheckResponse, PluginError> {
        check_channel(channel, &provider)?;
        // 只读管理面第一页，不生成内容，不把固定管理面响应误报为推理端点已验证。
        discovery::page(host, &provider, None)?;
        Ok(ConnectionCheckResponse {
            verified: ConnectionCheckVerification::Credentials,
        })
    }

    fn select_protocol(
        operation: Operation,
        channel: &str,
        provider: &ProviderSnapshot,
        _: &AiRequest,
    ) -> Result<String, PluginError> {
        check_channel(channel, provider)?;
        if operation != Operation::Infer {
            return Err(unsupported(operation));
        }
        Ok(if channel == IDENTITY_CENTER_CHANNEL {
            IDENTITY_CENTER_PROTOCOL
        } else {
            OAUTH_PROTOCOL
        }
        .into())
    }

    fn execute(
        host: &GuestHost,
        operation: Operation,
        channel: &str,
        input: OperationInput,
    ) -> Result<OperationOutput, PluginError> {
        if input.operation() != operation {
            return Err(plugin_error(
                ErrorKind::Invalid,
                "operation kind does not match input",
            ));
        }
        check_channel(channel, input.provider())?;
        match input {
            OperationInput::Auth { provider, request } => {
                auth::execute(host, &provider, request).map(OperationOutput::Auth)
            }
            OperationInput::Allowance { provider, .. } => {
                allowance::execute(host, &provider).map(OperationOutput::Allowance)
            }
            OperationInput::Discover { provider, request } => {
                discovery::page(host, &provider, request.cursor.as_deref())
                    .map(OperationOutput::Discover)
            }
            OperationInput::Infer { provider, request } => infer(host, &provider, &request),
            _ => Err(unsupported(operation)),
        }
    }
}

#[cfg(target_arch = "wasm32")]
stravia_vendor_sdk::export_vendor!(Kiro);

fn check_channel(channel: &str, provider: &ProviderSnapshot) -> Result<(), PluginError> {
    if matches!(
        channel,
        GOOGLE_CHANNEL | GITHUB_CHANNEL | BUILDER_ID_CHANNEL | IDENTITY_CENTER_CHANNEL
    ) && provider.channel == channel
        && provider.provider_id == VENDOR_ID
    {
        Ok(())
    } else {
        Err(plugin_error(
            ErrorKind::Unsupported,
            "unsupported Kiro provider or channel",
        ))
    }
}

fn unsupported(op: Operation) -> PluginError {
    plugin_error(
        ErrorKind::Unsupported,
        format!("Kiro does not implement {}", op.as_str()),
    )
}

fn scoped_uuid(provider: &ProviderSnapshot, field: &str) -> Result<Option<Uuid>, PluginError> {
    provider
        .operation_metadata
        .get(field)
        .map(|v| {
            v.as_str()
                .and_then(|id| Uuid::try_parse(id).ok())
                .ok_or_else(|| plugin_error(ErrorKind::Invalid, format!("invalid host {field}")))
        })
        .transpose()
}

// Checkpoint forks inherit the root conversation UUID. Only a distinct, host-scoped
// thread on an explicit fork can name a branch; transport pools alone can be reused.
fn fork_session(provider: &ProviderSnapshot, root: Uuid) -> Option<Uuid> {
    // 跨轨迹世代切换后 forked_from_thread_transport_affinity 仍指向旧轨迹未轮换标签，
    // 若与已轮换的 transport_affinity 判等会误判为新分支，导致 rootConversationId 与 conversationId 分裂。
    if stravia_vendor_common::common::trajectory_epoch(provider) >= 1
        || stravia_vendor_common::common::model_turn_provider_changed(provider)
    {
        return None;
    }
    let label = |key: &str| {
        provider
            .operation_metadata
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let source = label("forked_from_thread_transport_affinity")?;
    let current = label("transport_affinity")?;
    (source != current).then(|| Uuid::new_v5(&root, current.as_bytes()))
}

fn conversation_root(provider: &ProviderSnapshot) -> Result<Uuid, PluginError> {
    let base = scoped_uuid(provider, "client_conversation_id")?;
    let epoch = stravia_vendor_common::common::trajectory_epoch(provider);
    if epoch == 0 {
        return Ok(base.unwrap_or_else(Uuid::new_v4));
    }
    // epoch >= 1 时经 Uuid::new_v5 派生轮换后的 root（绝不直出宿主裸 execution_session_id），
    // 并保持外层 sess_{root} 格式不变。
    if let Some(seed) = stravia_vendor_common::common::execution_session_id(provider) {
        let namespace = base.unwrap_or(Uuid::NAMESPACE_OID);
        return Ok(Uuid::new_v5(&namespace, seed.as_bytes()));
    }
    Ok(base
        .map(|id| Uuid::new_v5(&id, &epoch.to_be_bytes()))
        .unwrap_or_else(Uuid::new_v4))
}

fn infer(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: &AiRequest,
) -> Result<OperationOutput, PluginError> {
    let model = provider.model.as_deref().unwrap_or(&request.model);
    let root = conversation_root(provider)?;
    let conversation = format!("sess_{root}");
    // 工具续接复用宿主的 prompt ID；无宿主上下文的独立调用也携带自己的 ID。
    let turn = scoped_uuid(provider, "user_prompt_id")?.unwrap_or_else(Uuid::new_v4);
    let inject_system_prompt_as_user = matches!(
        provider.options.get(SYSTEM_PROMPT_USER_INJECTION_OPTION),
        None | Some(Value::Bool(true))
    );
    let mut body = request::encode(
        request,
        model,
        &conversation,
        provider.model_metadata.as_ref(),
        inject_system_prompt_as_user,
    )?;
    if let Some(branch) = fork_session(provider, root) {
        body["conversationState"]["conversationId"] = Value::String(format!("sess_{branch}"));
    }
    body["conversationState"]["agentContinuationId"] = Value::String(turn.to_string());
    let request = transport::rpc(provider, transport::Action::Generate, &body)?;
    host.emit_started()?;
    let response = transport::send(host, request)?;
    stravia_vendor_common::ensure_native_platform();
    let mut parser = stream::KiroStream::new();
    let mut output = stravia_vendor_sdk::codec::open_accumulator()
        .map_err(|err| err.into_response_plugin_error())?;
    let mut emit = |delta: AiStreamDelta| {
        host.emit_delta(&delta)?;
        if let AiStreamDelta::StreamError { error } = delta {
            return Err(PluginError {
                kind: ErrorKind::upstream(Some(error.kind), None),
                message: error.message,
                upstream_status: error.status_code,
            });
        }
        output
            .push_deltas(std::slice::from_ref(&delta))
            .map_err(|err| err.into_response_plugin_error())?;
        Ok(())
    };
    while let Some(chunk) = response.read_body()? {
        parser.feed(&chunk, &mut emit)?;
    }
    parser.finish(&mut emit)?;
    let mut complete = output
        .finish()
        .map_err(|err| err.into_response_plugin_error())?;
    if complete.model.is_empty() {
        complete.model = model.into();
    }
    host.emit_completed(&complete)?;
    Ok(OperationOutput::Infer(Box::new(complete)))
}

#[cfg(test)]
mod trajectory_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot(metadata: BTreeMap<String, Value>) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "kiro".into(),
            channel: "oauth".into(),
            base_url: "https://q.us-east-1.amazonaws.com".into(),
            protocol: "kiro/generate-assistant-response/v1".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: metadata,
        }
    }

    #[test]
    fn conversation_root_rotates_on_execution_session_id_and_falls_back_for_legacy_host() {
        let conv = "00000000-0000-7000-8000-000000000041";
        let conv_uuid = Uuid::try_parse(conv).unwrap();
        // 旧宿主：无 execution_session_id 时沿用 client_conversation_id。
        let legacy = snapshot(BTreeMap::from([(
            "client_conversation_id".into(),
            Value::String(conv.into()),
        )]));
        assert_eq!(conversation_root(&legacy).unwrap(), conv_uuid);

        // 新宿主 epoch == 0 且携带 execution_session_id：字节级维持 client_conversation_id，
        // 且同世代显式分叉继续生成 sess_{new_v5(&root, current)}。
        let epoch0_seed = "0195c8a0-0000-4000-8000-000000000040";
        let epoch2_seed = "0195c8a0-0000-4000-8000-000000000042";
        let first_a = snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(0)),
            (
                "execution_session_id".into(),
                Value::String(epoch0_seed.into()),
            ),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("parent-thread".into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("branch-thread".into()),
            ),
        ]));
        let first_root = conversation_root(&first_a).unwrap();
        assert_eq!(first_root, conv_uuid);
        assert_eq!(format!("sess_{first_root}"), format!("sess_{conv}"));
        let epoch0_branch = fork_session(&first_a, first_root).unwrap();
        assert_eq!(epoch0_branch, Uuid::new_v5(&conv_uuid, b"branch-thread"));
        assert_eq!(epoch0_branch.get_version_num(), 5);

        // A -> B -> A 切回（epoch == 2）：client_conversation_id 不变，经 Uuid::new_v5 轮换 root
        //（绝不直出裸 execution_session_id），且跨世代屏蔽旧 fork 避免 rootConversationId 与 conversationId 分裂。
        let return_a = snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(2)),
            (
                "execution_session_id".into(),
                Value::String(epoch2_seed.into()),
            ),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("branch-thread".into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("branch-thread-epoch-2".into()),
            ),
        ]));
        let return_root = conversation_root(&return_a).unwrap();
        assert_eq!(
            return_root,
            Uuid::new_v5(&conv_uuid, epoch2_seed.as_bytes())
        );
        assert_ne!(return_root.to_string(), epoch2_seed);
        assert_ne!(return_root, first_root);
        assert_eq!(return_root.get_version_num(), 5);
        assert!(format!("sess_{return_root}").starts_with("sess_"));
        assert_eq!(fork_session(&return_a, return_root), None);
    }
}
