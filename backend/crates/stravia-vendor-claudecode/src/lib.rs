//! Claude 订阅（Claude Code OAuth）专用供应商插件。
//!
//! 使用 Claude Pro/Max 账号的 OAuth 令牌调用 Anthropic Messages API。请求以
//! 官方 2.1.358 的第一方交互流量为基准，并保留自定义工具的 `_` 名称隔离
//! （见 [`request`]）；客户端仍使用原始工具名。

mod allowance;
mod auth;
mod cache;
mod capabilities;
mod request;
mod session;
mod thinking;
mod tool_ledger;
mod xxhash;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::BTreeSet;

use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01;
use stravia_protocol_contract::protocol::ir::{AiErrorKind, AiRequest};
use stravia_vendor_common::common;
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::net::{Coding, Fields, Options, Request};
use stravia_vendor_sdk::{
    AuthCallback, AuthCallbackPort, AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType,
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField, ConfigFieldKind,
    ConfigGroup, DataCompatibility, DiscoverRequest, DiscoverResponse, ErrorKind, GuestHost,
    NetworkDeclaration, Operation, OperationInput, OperationOutput, OriginDeclaration, PluginError,
    ProviderDescriptor, ProviderSnapshot, VendorDescriptor, VendorKind, read_http_body,
};

fn tools_used_header(names: &[String], truncated: bool) -> Result<String, PluginError> {
    const UNKNOWN: &str = "unreadable-tools-used-before-summary";
    const LAST: &[&str] = &[
        "Bash",
        "Read",
        "Edit",
        "Write",
        "Glob",
        "Grep",
        "NotebookEdit",
        "TodoWrite",
        "Agent",
        "Task",
        "ToolSearch",
        "EnterPlanMode",
        "ExitPlanMode",
    ];
    let mut names_in_order = Vec::new();
    for name in names {
        let name = name.as_str();
        let valid = !name.is_empty()
            && name.len() <= 256
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'));
        let name = if valid { name } else { UNKNOWN };
        if !names_in_order.contains(&name) {
            names_in_order.push(name);
        }
    }
    names_in_order.sort_by_key(|name| LAST.contains(name));
    let encode_prefix = |include_unknown: bool| {
        let mut out = String::from("[");
        let mut count = 0;
        if include_unknown {
            out.push_str("{\"name\":\"unreadable-tools-used-before-summary\"}");
            count += 1;
        }
        for name in &names_in_order {
            let item = format!("{{\"name\":\"{name}\"}}");
            let extra = item.len() + if count > 0 { 1 } else { 0 };
            if count == 64 || out.len() + extra + 1 > 7168 {
                break;
            }
            if count > 0 {
                out.push(',');
            }
            out.push_str(&item);
            count += 1;
        }
        out.push(']');
        (out, count - if include_unknown { 1 } else { 0 })
    };
    let (out, sent) = encode_prefix(false);
    if truncated || sent < names_in_order.len() {
        Ok(encode_prefix(true).0)
    } else {
        Ok(out)
    }
}

fn prompt_id_for_turn(turn: usize) -> Result<String, PluginError> {
    let cell = stravia_vendor_sdk::state::open(
        stravia_vendor_sdk::state::Scope::Conversation,
        "claude-prompt-v1",
    )
    .map_err(PluginError::from)?;
    let fresh = uuid::Uuid::new_v4().to_string();
    loop {
        let snapshot = cell.load().map_err(PluginError::from)?;
        if let Some(bytes) = snapshot.payload.as_deref() {
            let existing: Value = serde_json::from_slice(bytes)
                .map_err(|_| invalid("invalid Claude prompt state"))?;
            if existing.get("turn").and_then(Value::as_u64) == Some(turn as u64) {
                return existing
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("invalid Claude prompt identity"));
            }
        }
        let bytes = serde_json::to_vec(&serde_json::json!({"turn": turn, "id": fresh}))
            .map_err(|_| invalid("cannot encode Claude prompt state"))?;
        match cell.compare_exchange(snapshot.revision, Some(&bytes)) {
            Ok(()) => return Ok(fresh),
            Err(stravia_vendor_sdk::state::Error::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn net_options() -> Options {
    let mut options = Options::new();
    options.shape("plugin:claude-code").expect("valid shape");
    options
        .response_decoding(&[Coding::Gzip, Coding::Deflate, Coding::Br, Coding::Zstd])
        .expect("valid response codings");
    options
}

fn net_request(
    method: &str,
    url: impl Into<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Request {
    let mut fields = Fields::new();
    for (name, value) in headers {
        if value.is_empty()
            && (name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length"))
        {
            fields.slot(name);
        } else {
            fields.append(name, value.into_bytes());
        }
    }
    if fields.get("accept").is_none() {
        fields.append("Accept", b"application/json".to_vec());
    }
    if fields.get("user-agent").is_none() {
        fields.append(
            "User-Agent",
            request::cli_user_agent(DEFAULT_CLIENT_VERSION).into_bytes(),
        );
    }
    if fields.get("accept-encoding").is_none() {
        fields.append("Accept-Encoding", b"gzip, deflate, br, zstd".to_vec());
    }
    Request::new(method, url).fields(fields).body(body)
}

use request::{AccountIdentity, DEFAULT_CLIENT_VERSION};
use session::{SessionStore, ThreadMode};

const VENDOR_ID: &str = "claude-code";
const CATALOG_ID: &str = "anthropic";
const CHANNEL: &str = "oauth";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const CLIENT_VERSION_FIELD: &str = "client_version";
/// oh-my-pi 模型发现使用的 beta 集合（`openai-compat.ts` 的 `ANTHROPIC_OAUTH_BETA`）。
const DISCOVERY_BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,context-management-2025-06-27,prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,advanced-tool-use-2025-11-20,effort-2025-11-24,extended-cache-ttl-2025-04-11";
const MAX_MODELS_BODY: usize = 4 * 1024 * 1024;

pub fn descriptor() -> VendorDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
    ]);
    VendorDescriptor {
        supports_tool_feedback: false,
        native_custom_tool: false,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![
            serde_json::from_str(include_str!("../egress-shape.json"))
                .expect("valid Claude Code egress shape"),
        ],
        vendor_id: VENDOR_ID.into(),
        version: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "Claude Code".into(),
        icon_svg: None,
        description: Some(
            "Claude Pro/Max subscription OAuth for the Anthropic Messages API, with usage limits."
                .into(),
        ),
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            catalog_id: Some(CATALOG_ID.into()),
            icon_svg: Some(
                include_str!("../../../../frontend/stravia-webui/src/assets/icons/anthropic.svg")
                    .to_owned(),
            ),
            display_name: "Claude Code".into(),
            description: Some(
                "Claude subscription OAuth channel shaped as the Claude Code CLI.".into(),
            ),
            channels: vec![ChannelDescriptor {
                id: CHANNEL.into(),
                catalog_id: None,
                name: crate::messages::channel_oauth(),
                description: Some(crate::messages::channel_description()),
                auth: Some(AuthDescriptor {
                    flow: AuthFlow::AuthorizationCode,
                    callback: Some(AuthCallback {
                        bind_host: "127.0.0.1".into(),
                        redirect_host: "localhost".into(),
                        path: "/callback".into(),
                        port: AuthCallbackPort::Fixed {
                            primary: 54545,
                            fallback: Some(54546),
                        },
                        manual_redirect_uri: Some("http://localhost:54547/callback".into()),
                        cancel_path: Some("/cancel".into()),
                    }),
                    manual_input: Some(AuthManualInput {
                        input_type: AuthManualInputType::CallbackUrl,
                        label: crate::messages::callback_url(),
                        description: Some(crate::messages::callback_description()),
                        secret: false,
                    }),
                    supports_refresh_token: true,
                }),
                protocol: Some("anthropic-messages".into()),
                protocols: Vec::new(),
                static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
                    stravia_protocol_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01
                        .to_string(),
                )),
                default_base_url: Some(DEFAULT_BASE_URL.into()),
                default_models_source: None,
                consumes_catalog_models: false,
                capabilities: capabilities.clone(),
                client_header_names: BTreeSet::new(),
                inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
                    [],
                    stravia_vendor_sdk::CapabilitySupport::Unsupported,
                ),
                supports_native_agent_message: false,
                model_capabilities: BTreeSet::new(),
            }],
            capabilities,
            website: None,
            implementation: None,
            image_reference_limits: Default::default(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: vec![ConfigGroup {
                id: "advanced".into(),
                label: crate::messages::advanced_group(),
                generator: None,
            }],
            config_fields: vec![ConfigField {
                key: CLIENT_VERSION_FIELD.into(),
                label: crate::messages::client_version(),
                description: Some(crate::messages::client_version_description()),
                kind: ConfigFieldKind::String { multiline: false },
                required: false,
                default_json: None,
                group: Some("advanced".into()),
                secret: false,
                min: None,
                max: None,
                max_length: Some(32),
                pattern: Some(r"^[0-9]+\.[0-9]+\.[0-9]+$".into()),
                visible_when: None,
            }],
            network: NetworkDeclaration {
                base_url_field: None,
                extra_origins: vec![
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "claude.com".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "platform.claude.com".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "claude.ai".into(),
                        port: None,
                    },
                    OriginDeclaration {
                        scheme: "https".into(),
                        host: "api.anthropic.com".into(),
                        port: None,
                    },
                ],
                field_origins: Vec::new(),
            },
            data_compat: DataCompatibility::default(),
        }],
    }
}

