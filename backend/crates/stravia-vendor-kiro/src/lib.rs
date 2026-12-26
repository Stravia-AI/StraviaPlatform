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
use stravia_vendor_sdk::state::{self, Scope};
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

// 显式 checkpoint fork 仅在来源与当前线程不同时按线程派生；普通传输池可复用。
fn session_label<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .operation_metadata
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn fork_session(provider: &ProviderSnapshot, root: Uuid) -> Option<Uuid> {
    let source = session_label(provider, "forked_from_thread_transport_affinity")?;
    let current = session_label(provider, "transport_affinity")?;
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

#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct Branch {
    root: Uuid,
    conversation: Uuid,
    #[serde(default)]
    affinity: Option<String>,
    #[serde(default)]
    admission: Option<String>,
}

fn checkpoint_branch(
    provider: &ProviderSnapshot,
    root: Uuid,
    admission: &str,
    inherited: Option<&Branch>,
) -> Option<Branch> {
    let inherited = inherited.filter(|branch| branch.root == root);
    let affinity = session_label(provider, "transport_affinity");
    let previous = inherited.and_then(|branch| branch.affinity.as_deref());
    let conversation = if let Some(fork) = fork_session(provider, root)
        && previous != affinity
    {
        fork
    } else if provider.operation_metadata.get("atomic_lineage_branched") == Some(&Value::Bool(true))
        && inherited.is_none_or(|branch| branch.admission.as_deref() != Some(admission))
    {
        // 同线程 rewind 以准入 ID 确定性派生，即使重试从旧 checkpoint 开始也得到同一分支。
        Uuid::new_v5(&root, format!("rewind:{admission}").as_bytes())
    } else {
        // 世代变化时 root 已轮换，不继承旧分支。
        return inherited.cloned();
    };
    Some(Branch {
        root,
        conversation,
        affinity: affinity.map(str::to_owned),
        admission: Some(admission.to_owned()),
    })
}