pub fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    _request: &AiRequest,
) -> Result<String, PluginError> {
    require_route(channel, provider)?;
    if operation == Operation::Compact {
        return Err(unsupported(
            "Claude Code does not support native compaction",
        ));
    }
    Ok(ANTHROPIC_MESSAGES_2023_06_01.to_string())
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    require_route(channel, &provider)?;
    allowance::connection_check(host, &provider)
}

pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if input.operation() != operation {
        return Err(invalid("operation input does not match operation"));
    }
    require_route(channel, input.provider())?;
    match input {
        OperationInput::Infer { provider, request } => infer(host, &provider, request),
        OperationInput::Auth { provider, request } => {
            auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        OperationInput::Discover { provider, request } => {
            discover(host, &provider, request).map(OperationOutput::Discover)
        }
        OperationInput::Allowance { provider, request } => {
            allowance::execute(host, &provider, request).map(OperationOutput::Allowance)
        }
        other => Err(common::unsupported(
            &format!("{:?}", other.operation()),
            VENDOR_ID,
            CHANNEL,
        )),
    }
}

fn require_route(channel: &str, provider: &ProviderSnapshot) -> Result<(), PluginError> {
    if provider.provider_id != VENDOR_ID {
        return Err(unsupported(format!(
            "{VENDOR_ID} cannot execute provider `{}`",
            provider.provider_id
        )));
    }
    if channel != CHANNEL || provider.channel != CHANNEL {
        return Err(unsupported(format!(
            "{VENDOR_ID} only supports the `{CHANNEL}` channel"
        )));
    }
    Ok(())
}