fn conversation_branch(
    provider: &ProviderSnapshot,
    root: Uuid,
) -> Result<Option<Uuid>, PluginError> {
    let Some(admission) = provider.operation_metadata.get("atomic_admission_id") else {
        return Ok(fork_session(provider, root));
    };
    let admission = admission
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| plugin_error(ErrorKind::Invalid, "invalid host atomic_admission_id"))?;
    let cell = state::open(Scope::Conversation, "kiro-branch-v1")?;
    loop {
        let snapshot = cell.load()?;
        let inherited = snapshot
            .payload
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| plugin_error(ErrorKind::Trapped, "invalid Kiro branch state"))?;
        let next = checkpoint_branch(provider, root, admission, inherited.as_ref());
        if next != inherited {
            let payload = next
                .as_ref()
                .map(serde_json::to_vec)
                .transpose()
                .map_err(|_| plugin_error(ErrorKind::Trapped, "cannot encode Kiro branch state"))?;
            match cell.compare_exchange(snapshot.revision, payload.as_deref()) {
                Ok(()) => (),
                Err(state::Error::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        return Ok(next.map(|branch| branch.conversation));
    }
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
    if let Some(branch) = conversation_branch(provider, root)? {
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
    fn rewind_without_fork_source_survives_changed_or_missing_affinity() {
        let mut provider = snapshot(BTreeMap::from([
            ("transport_affinity".into(), "original".into()),
            ("atomic_lineage_branched".into(), true.into()),
        ]));
        let root = Uuid::NAMESPACE_OID;
        let previous = checkpoint_branch(&provider, root, "first", None).unwrap();
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "changed".into());
        let check = |provider: &ProviderSnapshot| {
            let edited = checkpoint_branch(provider, root, "edit", Some(&previous)).unwrap();
            assert_eq!(edited.root, root);
            assert_eq!(edited.conversation, Uuid::new_v5(&root, b"rewind:edit"));
        };
        check(&provider);
        provider.operation_metadata.remove("transport_affinity");
        check(&provider);
    }

    #[test]
    fn sticky_fork_source_rotates_only_for_new_child_rewind() {
        let provider = snapshot(BTreeMap::from([
            ("transport_affinity".into(), "child".into()),
            (
                "forked_from_thread_transport_affinity".into(),
                "parent".into(),
            ),
            ("atomic_lineage_branched".into(), true.into()),
        ]));
        let root = Uuid::NAMESPACE_OID;
        let legacy: Branch =
            serde_json::from_value(serde_json::json!({"root": root, "conversation": Uuid::nil()}))
                .unwrap();
        let send = |id, branch| checkpoint_branch(&provider, root, id, Some(&branch)).unwrap();
        let child = send("fork", legacy);
        assert_eq!(child.conversation, Uuid::new_v5(&root, b"child"));
        let retry = send("fork", child);
        assert_eq!(retry.conversation, Uuid::new_v5(&root, b"child"));
        let edit = send("edit", retry);
        assert_eq!(edit.root, root);
        assert_eq!(edit.conversation, Uuid::new_v5(&root, b"rewind:edit"));
        assert_eq!(
            send("edit", edit).conversation,
            Uuid::new_v5(&root, b"rewind:edit")
        );
    }

    #[test]
    fn rewind_rotates_once_and_continues_the_checkpoint_branch() {
        let mut provider = snapshot(BTreeMap::from([
            (
                "client_conversation_id".into(),
                "00000000-0000-7000-8000-000000000041".into(),
            ),
            ("transport_affinity".into(), "same-thread".into()),
            ("atomic_lineage_branched".into(), true.into()),
            ("atomic_admission_id".into(), "rewrite".into()),
        ]));
        let mut checkpoint = None;
        let mut send = |provider: &ProviderSnapshot| {
            let root = conversation_root(provider).unwrap();
            let admission = provider.operation_metadata["atomic_admission_id"]
                .as_str()
                .unwrap();
            checkpoint = checkpoint_branch(provider, root, admission, checkpoint.as_ref());
            (
                root,
                checkpoint
                    .as_ref()
                    .map_or(root, |branch| branch.conversation),
            )
        };
        let (root, branch) = send(&provider);
        assert_eq!(root.to_string(), "00000000-0000-7000-8000-000000000041");
        assert_ne!(branch, root);
        assert_eq!(branch.get_version_num(), 5);
        assert_eq!(send(&provider), (root, branch));
        provider
            .operation_metadata
            .insert("atomic_lineage_branched".into(), false.into());
        provider
            .operation_metadata
            .insert("atomic_admission_id".into(), "continue".into());
        assert_eq!(send(&provider), (root, branch));
        provider
            .operation_metadata
            .insert("atomic_lineage_branched".into(), true.into());
        provider
            .operation_metadata
            .insert("atomic_admission_id".into(), "rewrite-again".into());
        let (same_root, next) = send(&provider);
        assert_eq!(same_root, root);
        assert_ne!(next, branch);
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 1.into());
        provider.operation_metadata.insert(
            "execution_session_id".into(),
            "0195c8a0-0000-4000-8000-000000000041".into(),
        );
        provider
            .operation_metadata
            .insert("atomic_lineage_branched".into(), false.into());
        let (rotated, current) = send(&provider);
        assert_ne!(rotated, root);
        assert_eq!(rotated.get_version_num(), 5);
        assert_eq!(current, rotated);

        // 同时出现两种信号时，显式 fork 仍使用当前线程的原生映射。
        provider.operation_metadata.extend([
            ("atomic_lineage_branched".into(), true.into()),
            (
                "forked_from_thread_transport_affinity".into(),
                "parent-thread".into(),
            ),
        ]);
        assert_eq!(
            send(&provider),
            (rotated, Uuid::new_v5(&rotated, b"same-thread"))
        );
    }

    #[test]
    fn conversation_root_rotates_on_execution_session_id_and_falls_back_for_legacy_host() {
        let conv = "00000000-0000-7000-8000-000000000041";
        let conv_uuid = Uuid::try_parse(conv).unwrap();
        let req = AiRequest::new(
            "claude-sonnet-4",
            vec![stravia_protocol_contract::protocol::ir::AiItem {
                role: stravia_protocol_contract::protocol::ir::Role::User,
                content: stravia_protocol_contract::protocol::ir::MessageContent::Text(
                    std::sync::Arc::new("hello".into()),
                ),
                tool_call_id: None,
                tool_calls: None,
                meta: None,
            }],
        );
        let encode_ids = |provider: &ProviderSnapshot| -> (String, String) {
            let root = conversation_root(provider).unwrap();
            let conversation = format!("sess_{root}");
            let mut body =
                request::encode(&req, "claude-sonnet-4", &conversation, None, true).unwrap();
            if let Some(branch) = conversation_branch(provider, root).unwrap() {
                body["conversationState"]["conversationId"] =
                    Value::String(format!("sess_{branch}"));
            }
            let state = &body["conversationState"];
            (
                state["rootConversationId"].as_str().unwrap().to_owned(),
                state["conversationId"].as_str().unwrap().to_owned(),
            )
        };

        // 旧宿主：无 execution_session_id 时沿用 client_conversation_id。
        let legacy = snapshot(BTreeMap::from([(
            "client_conversation_id".into(),
            Value::String(conv.into()),
        )]));
        assert_eq!(conversation_root(&legacy).unwrap(), conv_uuid);

        let epoch0_seed = "0195c8a0-0000-4000-8000-000000000040";
        let epoch2_seed = "0195c8a0-0000-4000-8000-000000000042";

        // 1. 非分叉（宿主未注入或已剥离自指 forked_from_thread_transport_affinity）：
        // epoch == 0 与 epoch >= 1 恒满足 conversationId == rootConversationId == sess_{R_epoch}。
        let non_fork_epoch0 = snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(0)),
            (
                "execution_session_id".into(),
                Value::String(epoch0_seed.into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("main-thread".into()),
            ),
        ]));
        let (nf0_root, nf0_conv) = encode_ids(&non_fork_epoch0);
        assert_eq!(nf0_root, format!("sess_{conv_uuid}"));
        assert_eq!(nf0_conv, nf0_root);

        let non_fork_epoch2 = snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(2)),
            (
                "execution_session_id".into(),
                Value::String(epoch2_seed.into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("main-thread-epoch-2".into()),
            ),
        ]));
        let expected_root2 = Uuid::new_v5(&conv_uuid, epoch2_seed.as_bytes());
        assert_ne!(expected_root2.to_string(), epoch2_seed);
        assert_eq!(expected_root2.get_version_num(), 5);
        let (nf2_root, nf2_conv) = encode_ids(&non_fork_epoch2);
        assert_eq!(nf2_root, format!("sess_{expected_root2}"));
        assert_eq!(nf2_conv, nf2_root);
        assert_ne!(nf2_root, nf0_root);

        // 2. epoch == 0 显式分叉：字节级维持原有 sess_{conv} / sess_{new_v5(&conv, child)}。
        let fork_epoch0 = snapshot(BTreeMap::from([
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
        let (f0_root, f0_conv) = encode_ids(&fork_epoch0);
        let expected_f0_branch = Uuid::new_v5(&conv_uuid, b"branch-thread");
        assert_eq!(f0_root, format!("sess_{conv_uuid}"));
        assert_eq!(f0_conv, format!("sess_{expected_f0_branch}"));
        assert_eq!(expected_f0_branch.get_version_num(), 5);

        // 3. epoch >= 1（含 A -> B -> A 切回与当前世代新分叉）：
        // 显式分叉输出 conversationId == sess_{Uuid::new_v5(&R_epoch, rotated_child)}，
        // 与父分支 sess_{R_epoch} 及旧世代分叉完全隔离。
        let fork_epoch2 = snapshot(BTreeMap::from([
            ("client_conversation_id".into(), Value::String(conv.into())),
            ("trajectory_epoch".into(), Value::from(2)),
            (
                "execution_session_id".into(),
                Value::String(epoch2_seed.into()),
            ),
            ("model_turn_provider_changed".into(), Value::Bool(true)),
            (
                "forked_from_thread_transport_affinity".into(),
                Value::String("parent-thread".into()),
            ),
            (
                "transport_affinity".into(),
                Value::String("branch-thread-epoch-2".into()),
            ),
        ]));
        let (f2_root, f2_conv) = encode_ids(&fork_epoch2);
        let expected_f2_branch = Uuid::new_v5(&expected_root2, b"branch-thread-epoch-2");
        assert_eq!(f2_root, format!("sess_{expected_root2}"));
        assert_eq!(f2_conv, format!("sess_{expected_f2_branch}"));
        assert_eq!(expected_f2_branch.get_version_num(), 5);
        assert_ne!(f2_conv, f2_root);
        assert_ne!(f2_conv, f0_conv);
        assert_ne!(f2_conv, nf2_conv);
    }
}