fn infer(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    mut request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    request.model = required_model(provider)?.to_owned();
    // `max_tokens` 是 Anthropic Messages 的必填线上字段。先归一化参数，区分客户端
    // 显式给出的上限与自动补出的上限；只有前者可为思考留出更多空间，且不得突破型号上限。
    request.normalize_parameters();
    let auto_output_limit = request.generation.max_tokens.is_none();
    let allow_default_effort = !matches!(
        request.reasoning.target_control,
        Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort { .. })
    ) && request.reasoning.level.is_none();
    let explicit_off = match request.reasoning.target_control.as_ref() {
        Some(stravia_protocol_contract::thinking::TargetThinkingControl::Effort { value }) => {
            stravia_protocol_contract::thinking::effort_is_off(value)
        }
        Some(stravia_protocol_contract::thinking::TargetThinkingControl::Hidden) => false,
        None => {
            request.reasoning.level == Some(stravia_protocol_contract::thinking::ThinkingLevel::Off)
        }
    };
    common::apply_anthropic_egress_metadata(provider, &mut request);
    let protocol = ANTHROPIC_MESSAGES_2023_06_01.to_string();
    let display = request
        .reasoning
        .summary
        .as_ref()
        .map(thinking::summary_display);
    use stravia_protocol_contract::protocol::ids::MidConversationSystem;
    let mut caps = capabilities::ModelCapabilities::from_snapshot(provider);
    if !stravia_vendor_common::origin::ANTHROPIC.matches_base(&provider.base_url) {
        caps.mid_conversation_system = Some(false);
    }
    let capability = if caps.mid_conversation_system == Some(false) {
        MidConversationSystem::UserReminder
    } else if thinking::ModelProfile::new(&request.model, &caps)
        .is_some_and(|profile| profile.mid_conversation_system())
    {
        MidConversationSystem::NativeWithClearAt
    } else {
        MidConversationSystem::Native
    };
    let mut encoded = stravia_vendor_sdk::codec::encode_with_instruction_capability(
        &protocol, &request, capability,
    )
    .map_err(|err| err.into_request_plugin_error())?;
    // 通用 Anthropic 编码器不输出 `thinking.display`（部分兼容上游不认该字段）；
    // 本插件的上游是 Anthropic 本身，将统一的摘要意图映射为官方展示控制。
    if let Some(display) = display
        && let Some(thinking) = encoded
            .body
            .get_mut("thinking")
            .and_then(Value::as_object_mut)
        && !matches!(
            thinking.get("type").and_then(Value::as_str),
            Some("disabled" | "between_tools")
        )
    {
        thinking.insert("display".into(), Value::String(display.to_owned()));
    }
    let client_version = client_version(provider);
    // 跨轨迹切换（provider_changed 或 trajectory_epoch >= 1）后旧轨迹的 parent_transport_affinity
    // 与已轮换的 transport_affinity 不再同源，必须屏蔽旧父会话 ID 避免跨轨迹粘连。
    let parent_session_id = effective_parent_session_id(provider);
    let installation_id = provider
        .operation_metadata
        .get("client_installation_id")
        .and_then(Value::as_str)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or_else(|| invalid("Claude inference requires host client_installation_id"))?;
    let mut device_hash = Sha256::new();
    device_hash.update(b"stravia:claude-code:virtual-provider-device-id:v1\0");
    device_hash.update(installation_id.as_bytes());
    let device_digest: [u8; 32] = device_hash.finalize().into();
    let device_id = hash_hex(&device_digest);
    let identity = AccountIdentity {
        account_uuid: credential(provider, auth::ACCOUNT_UUID),
        device_id: Some(&device_id),
        parent_session_id: parent_session_id.as_deref(),
    };
    if !explicit_off {
        thinking::preserve_implicit_summary_intent(&mut encoded.body, &caps, display);
    }
    let body = request::prepare(
        encoded.body,
        &caps,
        thinking::NormalizeOptions {
            auto_output_limit,
            hard_output_limit: provider.hard_output_limit(),
            allow_default_effort,
            explicit_off,
        },
    )
    .map_err(invalid)?;
    let session_id = fallback_session_id(provider);
    let scope = diagnostics_scope(provider, &session_id);
    // 跨厂商或跨账号切换（含 A -> B -> A 切回）时按“带历史首次启动”重置执行轨迹，
    // 不继承旧会话或父检查点的诊断/请求链锚点（cc_prev_req / previous_message_id）。
    let fork_parent_scope = effective_fork_parent_scope(provider, &session_id);
    let cell = stravia_vendor_sdk::state::open(
        stravia_vendor_sdk::state::Scope::Conversation,
        "claude-session-v1",
    )
    .map_err(PluginError::from)?;
    let state = cell.load().map_err(PluginError::from)?;
    let store = SessionStore::from_bytes(state.payload.as_deref()).map_err(invalid)?;
    let has_session = provider
        .operation_metadata
        .get("transport_affinity")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
        || common::execution_session_id(provider).is_some();
    let continuation_replay = provider
        .operation_metadata
        .get("continuation_replay")
        .and_then(Value::as_bool)
        == Some(true);
    let allow_threads = has_session
        && !continuation_replay
        && identity.account_uuid.is_some_and(|id| !id.is_empty())
        && provider.model.as_deref().is_some_and(|model| {
            stravia_vendor_common::ensure_native_platform();
            stravia_vendor_sdk::platform::evaluate_anthropic_thinking(
                &stravia_vendor_sdk::platform::EvaluateAnthropicThinkingInput {
                    model_id: model.to_owned(),
                    raw_capabilities: None,
                    declared_efforts: None,
                    capabilities_override: None,
                },
            )
            .is_ok_and(|profile| profile.supports_message_threads)
        });
    let mut plan = store
        .plan(
            &scope,
            session_id,
            fork_parent_scope
                .as_ref()
                .map(|(p_scope, p_sid)| (p_scope.as_str(), p_sid.as_str())),
            &body,
            now_ms()?,
            allow_threads,
        )
        .map_err(invalid)?;
    apply_plan_resets(&store, &mut plan, continuation_replay, provider);
    let position = |key: &str| -> Result<Option<usize>, PluginError> {
        provider
            .operation_metadata
            .get(key)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| invalid(format!("Claude inference received invalid host {key}")))
            })
            .transpose()
    };
    let prompt_index = position("dialogue_prompt_index")?;
    let turn_index = position("user_turn_index")?;
    if turn_index == Some(0)
        || prompt_index
            .zip(turn_index)
            .is_some_and(|(prompt, turn)| prompt > turn)
    {
        return Err(invalid(
            "Claude inference received invalid host turn position",
        ));
    }
    // 未证明的历史没有累计序数。保留 SessionStore 的提示身份并省略计费头计数，
    // 不能因可选诊断缺失拒绝推理，也不能按压缩后窗口的消息数补造计数。
    if let (Some(prompt_index), Some(turn_index)) = (prompt_index, turn_index) {
        plan.context.prompt_index = prompt_index;
        plan.context.turn_index = turn_index;
        plan.context.prompt_id = prompt_id_for_turn(turn_index)?;
    }
    let url = format!(
        "{}?beta=true",
        common::endpoint_url(&provider.base_url, &encoded.path)?
    );
    let shaped = request::encode(
        &body,
        client_version,
        &identity,
        &plan.context,
        &caps,
        &plan.mode,
    )
    .map_err(invalid)?;
    let tool_cell = tool_ledger::open()?;
    let tools_used = tool_ledger::seed(&tool_cell, &body)?;
    let headers = request::inference_headers(
        access_token(provider)?,
        client_version,
        &plan.context,
        shaped.betas,
        tools_used,
    );
    // 每次实际模型请求之前都声明一次开始；宿主恢复重放时已经重置开始槽位。
    host.emit_started()?;
    let response = host.http_start(
        net_request("POST", url, headers, shaped.body),
        &net_options(),
    )?;
    let status = response.status()?;
    let response_headers = response.headers()?;
    if !(200..300).contains(&status) {
        let error_body = read_http_body(&response, 256 * 1024)?;
        let error_value = serde_json::from_slice::<Value>(&error_body).ok();
        if let Some((rejection, detail)) = error_value
            .as_ref()
            .and_then(|value| thread_rejection(status, value, &plan.mode))
        {
            // 只登记上游明确未执行的拒绝。模型重放由宿主重新准入，插件不重发。
            if let Err(error) = update_session(&cell, |latest| {
                Ok(latest.reject(&plan, matches!(rejection, ThreadRejection::Unsupported)))
            }) {
                host.log(
                    stravia_vendor_sdk::LogLevel::Warn,
                    &format!("Claude Code thread rejection state was not saved: {error}"),
                );
            }
            return Err(PluginError {
                kind: ErrorKind::ContinuationNotFound,
                message: format!("Anthropic rejected Message Threads: {detail}"),
                upstream_status: Some(status),
            });
        }
        if let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_anthropic_account_hold(
                status,
                &error_body,
            )
        {
            return Err(account_hold);
        }
        let mut error = error_value
            .as_ref()
            .and_then(|value| common::classify_anthropic_error(value, false))
            .unwrap_or_else(|| {
                common::anthropic_upstream_error(status, &response_headers, &error_body)
            });
        error.upstream_status.get_or_insert(status);
        return Err(error);
    }
    let mut recorded_tools = BTreeSet::new();
    let complete = common::decode_ai_response_renaming_tools_with_callback(
        host,
        &protocol,
        response,
        common::classify_anthropic_error,
        request::strip_tool_prefix,
        &mut |name| {
            if recorded_tools.insert(name.to_owned()) {
                tool_ledger::handoff(&tool_cell, &body, name)?;
            }
            Ok(())
        },
    )?;
    if complete.error.is_none() && has_session {
        // 用与下轮相同的 Anthropic 编码，只投影本轮响应；状态中不保存历史或签名。
        let mut response_history = None;
        if !matches!(&plan.mode, ThreadMode::Off)
            && matches!(complete.stop_reason.as_deref(), Some("stop" | "tool_calls"))
            && provider.model.as_deref() == Some(complete.model.as_str())
        {
            match common::encode_inference_request(
                &protocol,
                AiRequest::new(&complete.model, complete.items.clone()),
            ) {
                Ok(encoded) => response_history = Some(encoded.body),
                Err(error) => host.log(
                    stravia_vendor_sdk::LogLevel::Warn,
                    &format!("Claude Code thread response could not be projected: {error}"),
                ),
            }
        }
        let response_messages = response_history
            .as_mut()
            .and_then(|body| body.get_mut("messages"))
            .and_then(Value::as_array_mut)
            .map_or(&[][..], |messages| {
                request::prefix_message_tool_names(messages);
                messages.as_slice()
            });
        let request_id = response_headers
            .get("request-id")
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        let save = now_ms().and_then(|committed_at| {
            update_session(&cell, |latest| {
                latest
                    .commit(
                        &plan,
                        response_messages,
                        &complete.id,
                        request_id,
                        committed_at,
                    )
                    .map_err(invalid)?;
                Ok(true)
            })
        });
        if let Err(error) = save {
            // 已交付的响应不能因可重建的会话状态保存失败变成生成失败。
            host.log(
                stravia_vendor_sdk::LogLevel::Warn,
                &format!("Claude Code session state was not saved: {error}"),
            );
        }
    }
    Ok(OperationOutput::Infer(Box::new(complete)))
}

fn update_session(
    cell: &stravia_vendor_sdk::state::Cell,
    mut update: impl FnMut(&mut SessionStore) -> Result<bool, PluginError>,
) -> Result<(), PluginError> {
    loop {
        let snapshot = cell.load().map_err(PluginError::from)?;
        let mut latest = SessionStore::from_bytes(snapshot.payload.as_deref()).map_err(invalid)?;
        if !update(&mut latest)? {
            return Ok(());
        }
        let bytes = latest.to_bytes().map_err(invalid)?;
        match cell.compare_exchange(snapshot.revision, Some(&bytes)) {
            Ok(()) => return Ok(()),
            Err(stravia_vendor_sdk::state::Error::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

enum ThreadRejection {
    Stale,
    Unsupported,
}

/// 仅模型执行前的显式线程拒绝可让宿主重放；一般 400/404、超时和流错误不能。
fn thread_rejection<'a>(
    status: u16,
    error: &'a Value,
    mode: &ThreadMode,
) -> Option<(ThreadRejection, &'a str)> {
    if matches!(mode, ThreadMode::Off) || !matches!(status, 400 | 404) {
        return None;
    }
    let message = error.pointer("/error/message").and_then(Value::as_str);
    let rejection = match error
        .pointer("/error/details/error_code")
        .and_then(Value::as_str)
    {
        Some(
            "thread_not_found"
            | "thread_already_continued"
            | "thread_continue_in_flight"
            | "thread_fingerprint_mismatch",
        ) if matches!(mode, ThreadMode::Continue { .. }) => ThreadRejection::Stale,
        Some("thread_unsupported_request") => ThreadRejection::Unsupported,
        _ if status == 400
            && message.is_some_and(|message| {
                message.contains(request::THREADS_BETA)
                    && (message.contains("Unsupported")
                        || message.contains("unsupported")
                        || message.contains("invalid beta"))
            }) =>
        {
            ThreadRejection::Unsupported
        }
        _ => return None,
    };
    Some((rejection, message.unwrap_or("thread rejected")))
}

fn diagnostics_scope(provider: &ProviderSnapshot, session_id: &str) -> String {
    let mut hash = Sha256::new();
    for part in [
        "interactive-cli",
        session_id,
        credential(provider, auth::ACCOUNT_UUID).unwrap_or_default(),
        provider.base_url.as_str(),
        client_version(provider),
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let digest: [u8; 32] = hash.finalize().into();
    hash_hex(&digest)
}

fn now_ms() -> Result<i64, PluginError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| common::plugin_error(ErrorKind::Trapped, error.to_string()))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|error| common::plugin_error(ErrorKind::Trapped, error.to_string()))
}

/// 仅从宿主 principal/target scoped 传输亲和键派生稳定的 UUID 形态会话 ID，
/// 使同一会话的请求共享 `X-Claude-Code-Session-Id`；无亲和键时每次请求新建。
fn hash_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 同会话回退只重置旧线程；续接重放与跨连接切换还需要清空诊断链。
fn apply_plan_resets(
    store: &SessionStore,
    plan: &mut session::Plan,
    continuation_replay: bool,
    provider: &ProviderSnapshot,
) {
    let metadata = &provider.operation_metadata;
    let rewind = metadata
        .get("atomic_lineage_branched")
        .and_then(Value::as_bool)
        == Some(true);
    store.apply_admission(
        plan,
        metadata.get("atomic_admission_id").and_then(Value::as_str),
        rewind,
    );
    let provider_changed = common::model_turn_provider_changed(provider);
    if continuation_replay || provider_changed {
        plan.context.previous_message_id = None;
        plan.context.previous_request_id = None;
        if provider_changed && matches!(plan.mode, session::ThreadMode::Continue { .. }) {
            plan.mode = session::ThreadMode::Create;
        }
    }
}

fn effective_parent_session_id(provider: &ProviderSnapshot) -> Option<String> {
    if common::model_turn_provider_changed(provider) || common::trajectory_epoch(provider) >= 1 {
        return None;
    }
    parent_session_id(provider)
}

fn effective_fork_parent_scope(
    provider: &ProviderSnapshot,
    session_id: &str,
) -> Option<(String, String)> {
    if common::model_turn_provider_changed(provider) || common::trajectory_epoch(provider) >= 1 {
        return None;
    }
    fork_parent_session_id(provider)
        .filter(|parent_sid| parent_sid != session_id)
        .map(|parent_sid| (diagnostics_scope(provider, &parent_sid), parent_sid))
}

fn fallback_session_id(provider: &ProviderSnapshot) -> String {
    // 首代延续原有亲和键；后续世代按执行会话和检查点分叉共同隔离线程。
    let transport = provider
        .operation_metadata
        .get("transport_affinity")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let execution = common::execution_session_id(provider);
    let epoch = common::trajectory_epoch(provider);
    match (epoch, execution, transport) {
        (0, _, _) => transport.or(execution).map(native_session_id),
        (_, Some(seed), Some(key)) => Some(native_session_id(&format!("{seed}\0{key}"))),
        (_, Some(seed), None) => Some(native_session_id(seed)),
        (_, None, Some(key))
            if !provider
                .operation_metadata
                .contains_key("execution_session_id") =>
        {
            Some(native_session_id(&format!("{key}:epoch:{epoch}")))
        }
        _ => None,
    }
    .unwrap_or_else(|| native_session_id(&uuid::Uuid::new_v4().to_string()))
}

/// A host-scoped parent label is lineage only, not proof that a parent session
/// exists and not response-continuation authority.
fn parent_session_id(provider: &ProviderSnapshot) -> Option<String> {
    provider
        .operation_metadata
        .get("parent_transport_affinity")
        .and_then(Value::as_str)
        .filter(|affinity| !affinity.is_empty())
        .map(native_session_id)
}

/// Fork source session ID for diagnostic/request-chain inheritance when a
/// conversation branches from a parent checkpoint. Prefers the explicit fork
/// affinity and falls back to parent transport affinity.
fn fork_parent_session_id(provider: &ProviderSnapshot) -> Option<String> {
    provider
        .operation_metadata
        .get("forked_from_thread_transport_affinity")
        .or_else(|| provider.operation_metadata.get("parent_transport_affinity"))
        .and_then(Value::as_str)
        .filter(|affinity| !affinity.is_empty())
        .map(native_session_id)
}

fn native_session_id(affinity: &str) -> String {
    // Preserve the published namespace and bytes; changing it would rename
    // existing sessions. In particular, whitespace belongs to the identity.
    let mut hash = Sha256::new();
    hash.update(VENDOR_ID.as_bytes());
    hash.update(b":");
    hash.update(affinity.as_bytes());
    let digest = hash.finalize();
    let bytes: [u8; 16] = digest[..16].try_into().expect("digest has 16 bytes");
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: DiscoverRequest,
) -> Result<DiscoverResponse, PluginError> {
    let mut url = common::endpoint_url(&provider.base_url, "/v1/models")?;
    if let Some(cursor) = request
        .cursor
        .as_deref()
        .filter(|cursor| !cursor.is_empty())
    {
        url.push_str("?after_id=");
        url.push_str(cursor);
    }
    let response = host.http_start(
        net_request(
            "GET",
            url,
            vec![
                ("Accept".into(), "application/json".into()),
                ("anthropic-version".into(), "2023-06-01".into()),
                (
                    "anthropic-dangerous-direct-browser-access".into(),
                    "true".into(),
                ),
                ("anthropic-beta".into(), DISCOVERY_BETAS.into()),
                (
                    "authorization".into(),
                    format!("Bearer {}", access_token(provider)?),
                ),
            ],
            Vec::new(),
        ),
        &net_options(),
    )?;
    let status = response.status()?;
    let headers = response.headers()?;
    let body = read_http_body(&response, MAX_MODELS_BODY)?;
    if !(200..300).contains(&status) {
        if let Some(account_hold) =
            stravia_vendor_common::account_hold::classify_anthropic_account_hold(status, &body)
        {
            return Err(account_hold);
        }
        return Err(common::anthropic_upstream_error(status, &headers, &body));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| retryable("Claude model discovery returned invalid JSON"))?;
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| retryable("Claude model discovery response has no model list"))?;
    let models = entries
        .iter()
        .filter_map(capabilities::discovered_model)
        .collect();
    let next_cursor = (value.get("has_more").and_then(Value::as_bool) == Some(true))
        .then(|| value.get("last_id").and_then(Value::as_str))
        .flatten()
        .map(str::to_owned);
    Ok(DiscoverResponse {
        models,
        next_cursor,
    })
}

fn client_version(provider: &ProviderSnapshot) -> &str {
    provider
        .options
        .get(CLIENT_VERSION_FIELD)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_CLIENT_VERSION)
}

fn credential<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn access_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    credential(provider, "access_token")
        .ok_or_else(|| auth_error("missing credential `access_token`"))
}

fn required_model(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "*")
        .ok_or_else(|| invalid("Claude Code inference requires an upstream model"))
}

pub(crate) fn invalid(message: impl Into<String>) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}

pub(crate) fn auth_error(message: impl Into<String>) -> PluginError {
    common::plugin_error(ErrorKind::Auth, message)
}

pub(crate) fn unsupported(message: impl Into<String>) -> PluginError {
    common::plugin_error(ErrorKind::Unsupported, message)
}

pub(crate) fn retryable(message: impl Into<String>) -> PluginError {
    common::model_error(AiErrorKind::ServerError, message)
}

#[cfg(target_arch = "wasm32")]
struct ClaudeCodeVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for ClaudeCodeVendor {
    fn descriptor() -> VendorDescriptor {
        descriptor()
    }

    fn check_connection(
        host: &GuestHost,
        channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
        check_connection(host, channel, provider)
    }

    fn select_protocol(
        operation: Operation,
        channel: &str,
        provider: &ProviderSnapshot,
        request: &AiRequest,
    ) -> Result<String, PluginError> {
        select_protocol(operation, channel, provider, request)
    }

    fn execute(
        host: &GuestHost,
        operation: Operation,
        channel: &str,
        input: OperationInput,
    ) -> Result<OperationOutput, PluginError> {
        execute(host, operation, channel, input)
    }
}

#[cfg(target_arch = "wasm32")]
stravia_vendor_sdk::export_vendor!(ClaudeCodeVendor);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_passes_sdk_validation() {
        let descriptor = descriptor();
        stravia_vendor_runtime::validate_descriptor(&descriptor).expect("valid descriptor");
        assert!(
            !descriptor.providers[0]
                .capabilities
                .contains(&Capability::Compact)
        );
        assert!(
            !descriptor.providers[0].channels[0]
                .capabilities
                .contains(&Capability::Compact)
        );
    }

    #[test]
    fn native_session_uses_only_host_scoped_affinity() {
        let mut provider = ProviderSnapshot {
            provider_id: VENDOR_ID.into(),
            channel: CHANNEL.into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: None,
            client_headers: vec![(
                "x-claude-code-session-id".into(),
                "raw-client-session".into(),
            )],
            operation_metadata: Default::default(),
        };
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "principal-target-a".into());
        let session = fallback_session_id(&provider);
        assert_eq!(fallback_session_id(&provider), session);
        assert!(parent_session_id(&provider).is_none());
        provider.operation_metadata.insert(
            "parent_transport_affinity".into(),
            "principal-target-parent".into(),
        );
        let parent = parent_session_id(&provider).unwrap();
        let mut earlier_parent_provider = provider.clone();
        earlier_parent_provider.operation_metadata.insert(
            "transport_affinity".into(),
            "principal-target-parent".into(),
        );
        assert_eq!(parent, fallback_session_id(&earlier_parent_provider));
        assert_ne!(parent, session);
        provider.client_headers[0].1 = "other-raw-client-session".into();
        assert_eq!(fallback_session_id(&provider), session);
        let body = request::prepare(
            serde_json::json!({
                "model":"claude-sonnet-4-5", "max_tokens":1024,
                "messages":[{"role":"user", "content":"hi"}],
                "metadata":{"user_id":"{\"session_id\":\"spoofed\",\"account_uuid\":\"spoofed\",\"device_id\":\"spoofed\"}"}
            }),
            &capabilities::ModelCapabilities::default(),
            thinking::NormalizeOptions::default(),
        ).unwrap();
        let plan = SessionStore::from_bytes(None)
            .unwrap()
            .plan(
                "test",
                fallback_session_id(&provider),
                None,
                &body,
                0,
                false,
            )
            .unwrap();
        let shaped = request::encode(
            &body,
            DEFAULT_CLIENT_VERSION,
            &AccountIdentity {
                account_uuid: Some("native-account"),
                device_id: Some("native-device"),
                parent_session_id: Some(&parent),
            },
            &plan.context,
            &capabilities::ModelCapabilities::default(),
            &plan.mode,
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&shaped.body).unwrap();
        let identity: Value =
            serde_json::from_str(body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        let headers = request::inference_headers(
            "test-token",
            DEFAULT_CLIENT_VERSION,
            &plan.context,
            shaped.betas,
            "[]".into(),
        );
        let header_session = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-claude-code-session-id"))
            .unwrap();
        assert_eq!(
            identity["session_id"].as_str(),
            Some(header_session.1.as_str())
        );
        assert_eq!(identity["session_id"], session);
        assert_eq!(identity["parent_session_id"], parent);
        assert_eq!(identity["account_uuid"], "native-account");
        assert_eq!(identity["device_id"], "native-device");
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "principal-target-b".into());
        assert_ne!(fallback_session_id(&provider), session);
        provider.operation_metadata.clear();
        assert_ne!(
            fallback_session_id(&provider),
            fallback_session_id(&provider)
        );
    }

    #[test]
    fn session_hash_preserves_full_utf8_and_legacy_vectors() {
        assert_eq!(
            native_session_id("principal-target-scope"),
            "a107661d-a7a9-43db-809b-2dc9dcd37ada"
        );
        let source = " 空白\0\r\n会话😀 ";
        assert_eq!(
            native_session_id(source),
            "0a00c8c6-848d-463f-94f9-b8c3e6ce1a14"
        );
        let mut provider = ProviderSnapshot {
            provider_id: VENDOR_ID.into(),
            channel: CHANNEL.into(),
            base_url: DEFAULT_BASE_URL.into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: None,
            client_headers: vec![],
            operation_metadata: Default::default(),
        };
        for input in [source, " ", "\0", "会话😀", "会话😁"] {
            provider
                .operation_metadata
                .insert("transport_affinity".into(), input.into());
            provider
                .operation_metadata
                .insert("parent_transport_affinity".into(), input.into());
            let session = fallback_session_id(&provider);
            assert_eq!(session, native_session_id(input));
            assert_eq!(session, fallback_session_id(&provider.clone()));
            assert_eq!(Some(session), parent_session_id(&provider));
        }
        assert_ne!(native_session_id(source), native_session_id(source.trim()));
        let prefix = "会话😀".repeat(4096);
        assert_ne!(
            native_session_id(&format!("{prefix}a")),
            native_session_id(&format!("{prefix}b"))
        );
    }

    #[test]
    fn rewind_creates_a_thread_once_and_keeps_checkpoint_diagnostics() {
        check_rewind(false);
    }

    #[test]
    fn sticky_fork_source_keeps_child_diagnostics_but_recreates_thread() {
        check_rewind(true);
    }

    fn check_rewind(child: bool) {
        use serde_json::json;
        let mut provider = ProviderSnapshot {
            provider_id: VENDOR_ID.into(),
            channel: CHANNEL.into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "same-session".into());
        let plan = |store: &SessionStore, provider: &ProviderSnapshot, body: &Value| {
            let sid = fallback_session_id(provider);
            let mut plan = store
                .plan(
                    &diagnostics_scope(provider, &sid),
                    sid,
                    None,
                    body,
                    100,
                    true,
                )
                .unwrap();
            apply_plan_resets(store, &mut plan, false, provider);
            plan
        };
        let mut store = SessionStore::from_bytes(None).unwrap();
        let mut body = json!({"model":"claude-sonnet-4-5", "max_tokens":1024, "messages":[
            {"role":"user","content":"first"}, {"role":"assistant","content":"one"},
            {"role":"user","content":"result"}
        ]});
        if child {
            provider.operation_metadata.extend([
                (
                    "forked_from_thread_transport_affinity".into(),
                    "parent".into(),
                ),
                ("atomic_lineage_branched".into(), true.into()),
                ("atomic_admission_id".into(), "fork".into()),
            ]);
        }
        let checkpoint = plan(&store, &provider, &body);
        assert_eq!(checkpoint.mode, ThreadMode::Create);
        let answer = json!({"role":"assistant","content":"two"});
        store
            .commit(
                &checkpoint,
                std::slice::from_ref(&answer),
                "msg_2",
                Some("req_2"),
                100,
            )
            .unwrap();
        body["messages"]
            .as_array_mut()
            .unwrap()
            .extend([answer, json!({"role":"user","content":"original"})]);
        // 旧版检查点没有 admission_id，仍可正常续接，但回退时不能视为本次写入。
        let mut store = SessionStore::from_bytes(Some(&store.to_bytes().unwrap())).unwrap();
        let parent = plan(&store, &provider, &body);
        assert!(matches!(
            parent.mode,
            ThreadMode::Continue { offset: 4, .. }
        ));

        body["messages"][4]["content"] = "edited".into();
        provider
            .operation_metadata
            .insert("atomic_lineage_branched".into(), true.into());
        provider
            .operation_metadata
            .insert("atomic_admission_id".into(), "rewind".into());
        let branch = plan(&store, &provider, &body);
        assert_eq!(branch.mode, ThreadMode::Create);
        assert_eq!(plan(&store, &provider, &body).mode, ThreadMode::Create);
        assert_eq!(branch.context.session_id, checkpoint.context.session_id);
        assert_ne!(branch.context.prompt_id, checkpoint.context.prompt_id);
        assert_ne!(branch.context.prompt_id, parent.context.prompt_id);
        let shaped = request::encode(
            &body,
            DEFAULT_CLIENT_VERSION,
            &AccountIdentity {
                account_uuid: Some("native-account"),
                device_id: Some("native-device"),
                parent_session_id: None,
            },
            &branch.context,
            &capabilities::ModelCapabilities::default(),
            &branch.mode,
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&shaped.body).unwrap();
        assert_eq!(wire["thread"], json!({"type":"create"}));
        assert_eq!(wire["messages"].as_array().unwrap().len(), 5);
        assert_eq!(wire["diagnostics"]["previous_message_id"], "msg_2");
        assert!(wire["system"].to_string().contains("cc_prev_req=req_2;"));

        let reply = json!({"role":"assistant","content":"branch"});
        store
            .commit(
                &branch,
                std::slice::from_ref(&reply),
                "msg_5",
                Some("req_5"),
                100,
            )
            .unwrap();
        let store = SessionStore::from_bytes(Some(&store.to_bytes().unwrap())).unwrap();
        body["messages"]
            .as_array_mut()
            .unwrap()
            .extend([reply, json!({"role":"user","content":"next"})]);
        let next = ThreadMode::Continue {
            offset: 6,
            previous_message_id: "msg_5".into(),
        };
        assert_eq!(plan(&store, &provider, &body).mode, next);
        provider
            .operation_metadata
            .insert("atomic_admission_id".into(), "next".into());
        assert_eq!(plan(&store, &provider, &body).mode, ThreadMode::Create);
        provider
            .operation_metadata
            .insert("atomic_lineage_branched".into(), false.into());
        assert_eq!(plan(&store, &provider, &body).mode, next);
    }

    #[test]
    fn provider_switch_and_execution_session_id_reset_diagnostics_and_thread_state() {
        let mut provider = ProviderSnapshot {
            provider_id: VENDOR_ID.into(),
            channel: CHANNEL.into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "affinity-epoch-0".into());
        // 兼容旧宿主：无 execution_session_id 时按 transport_affinity 派生。
        let legacy_session = fallback_session_id(&provider);
        assert_eq!(legacy_session, native_session_id("affinity-epoch-0"));

        // 首次 A（epoch 0）：即使宿主同时注入 execution_session_id，也优先消费 transport_affinity
        // 经 native_session_id 映射，与原实现及父/分支会话 ID 100% 字节级一致。
        let epoch0_seed = "0195c8a0-0000-4000-8000-000000000020";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 0.into());
        provider
            .operation_metadata
            .insert("execution_session_id".into(), epoch0_seed.into());
        let first_session = fallback_session_id(&provider);
        assert_eq!(first_session, legacy_session);
        assert_eq!(first_session, native_session_id("affinity-epoch-0"));
        assert_ne!(first_session, epoch0_seed);
        let first_scope = diagnostics_scope(&provider, &first_session);
        let turn1_body = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let mut store = SessionStore::from_bytes(None).unwrap();
        let plan1 = store
            .plan(
                &first_scope,
                first_session.clone(),
                None,
                &turn1_body,
                1_000,
                true,
            )
            .unwrap();
        store
            .commit(
                &plan1,
                &[serde_json::json!({"role": "assistant", "content": "hi"})],
                "msg_epoch0",
                Some("req_epoch0"),
                1_500,
            )
            .unwrap();

        // A -> B -> A 切回（epoch 2）：宿主轮换 transport_affinity / execution_session_id 并标记 model_turn_provider_changed=true。
        let epoch2_seed = "0195c8a0-0000-4000-8000-000000000022";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 2.into());
        provider.operation_metadata.insert(
            "transport_affinity".into(),
            "rotated-epoch-2-affinity".into(),
        );
        provider
            .operation_metadata
            .insert("execution_session_id".into(), epoch2_seed.into());
        provider
            .operation_metadata
            .insert("model_turn_provider_changed".into(), true.into());
        let return_session = fallback_session_id(&provider);
        assert_eq!(
            return_session,
            native_session_id(&format!("{epoch2_seed}\0rotated-epoch-2-affinity"))
        );
        assert_ne!(return_session, epoch2_seed);
        assert_ne!(return_session, first_session);
        let return_scope = diagnostics_scope(&provider, &return_session);
        assert_ne!(return_scope, first_scope);

        let turn2_body = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "user", "content": "back to A"}
            ]
        });
        let mut return_plan = store
            .plan(
                &return_scope,
                return_session,
                effective_fork_parent_scope(&provider, &first_session)
                    .as_ref()
                    .map(|(p_scope, p_sid)| (p_scope.as_str(), p_sid.as_str())),
                &turn2_body,
                2_000,
                true,
            )
            .unwrap();
        apply_plan_resets(&store, &mut return_plan, false, &provider);
        assert_eq!(return_plan.mode, session::ThreadMode::Create);
        assert!(return_plan.context.previous_request_id.is_none());
        assert!(return_plan.context.previous_message_id.is_none());

        // 即使旧宿主未轮换 transport_affinity、仅注入 model_turn_provider_changed=true，
        // 生产函数 apply_plan_resets 也必须清空 last_request_id / previous_message_id 并重置为 Create。
        let mut legacy_switch_plan = store
            .plan(&first_scope, first_session, None, &turn2_body, 2_000, true)
            .unwrap();
        assert_eq!(
            legacy_switch_plan.context.previous_request_id.as_deref(),
            Some("req_epoch0")
        );
        assert_eq!(
            legacy_switch_plan.context.previous_message_id.as_deref(),
            Some("msg_epoch0")
        );
        assert!(matches!(
            legacy_switch_plan.mode,
            session::ThreadMode::Continue { .. }
        ));
        apply_plan_resets(&store, &mut legacy_switch_plan, false, &provider);
        assert_eq!(legacy_switch_plan.mode, session::ThreadMode::Create);
        assert!(legacy_switch_plan.context.previous_request_id.is_none());
        assert!(legacy_switch_plan.context.previous_message_id.is_none());

        // 同一世代的检查点分叉不能续用原线程，即使执行种子未变。
        let mut fork = provider.clone();
        fork.operation_metadata
            .remove("model_turn_provider_changed");
        let source = fallback_session_id(&fork);
        let source_plan = store
            .plan(
                &return_scope,
                source.clone(),
                None,
                &turn1_body,
                2_100,
                true,
            )
            .unwrap();
        store
            .commit(
                &source_plan,
                &[serde_json::json!({"role":"assistant","content":"hi"})],
                "msg_source",
                Some("req_source"),
                2_200,
            )
            .unwrap();
        fork.operation_metadata
            .insert("transport_affinity".into(), "fork".into());
        let child = fallback_session_id(&fork);
        assert_ne!(child, source);
        let child_plan = store
            .plan(
                &diagnostics_scope(&fork, &child),
                child,
                None,
                &turn2_body,
                2_300,
                true,
            )
            .unwrap();
        assert_eq!(child_plan.mode, session::ThreadMode::Create);
        fork.operation_metadata.remove("execution_session_id");
        assert_eq!(
            fallback_session_id(&fork),
            native_session_id("fork:epoch:2")
        );
        for invalid in ["0195C8A0-0000-4000-8000-000000000022", "malformed"] {
            fork.operation_metadata
                .insert("execution_session_id".into(), invalid.into());
            let fresh = fallback_session_id(&fork);
            assert_ne!(fresh, native_session_id("fork"));
            assert_ne!(fresh, fallback_session_id(&fork));
        }

        // 兜底路径：transport_affinity 缺省时回退 execution_session_id，也必须经 native_session_id 映射，绝不直出裸 UUIDv4。
        provider.operation_metadata.remove("transport_affinity");
        let fallback = fallback_session_id(&provider);
        assert_eq!(fallback, native_session_id(epoch2_seed));
        assert_ne!(fallback, epoch2_seed);
    }

    #[test]
    fn epoch_zero_preserves_subagent_parent_and_fork_inheritance_while_epoch_switch_clears_them() {
        let mut provider = ProviderSnapshot {
            provider_id: "claude-a".into(),
            channel: "oauth".into(),
            base_url: "https://api.anthropic.com".into(),
            protocol: "anthropic/messages/v1".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 0.into());
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "child-thread-affinity".into());
        provider.operation_metadata.insert(
            "parent_transport_affinity".into(),
            "parent-thread-affinity".into(),
        );
        provider.operation_metadata.insert(
            "forked_from_thread_transport_affinity".into(),
            "fork-parent-affinity".into(),
        );
        provider.operation_metadata.insert(
            "execution_session_id".into(),
            "0195c8a0-0000-4000-8000-000000000029".into(),
        );

        let child_sid = fallback_session_id(&provider);
        assert_eq!(child_sid, native_session_id("child-thread-affinity"));
        assert_eq!(
            effective_parent_session_id(&provider),
            Some(native_session_id("parent-thread-affinity"))
        );
        let expected_fork_parent = native_session_id("fork-parent-affinity");
        assert_eq!(
            effective_fork_parent_scope(&provider, &child_sid),
            Some((
                diagnostics_scope(&provider, &expected_fork_parent),
                expected_fork_parent,
            ))
        );

        // 切入新轨迹世代（epoch >= 1，即使后续同世代未再标记 provider_changed）也屏蔽旧轨迹 parent / fork 锚点。
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 1.into());
        provider
            .operation_metadata
            .insert("transport_affinity".into(), "child-thread-epoch-1".into());
        let epoch1_sid = fallback_session_id(&provider);
        assert_eq!(effective_parent_session_id(&provider), None);
        assert_eq!(effective_fork_parent_scope(&provider, &epoch1_sid), None);

        // 即使旧宿主仅发 model_turn_provider_changed=true 且 epoch==0，也屏蔽旧 parent / fork 锚点。
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), 0.into());
        provider
            .operation_metadata
            .insert("model_turn_provider_changed".into(), true.into());
        assert_eq!(effective_parent_session_id(&provider), None);
        assert_eq!(effective_fork_parent_scope(&provider, &child_sid), None);
    }

    #[test]
    fn context_only_model_caps_manual_thinking_max_tokens_via_hard_output_limit() {
        let provider = ProviderSnapshot {
            provider_id: VENDOR_ID.into(),
            channel: CHANNEL.into(),
            base_url: DEFAULT_BASE_URL.into(),
            protocol: "anthropic-messages".into(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("claude-sonnet-4-5".into()),
            model_metadata: Some(stravia_vendor_sdk::ModelMetadata {
                extensions: std::collections::BTreeMap::from([(
                    "limit".into(),
                    serde_json::json!({ "context": 8_192 }),
                )]),
                ..Default::default()
            }),
            client_headers: vec![],
            operation_metadata: Default::default(),
        };
        assert_eq!(provider.model_output_limit(), None);
        assert_eq!(provider.hard_output_limit(), Some(8_192));

        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4_096,
            "thinking": { "type": "enabled", "budget_tokens": 16_384 },
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let caps = capabilities::ModelCapabilities {
            thinking: Some(true),
            adaptive: Some(false),
            enabled: Some(true),
            ..Default::default()
        };
        let prepared = request::prepare(
            body.take(),
            &caps,
            thinking::NormalizeOptions {
                auto_output_limit: false,
                hard_output_limit: provider.hard_output_limit(),
                allow_default_effort: false,
                explicit_off: false,
            },
        )
        .expect("prepare");
        assert!(
            prepared["max_tokens"].as_u64().unwrap() <= 8_192,
            "manual thinking must not exceed context_window: {prepared}"
        );
        assert_eq!(prepared["max_tokens"], 8_192);
        assert!(
            prepared["thinking"]["budget_tokens"].as_u64().unwrap()
                < prepared["max_tokens"].as_u64().unwrap()
        );
    }
}
