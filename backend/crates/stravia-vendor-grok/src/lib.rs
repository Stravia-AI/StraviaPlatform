//! Dedicated Grok Build unified Wasm vendor guest.
//!
//! Aligns with Grok Build 2.0.25 (`unified` channel):
//! - Authentication: Cursor DeepControl PKCE (`cursor.com/loginDeepControl` +
//!   `POST api2.cursor.sh/auth/poll`, refresh via `POST api2.cursor.sh/oauth/token`)
//! - Model discovery: `POST api2.cursor.sh/aiserver.v1.AiService/AvailableModels`
//! - Account allowance: `POST api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage`
//!   + `GetPlanInfo` + `GetHardLimit` (Connect protobuf)
//! - Inference: ConnectRPC `BidiService/BidiAppend` + `InferenceService/RunInferenceSSE`
//!   over HTTP/2 with the Node.js agent-host OpenSSL TLS/H2 shape (`grok`).

mod allowance;
mod auth;
mod discovery;
mod infer;
mod proto;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::BTreeSet;

use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_common::common;
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::{
    AuthDescriptor, AuthFlow, CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor,
    DataCompatibility, ErrorKind, GuestHost, NetworkDeclaration, Operation, OperationInput,
    OperationOutput, OriginDeclaration, PluginError, ProviderDescriptor, ProviderSnapshot,
    VendorDescriptor, VendorKind,
};

pub(crate) const VENDOR_ID: &str = "xai-grok";
pub(crate) const CHANNEL_ID: &str = "grok";
pub(crate) const CURSOR_RUN_INFERENCE_PROTOCOL: &str = "cursor-run-inference-v1";
pub(crate) const GROK_CLIENT_VERSION: &str = "2.0.25";
pub(crate) const GROK_TUI_APP: &str = "grok-build-tui";
pub(crate) const CURSOR_SHELL_CLIENT_VERSION: &str = "cli-2026.08.11";
pub(crate) const DEFAULT_CURSOR_BASE_URL: &str = "https://api2.cursor.sh";
pub(crate) const CURSOR_LOGIN_BASE_URL: &str = "https://cursor.com";
pub(crate) const MAX_JSON_BODY: usize = 8 * 1024 * 1024;

pub fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    _request: &AiRequest,
) -> Result<String, PluginError> {
    check_provider(channel, provider)?;
    if operation != Operation::Infer {
        return Err(common::unsupported(operation.as_str(), VENDOR_ID, channel));
    }
    Ok(CURSOR_RUN_INFERENCE_PROTOCOL.to_owned())
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    check_provider(channel, &provider)?;
    allowance::connection_check(host, &provider)
}

pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if input.operation() != operation {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "operation kind does not match typed operation input",
        ));
    }
    check_provider(channel, input.provider())?;
    match input {
        OperationInput::Infer { provider, request } => infer::execute(host, &provider, request),
        OperationInput::Auth { provider, request } => {
            auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        OperationInput::Discover { provider, request } => {
            discovery::execute(host, &provider, request).map(OperationOutput::Discover)
        }
        OperationInput::Allowance { provider, request } => {
            allowance::execute(host, provider, request).map(OperationOutput::Allowance)
        }
        other => Err(common::unsupported(
            other.operation().as_str(),
            VENDOR_ID,
            channel,
        )),
    }
}

/// Describe the unified Grok OAuth channel and its supported operations.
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
                .expect("valid Grok egress shape"),
        ],
        vendor_id: VENDOR_ID.into(),
        version: Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "xAI Grok".into(),
        description: Some(format!(
            "Dedicated Grok Build {GROK_CLIENT_VERSION} OAuth vendor component"
        )),
        icon_svg: None,
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            catalog_id: Some("xai".into()),
            icon_svg: Some(
                include_str!("../../../../frontend/stravia-webui/src/assets/icons/xai.svg")
                    .to_owned(),
            ),
            display_name: "xAI Grok".into(),
            description: Some(format!(
                "Grok Build {GROK_CLIENT_VERSION} access through the Cursor unified CLI service"
            )),
            channels: vec![ChannelDescriptor {
                id: CHANNEL_ID.into(),
                catalog_id: None,
                name: crate::messages::channel_grok_oauth(),
                description: None,
                auth: Some(AuthDescriptor {
                    flow: AuthFlow::DeviceCode,
                    callback: None,
                    manual_input: None,
                    supports_refresh_token: true,
                }),
                protocol: Some(CURSOR_RUN_INFERENCE_PROTOCOL.into()),
                protocols: Vec::new(),
                static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
                    CURSOR_RUN_INFERENCE_PROTOCOL.into(),
                )),
                default_base_url: Some(DEFAULT_CURSOR_BASE_URL.into()),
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
            config_groups: Vec::new(),
            config_fields: Vec::new(),
            network: NetworkDeclaration {
                base_url_field: None,
                extra_origins: ["api2.cursor.sh", "cursor.com"]
                    .into_iter()
                    .map(|host| OriginDeclaration {
                        scheme: "https".into(),
                        host: host.into(),
                        port: None,
                    })
                    .collect(),
                field_origins: Vec::new(),
            },
            data_compat: DataCompatibility::default(),
        }],
    }
}

fn check_provider(channel: &str, provider: &ProviderSnapshot) -> Result<(), PluginError> {
    if provider.provider_id != VENDOR_ID {
        return Err(common::plugin_error(
            ErrorKind::Unsupported,
            format!(
                "dedicated vendor `{VENDOR_ID}` cannot handle provider `{}`",
                provider.provider_id
            ),
        ));
    }
    if channel != CHANNEL_ID {
        return Err(common::unsupported("channel", VENDOR_ID, channel));
    }
    if provider.channel != channel {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "provider snapshot channel does not match dispatch channel",
        ));
    }
    Ok(())
}

pub(crate) fn grok_net_options() -> stravia_vendor_sdk::net::Options {
    let mut options = stravia_vendor_sdk::net::Options::new();
    let _ = options.shape("plugin:grok");
    options
}

pub(crate) fn shell_net_options() -> stravia_vendor_sdk::net::Options {
    use stravia_vendor_sdk::net::Coding;

    decoded_http_options(&[Coding::Gzip, Coding::Br, Coding::Zstd, Coding::Deflate])
}

fn decoded_http_options(
    codings: &[stravia_vendor_sdk::net::Coding],
) -> stravia_vendor_sdk::net::Options {
    let mut options = stravia_vendor_sdk::net::Options::new();
    options
        .response_decoding(codings)
        .expect("valid Grok response codings");
    options
}

pub(crate) fn net_fields(headers: Vec<(String, String)>) -> stravia_vendor_sdk::net::Fields {
    let mut fields = stravia_vendor_sdk::net::Fields::new();
    for (name, value) in headers {
        fields.append(name, value);
    }
    fields
}

pub(crate) fn grok_shell_user_agent() -> String {
    format!("grok-shell/{GROK_CLIENT_VERSION} (linux; x86_64)")
}

pub(crate) fn api_base_url(provider: &ProviderSnapshot) -> String {
    let trimmed = provider.base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_CURSOR_BASE_URL.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn access_token(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    provider
        .credentials
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| common::plugin_error(ErrorKind::Auth, "Grok Cursor OAuth token is missing"))
}

pub(crate) fn cursor_client_key(provider: &ProviderSnapshot) -> String {
    let seed = provider
        .operation_metadata
        .get("client_installation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| provider.credentials.get("user_id").and_then(Value::as_str))
        // This seed identifies existing installations and must not rotate on CLI updates.
        .unwrap_or("stravia-grok-build-2.0.9");
    let digest = Sha256::digest(seed.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(target_arch = "wasm32")]
struct GrokVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for GrokVendor {
    fn descriptor() -> VendorDescriptor {
        descriptor()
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

    fn check_connection(
        host: &GuestHost,
        channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
        check_connection(host, channel, provider)
    }
}

#[cfg(target_arch = "wasm32")]
stravia_vendor_sdk::export_vendor!(GrokVendor);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stravia_protocol_contract::protocol::ir::{
        AiItem, AiStreamDelta, MessageContent, Role, ToolSpec,
    };

    #[test]
    fn descriptor_declares_cursor_unified_channel() {
        let desc = descriptor();
        assert_eq!(desc.vendor_id, "xai-grok");
        assert_eq!(desc.providers.len(), 1);
        let provider = &desc.providers[0];
        assert_eq!(provider.catalog_id.as_deref(), Some("xai"));
        let channel = &provider.channels[0];
        assert_eq!(channel.id, "grok");
        assert_eq!(channel.protocol.as_deref(), Some("cursor-run-inference-v1"));
        assert_eq!(
            channel.default_base_url.as_deref(),
            Some("https://api2.cursor.sh")
        );
        let hosts: Vec<_> = provider
            .network
            .extra_origins
            .iter()
            .map(|o| format!("{:?}", o.host))
            .collect();
        assert!(hosts.iter().any(|h| h.contains("api2.cursor.sh")));
        assert!(hosts.iter().any(|h| h.contains("cursor.com")));
    }

    #[test]
    fn pkce_challenge_matches_captured_209_vector() {
        let verifier = "V8r499c0AC3dRNJVj0HlD_aXz79vYsWnHksCpwSrTCk";
        assert_eq!(
            auth::pkce_s256_challenge(verifier),
            "WOK1xdOAzBLTjlZ86DSnk1ommLNa4Z4vts085IJ1rEc"
        );
    }

    #[test]
    fn connect_frame_roundtrips_plain_and_gzip() {
        let payload = proto::encode_bidi_request_id("req-123");
        let plain = proto::encode_connect_frame(&payload);

        let mut gz_buf = Vec::new();
        {
            use std::io::Write as _;
            let mut enc =
                flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::default());
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap();
        }
        let mut gz_frame = Vec::with_capacity(5 + gz_buf.len());
        gz_frame.push(0x01);
        gz_frame.extend_from_slice(&(gz_buf.len() as u32).to_be_bytes());
        gz_frame.extend_from_slice(&gz_buf);

        let mut dec = proto::ConnectFrameDecoder::new();
        dec.push(&plain[..3]);
        assert!(dec.next_frame().unwrap().is_none());
        dec.push(&plain[3..]);
        dec.push(&gz_frame);

        let f1 = dec.next_frame().unwrap().unwrap();
        assert_eq!(f1.flags, 0x00);
        assert_eq!(f1.payload, payload);
        let f2 = dec.next_frame().unwrap().unwrap();
        assert_eq!(f2.flags, 0x01);
        assert_eq!(f2.payload, payload);
        assert!(!dec.has_trailing_bytes());
    }

    #[test]
    fn stream_decoder_emits_text_thinking_tool_calls_usage_and_done() {
        // Build a RunInferenceServerMessage sequence matching Grok Build unified proto tags:
        // RunReady (f2) -> Thinking (f3->f9) -> Text (f3->f1) + ToolCall (f3->f2) + ExtendedUsage (f3->f5) -> End (f4)
        let mut run_ready = proto::ProtoWriter::new();
        run_ready.write_message(1, &proto::encode_requested_model("grok-4.6", false, &[]));
        run_ready.write_bytes(17, b"fp-abc");
        let mut msg1 = proto::ProtoWriter::new();
        msg1.write_message(2, &run_ready.into_bytes());
        match proto::decode_server_message(&msg1.into_bytes()).unwrap() {
            proto::RunInferenceServerMessage::RunReady {
                resolved_model,
                config_fingerprint,
            } => {
                assert_eq!(resolved_model.as_deref(), Some("grok-4.6"));
                assert_eq!(config_fingerprint.as_slice(), b"fp-abc");
            }
            other => panic!("expected RunReady, got {other:?}"),
        }

        let mut parser = infer::RunInferenceStream::new("inv-1", "grok-4.6");
        let mut deltas = Vec::new();
        let mut emit = |d: AiStreamDelta| -> Result<(), PluginError> {
            deltas.push(d);
            Ok(())
        };

        // Thinking + signature (InferenceStreamResponse.f9)
        let mut th = proto::ProtoWriter::new();
        th.write_string(1, "plan step");
        th.write_string(2, "sig-1");
        let mut sr1 = proto::ProtoWriter::new();
        sr1.write_message(9, &th.into_bytes());
        let mut ir1 = proto::ProtoWriter::new();
        ir1.write_string(1, "inv-1");
        ir1.write_message(2, &sr1.into_bytes());
        let mut sm1 = proto::ProtoWriter::new();
        sm1.write_message(3, &ir1.into_bytes());
        if let proto::RunInferenceServerMessage::InvocationResponse { stream_response } =
            proto::decode_server_message(&sm1.into_bytes()).unwrap()
        {
            parser.handle_response(*stream_response, &mut emit).unwrap();
        } else {
            panic!("expected InvocationResponse");
        }

        // Text (f1) + tool call (f2: args in f3, is_complete in f4) + extended usage (f5: reasoning in f6)
        let mut txt = proto::ProtoWriter::new();
        txt.write_string(1, "hello");
        let mut tc = proto::ProtoWriter::new();
        tc.write_string(1, "call_1");
        tc.write_string(2, "lookup");
        tc.write_string(3, r#"{"q":"x"}"#);
        tc.write_bool(4, true);
        let mut ext_u = proto::ProtoWriter::new();
        ext_u.write_u64(1, 100);
        ext_u.write_u64(2, 25);
        ext_u.write_u64(3, 50);
        ext_u.write_u64(6, 10);
        let mut sr2 = proto::ProtoWriter::new();
        sr2.write_message(1, &txt.into_bytes());
        sr2.write_message(2, &tc.into_bytes());
        sr2.write_message(5, &ext_u.into_bytes());
        let mut ir2 = proto::ProtoWriter::new();
        ir2.write_string(1, "inv-1");
        ir2.write_message(2, &sr2.into_bytes());
        let mut sm2 = proto::ProtoWriter::new();
        sm2.write_message(3, &ir2.into_bytes());
        if let proto::RunInferenceServerMessage::InvocationResponse { stream_response } =
            proto::decode_server_message(&sm2.into_bytes()).unwrap()
        {
            parser.handle_response(*stream_response, &mut emit).unwrap();
        }

        parser.handle_end(None, &mut emit).unwrap();
        assert!(parser.is_finished());
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, AiStreamDelta::ThinkingDelta(s) if s == "plan step"))
        );
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, AiStreamDelta::TextDelta(s) if s == "hello"))
        );
        assert!(deltas.iter().any(|d| matches!(d, AiStreamDelta::ToolCallComplete { tool_call, .. } if tool_call.name == "lookup" && tool_call.arguments == r#"{"q":"x"}"#)));
        assert!(deltas.iter().any(|d| matches!(d, AiStreamDelta::Usage(u) if u.prompt_tokens == 100 && u.completion_tokens == 25 && u.cache_read_tokens == Some(50) && u.reasoning_tokens == Some(10))));
        assert!(deltas.iter().any(
            |d| matches!(d, AiStreamDelta::Done { stop_reason } if stop_reason == "tool_calls")
        ));
    }

    #[test]
    fn reasoning_keeps_summary_and_content_without_forwarding_ciphertext() {
        let request = AiRequest::new(
            "grok-4.6",
            vec![AiItem::reasoning(
                vec!["summary".into(), String::new()],
                vec!["detail".into()],
                Some("opaque".into()),
            )],
        );
        let wire = infer::encode_inference_stream_request(&request).unwrap();
        let mut outer = proto::ProtoReader::new(&wire);
        let Some((1, proto::WireField::Bytes(message))) = outer.next_field().unwrap() else {
            panic!("message")
        };
        let mut reader = proto::ProtoReader::new(message);
        assert_eq!(reader.next_field().unwrap().unwrap().0, 1);
        let Some((7, proto::WireField::Bytes(reasoning))) = reader.next_field().unwrap() else {
            panic!("reasoning")
        };
        let mut part = proto::ProtoReader::new(reasoning);
        let (field, text) = part.next_field().unwrap().unwrap();
        assert_eq!((field, text.as_str()), (2, Some("summary\ndetail")));
        assert!(part.next_field().unwrap().is_none());
        assert!(reader.next_field().unwrap().is_none());
    }

    #[test]
    fn encodes_inference_stream_request_with_tools_and_history() {
        let mut req = AiRequest::new(
            "grok-4.6",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text(std::sync::Arc::new("search docs".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        req.instructions = Some("Be terse.".into());
        req.generation.max_tokens = Some(512);
        req.generation.temperature = Some(0.2);
        req.tools = Some(vec![ToolSpec {
            name: "lookup".into(),
            description: Some("find docs".into()),
            parameters: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
            strict: None,
            defer_loading: None,
        }]);
        let bytes = infer::encode_inference_stream_request(&req).unwrap();
        assert!(!bytes.is_empty());
        let mut r = proto::ProtoReader::new(&bytes);
        let mut fields = Vec::new();
        let mut tool_param_keys = Vec::new();
        while let Some((f, v)) = r.next_field().unwrap() {
            fields.push(f);
            if f == 2
                && let proto::WireField::Bytes(tool_bytes) = v
            {
                let mut tr = proto::ProtoReader::new(tool_bytes);
                while let Some((tf, tv)) = tr.next_field().unwrap() {
                    if tf == 3
                        && let proto::WireField::Bytes(struct_bytes) = tv
                    {
                        let mut sr = proto::ProtoReader::new(struct_bytes);
                        while let Some((sf, sv)) = sr.next_field().unwrap() {
                            if sf == 1
                                && let proto::WireField::Bytes(entry_bytes) = sv
                            {
                                let mut er = proto::ProtoReader::new(entry_bytes);
                                while let Some((ef, ev)) = er.next_field().unwrap() {
                                    if ef == 1
                                        && let Some(k) = ev.as_str()
                                    {
                                        tool_param_keys.push(k.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(fields.contains(&1)); // messages
        assert!(fields.contains(&2)); // tools
        assert!(fields.contains(&4)); // model_config
        assert!(!fields.contains(&5)); // model_id is run-scoped
        assert!(!fields.contains(&6)); // invocation_id is run-scoped
        assert!(!fields.contains(&7)); // requested_model is run-scoped
        assert!(!fields.contains(&8)); // conversation_id is run-scoped
        assert_eq!(
            tool_param_keys,
            vec!["jsonSchema".to_owned()],
            "InferenceAgentTool.parameters must wrap schema in {{\"jsonSchema\": ...}}"
        );
    }

    #[test]
    fn decodes_invocation_end_error_details_with_provider_status_422() {
        use stravia_protocol_contract::protocol::ir::AiErrorKind;

        let mut map_entry = proto::ProtoWriter::new();
        map_entry.write_string(1, "providerStatusCode");
        map_entry.write_string(2, "422");
        let mut custom = proto::ProtoWriter::new();
        custom.write_string(1, "Provider Error");
        custom.write_string(2, "We're having trouble connecting to the model provider.");
        custom.write_bool_always(4, false);
        custom.write_message(7, &map_entry.into_bytes());
        let mut err_details = proto::ProtoWriter::new();
        err_details.write_i32(1, 57); // ERROR_PROVIDER_ERROR
        err_details.write_message(2, &custom.into_bytes());
        let mut detail_wrap = proto::ProtoWriter::new();
        detail_wrap.write_string(1, "aiserver.v1.ErrorDetails");
        detail_wrap.write_bytes(2, &err_details.into_bytes());
        let mut inv_err = proto::ProtoWriter::new();
        inv_err.write_i32(1, 2); // Unknown
        inv_err.write_string(2, "Error");
        inv_err.write_message(3, &detail_wrap.into_bytes());
        let mut inv_end = proto::ProtoWriter::new();
        inv_end.write_string(1, "inv-1");
        inv_end.write_message(2, &inv_err.into_bytes());
        let mut server_msg = proto::ProtoWriter::new();
        server_msg.write_message(4, &inv_end.into_bytes());

        let decoded = proto::decode_server_message(&server_msg.into_bytes()).unwrap();
        let proto::RunInferenceServerMessage::InvocationEnd { error: Some(err) } = decoded else {
            panic!("expected InvocationEnd with error");
        };
        let mut parser = infer::RunInferenceStream::new("inv-1", "grok-4.7");
        let mut deltas = Vec::new();
        parser
            .handle_end(Some(err), &mut |d| {
                deltas.push(d);
                Ok(())
            })
            .unwrap();
        let Some(AiStreamDelta::StreamError { error }) = deltas.into_iter().next() else {
            panic!("expected StreamError delta");
        };
        assert_eq!(error.kind, AiErrorKind::InvalidRequest);
        assert_eq!(error.status_code, Some(422));
        assert!(error.message.contains("Provider Error"));
        assert!(error.message.contains("422"));
    }

    #[test]
    fn deduplicates_complete_tool_call_snapshot_after_streamed_deltas() {
        let mut parser = infer::RunInferenceStream::new("inv-tool", "grok-4.7");
        let mut deltas = Vec::new();
        let delta_frame = proto::InferenceStreamResponse {
            tool_call: Some(proto::ToolCallPart {
                tool_call_id: "call_1".into(),
                tool_name: "Echo".into(),
                args_delta: Some(r#"{"text":"stravia-live-ok"}"#.into()),
                is_complete: false,
            }),
            ..Default::default()
        };
        let complete_frame = proto::InferenceStreamResponse {
            tool_call: Some(proto::ToolCallPart {
                tool_call_id: "call_1".into(),
                tool_name: "Echo".into(),
                args_delta: Some(r#"{"text":"stravia-live-ok"}"#.into()),
                is_complete: true,
            }),
            ..Default::default()
        };
        parser
            .handle_response(delta_frame, &mut |d| {
                deltas.push(d);
                Ok(())
            })
            .unwrap();
        parser
            .handle_response(complete_frame, &mut |d| {
                deltas.push(d);
                Ok(())
            })
            .unwrap();

        let delta_chunks: Vec<&str> = deltas
            .iter()
            .filter_map(|d| match d {
                AiStreamDelta::ToolCallDelta { arguments, .. } => Some(arguments.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(delta_chunks, vec![r#"{"text":"stravia-live-ok"}"#]);

        let completed = deltas
            .iter()
            .find_map(|d| match d {
                AiStreamDelta::ToolCallComplete { tool_call, .. } => Some(tool_call),
                _ => None,
            })
            .expect("expected ToolCallComplete");
        assert_eq!(completed.arguments, r#"{"text":"stravia-live-ok"}"#);
    }

    #[test]
    fn parses_end_stream_free_tier_model_gating_and_resolves_fallback() {
        use stravia_protocol_contract::protocol::ir::AiErrorKind;
        use stravia_protocol_contract::thinking::TargetThinkingControl;

        let payload = serde_json::to_vec(&json!({
            "error": {
                "code": "resource_exhausted",
                "message": "Error",
                "details": [{
                    "type": "aiserver.v1.ErrorDetails",
                    "debug": {
                        "error": "ERROR_RATE_LIMITED_CHANGEABLE",
                        "details": {
                            "title": "Model unavailable on Free",
                            "detail": "Free includes Grok 4.7, Grok 4.6, and Auto with fixed settings. Switch to an included model to continue.",
                            "isRetryable": false
                        }
                    }
                }]
            }
        }))
        .unwrap();
        let end_err = infer::check_end_stream_error(&payload).unwrap_err();
        assert!(end_err.free_tier_gating);
        assert_eq!(
            end_err.error.kind.model_error_kind(),
            Some(AiErrorKind::AuthorizationError)
        );
        assert!(end_err.error.message.contains("Model unavailable on Free"));
        assert!(end_err.error.message.contains("fixed settings"));

        let catalog = serde_json::to_vec(&json!({
            "models": [{
                "name": "grok-4.7",
                "parameterDefinitions": [
                    {
                        "id": "context",
                        "parameterType": { "enumParameter": { "values": [{ "value": "256k" }, { "value": "500k" }] } }
                    },
                    {
                        "id": "reasoning_effort",
                        "parameterType": { "enumParameter": { "values": [{ "value": "low" }, { "value": "medium" }, { "value": "high" }] } }
                    }
                ],
                "variants": [
                    {
                        "parameterValues": [
                            { "id": "context", "value": "256k" },
                            { "id": "reasoning_effort", "value": "medium" },
                            { "id": "fast", "value": "false" }
                        ],
                        "isMaxMode": false
                    },
                    {
                        "parameterValues": [
                            { "id": "context", "value": "256k" },
                            { "id": "reasoning_effort", "value": "medium" },
                            { "id": "fast", "value": "true" }
                        ],
                        "isMaxMode": false
                    },
                    {
                        "parameterValues": [
                            { "id": "context", "value": "256k" },
                            { "id": "reasoning_effort", "value": "high" },
                            { "id": "fast", "value": "true" }
                        ],
                        "isMaxMode": false,
                        "isDefaultNonMaxConfig": true
                    }
                ]
            }]
        }))
        .unwrap();
        let discovered = discovery::parse_available_models(&catalog).unwrap();
        let meta = stravia_vendor_sdk::ModelMetadata {
            id: Some("grok-4.7".into()),
            family: None,
            selector: None,
            capabilities: discovered.models[0].capabilities.clone(),
            extensions: discovered.models[0].metadata.clone(),
        };

        let base_req = AiRequest::new(
            "grok-4.7",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text(std::sync::Arc::new("hi".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        let default_res = infer::resolve_requested_model(&base_req, Some(&meta)).unwrap();
        let fallback = infer::resolve_free_tier_fallback(&base_req, Some(&meta), &default_res)
            .expect("default high+fast=true should fall back to medium+fast=false on Free");
        assert!(!fallback.max_mode);
        assert_eq!(
            fallback.parameters,
            vec![
                proto::ModelParameter {
                    id: "context".into(),
                    value: "256k".into()
                },
                proto::ModelParameter {
                    id: "reasoning_effort".into(),
                    value: "medium".into()
                },
                proto::ModelParameter {
                    id: "fast".into(),
                    value: "false".into()
                },
            ]
        );
        // Already at fallback -> no further retry
        assert!(infer::resolve_free_tier_fallback(&base_req, Some(&meta), &fallback).is_none());

        // Explicit medium (which starts with fast=true) also falls back to medium+fast=false
        let mut med_req = base_req.clone();
        med_req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "medium".into(),
        });
        let med_res = infer::resolve_requested_model(&med_req, Some(&meta)).unwrap();
        assert_eq!(
            infer::resolve_free_tier_fallback(&med_req, Some(&meta), &med_res),
            Some(fallback)
        );

        // Explicit high does not silently downgrade effort
        let mut high_req = base_req;
        high_req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "high".into(),
        });
        let high_res = infer::resolve_requested_model(&high_req, Some(&meta)).unwrap();
        assert!(infer::resolve_free_tier_fallback(&high_req, Some(&meta), &high_res).is_none());
    }

    #[test]
    fn decodes_cursor_dashboard_usage_and_plan_info() {
        let mut pu = proto::ProtoWriter::new();
        pu.write_i32(1, 500);
        pu.write_i32(2, 500);
        pu.write_i32(4, 1500);
        pu.write_i32(5, 2000);
        pu.write_f64(14, 25.0);
        let mut usage = proto::ProtoWriter::new();
        usage.write_i64_always(1, 1_700_000_000_000);
        usage.write_i64_always(2, 1_702_592_000_000);
        usage.write_message(3, &pu.into_bytes());
        usage.write_bool(6, true);
        let decoded = proto::decode_current_period_usage(&usage.into_bytes()).unwrap();
        assert!(decoded.enabled);
        assert_eq!(decoded.billing_cycle_end_ms, Some(1_702_592_000_000));
        let plan_usage = decoded.plan_usage.unwrap();
        assert_eq!(plan_usage.included_spend, 500);
        assert_eq!(plan_usage.limit, 2000);
        assert_eq!(plan_usage.remaining, 1500);
        assert_eq!(plan_usage.total_percent_used, Some(25.0));

        let mut info_inner = proto::ProtoWriter::new();
        info_inner.write_string(1, "Pro");
        info_inner.write_i32(2, 2000);
        info_inner.write_string(3, "$20/mo");
        info_inner.write_i32(6, 2);
        info_inner.write_i64_always(7, 1_702_000_000_000);
        let mut info = proto::ProtoWriter::new();
        info.write_message(1, &info_inner.into_bytes());
        let decoded_info = proto::decode_plan_info(&info.into_bytes()).unwrap();
        assert_eq!(decoded_info.plan_name.as_deref(), Some("Pro"));
        assert_eq!(decoded_info.included_amount_cents, Some(2000));
        assert_eq!(decoded_info.price.as_deref(), Some("$20/mo"));
        assert_eq!(
            decoded_info.included_usage_period,
            proto::IncludedUsagePeriod::Weekly
        );
        assert_eq!(
            decoded_info.included_usage_resets_at_ms,
            Some(1_702_000_000_000)
        );

        let mut hard = proto::ProtoWriter::new();
        hard.write_i32(1, 50);
        hard.write_bool(2, true);
        let decoded_hard = proto::decode_hard_limit(&hard.into_bytes()).unwrap();
        assert_eq!(
            decoded_hard,
            proto::HardLimit {
                hard_limit: 50,
                no_usage_based_allowed: true,
            }
        );
    }

    #[test]
    fn streaming_headers_match_unified_tui_captures() {
        let headers = infer::streaming_headers("tok", &"a".repeat(64), "req-1");
        for sample in [
            include_str!("../tests/fixtures/grok-interactive.json"),
            include_str!("../tests/fixtures/grok-interactive.repeat.json"),
        ] {
            let capture: Value = serde_json::from_str(sample).unwrap();
            let fields = capture["h2"]["headers"].as_array().unwrap();
            let expected = &fields[4..]; // H2 pseudo-headers belong to the transport.
            assert_eq!(headers.len(), expected.len());
            for ((name, value), field) in headers.iter().zip(expected) {
                assert_eq!(name, &field["name"]);
                if field["value"] != "<redacted>" && name != "x-cursor-client-version" {
                    assert_eq!(value, &field["value"], "{name}");
                }
            }
        }
    }

    fn decode_requested_model(bytes: &[u8]) -> (String, bool, Vec<proto::ModelParameter>) {
        let mut r = proto::ProtoReader::new(bytes);
        let mut model_id = String::new();
        let mut max_mode = false;
        let mut params = Vec::new();
        while let Some((field, val)) = r.next_field().unwrap() {
            match (field, val) {
                (1, proto::WireField::Bytes(b)) => {
                    model_id = String::from_utf8(b.to_vec()).unwrap();
                }
                (2, proto::WireField::Varint(v)) => {
                    max_mode = v != 0;
                }
                (3, proto::WireField::Bytes(b)) => {
                    let mut pr = proto::ProtoReader::new(b);
                    let mut id = String::new();
                    let mut value = String::new();
                    while let Some((pf, pv)) = pr.next_field().unwrap() {
                        match (pf, pv) {
                            (1, proto::WireField::Bytes(pb)) => {
                                id = String::from_utf8(pb.to_vec()).unwrap();
                            }
                            (2, proto::WireField::Bytes(pb)) => {
                                value = String::from_utf8(pb.to_vec()).unwrap();
                            }
                            _ => {}
                        }
                    }
                    params.push(proto::ModelParameter { id, value });
                }
                _ => {}
            }
        }
        (model_id, max_mode, params)
    }

    #[test]
    fn discovery_filters_non_runnable_models_and_parses_context_and_efforts() {
        let payload = serde_json::to_vec(&json!({
            "models": [
                {
                    "name": "   "
                },
                {
                    "name": "non-agent-model",
                    "supportsAgent": false
                },
                {
                    "name": "cmdk-only-model",
                    "onlySupportsCmdK": true
                },
                {
                    "name": "disabled-string-model",
                    "degradationStatus": "DEGRADATION_STATUS_DISABLED"
                },
                {
                    "name": "disabled-num-model",
                    "degradationStatus": 2
                },
                {
                    "name": "claude-fable-5-2",
                    "requiresDataRetention": true,
                    "reasonForZdrConsentBlock": "individual_settings_blocked"
                },
                {
                    "name": "default",
                    "clientDisplayName": "Auto",
                    "supportsAgent": true,
                    "supportsThinking": false
                },
                {
                    "name": "grok-4.6",
                    "clientDisplayName": "Grok 4.6",
                    "serverModelName": "grok-4.6-prod",
                    "supportsAgent": true,
                    "supportsThinking": true,
                    "supportsImages": true,
                    "contextTokenLimit": 500000,
                    "tagline": "Fast reasoning model",
                    "parameterDefinitions": [
                        {
                            "id": "effort",
                            "name": "Effort",
                            "parameterType": {
                                "enumParameter": {
                                    "values": [
                                        { "value": "default" },
                                        { "value": "low" },
                                        { "value": "medium" },
                                        { "value": "high" },
                                        { "value": "xhigh", "blockedByAdminAllowlist": true }
                                    ]
                                }
                            }
                        }
                    ],
                    "variants": [
                        {
                            "parameterValues": [{ "id": "effort", "value": "medium" }],
                            "isMaxMode": false,
                            "isDefaultNonMaxConfig": true
                        },
                        {
                            "parameterValues": [{ "id": "effort", "value": "high" }],
                            "isMaxMode": false
                        }
                    ]
                },
                {
                    "name": "max-only-model",
                    "clientDisplayName": "Max Only",
                    "supportsNonMaxMode": false,
                    "requiresDataRetention": true,
                    "contextTokenLimit": 300000,
                    "contextTokenLimitForMaxMode": 1000000,
                    "variants": [
                        {
                            "parameterValues": [
                                { "id": "reasoning", "value": "high" },
                                { "id": "context", "value": "1000000" }
                            ],
                            "isMaxMode": true,
                            "isDefaultMaxConfig": true
                        },
                        {
                            "parameterValues": [
                                { "id": "reasoning", "value": "max" },
                                { "id": "context", "value": "1000000" }
                            ],
                            "isMaxMode": true
                        }
                    ]
                },
                {
                    "name": "context-param-only",
                    "supportsThinking": false,
                    "parameterDefinitions": [
                        {
                            "id": "context",
                            "parameterType": {
                                "enumParameter": {
                                    "values": [{ "value": "256k" }, { "value": "1m" }]
                                }
                            }
                        }
                    ]
                }
            ]
        }))
        .unwrap();

        let resp = discovery::parse_available_models(&payload).unwrap();
        let ids: Vec<&str> = resp.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "default",
                "grok-4.6",
                "max-only-model",
                "context-param-only"
            ]
        );

        let grok = &resp.models[1];
        assert_eq!(grok.metadata["operations"], json!(["infer"]));
        assert_eq!(grok.metadata["limit"]["context"], json!(500_000));
        assert_eq!(
            grok.metadata["reasoning_efforts"],
            json!(["low", "medium", "high"])
        );
        assert_eq!(
            grok.metadata["grok_reasoning_parameter_id"],
            json!("effort")
        );
        assert_eq!(grok.metadata["description"], json!("Fast reasoning model"));
        assert!(!grok.metadata.contains_key("reasoning"));

        let max_only = &resp.models[2];
        assert_eq!(max_only.metadata["limit"]["context"], json!(1_000_000));
        assert_eq!(max_only.metadata["grok_max_mode_only"], json!(true));
        assert_eq!(
            max_only.metadata["reasoning_efforts"],
            json!(["high", "max"])
        );
        assert_eq!(
            max_only.metadata["grok_reasoning_parameter_id"],
            json!("reasoning")
        );

        let ctx_only = &resp.models[3];
        assert_eq!(ctx_only.metadata["limit"]["context"], json!(256_000));
        assert!(!ctx_only.metadata.contains_key("reasoning_efforts"));
    }

    #[test]
    fn infer_resolves_variants_and_encodes_effort_parameters_in_run_request_only() {
        use stravia_protocol_contract::thinking::{TargetThinkingControl, ThinkingLevel};

        let payload = serde_json::to_vec(&json!({
            "models": [{
                "name": "grok-4.6",
                "parameterDefinitions": [{
                    "id": "effort",
                    "parameterType": {
                        "enumParameter": {
                            "values": [
                                { "value": "low" },
                                { "value": "medium" },
                                { "value": "high" },
                                { "value": "xhigh" }
                            ]
                        }
                    }
                }],
                "variants": [
                    {
                        "parameterValues": [
                            { "id": "effort", "value": "medium" },
                            { "id": "context", "value": "256k" }
                        ],
                        "isMaxMode": false,
                        "isDefaultNonMaxConfig": true
                    },
                    {
                        "parameterValues": [
                            { "id": "effort", "value": "high" },
                            { "id": "context", "value": "256k" }
                        ],
                        "isMaxMode": false
                    },
                    {
                        "parameterValues": [
                            { "id": "effort", "value": "xhigh" },
                            { "id": "context", "value": "1m" }
                        ],
                        "isMaxMode": true
                    }
                ]
            }]
        }))
        .unwrap();
        let discovered = discovery::parse_available_models(&payload).unwrap();
        let model_meta = stravia_vendor_sdk::ModelMetadata {
            id: Some("grok-4.6".into()),
            family: None,
            selector: None,
            capabilities: discovered.models[0].capabilities.clone(),
            extensions: discovered.models[0].metadata.clone(),
        };

        // 1. No reasoning requested -> default non-max variant
        let base_req = AiRequest::new(
            "grok-4.6",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text(std::sync::Arc::new("hi".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        let default_res = infer::resolve_requested_model(&base_req, Some(&model_meta)).unwrap();
        assert!(!default_res.max_mode);
        assert_eq!(
            default_res.parameters,
            vec![
                proto::ModelParameter {
                    id: "effort".into(),
                    value: "medium".into(),
                },
                proto::ModelParameter {
                    id: "context".into(),
                    value: "256k".into(),
                },
            ]
        );

        // 2. Explicit xhigh -> solves max-mode variant and preserves sibling context=1m
        let mut xhigh_req = base_req.clone();
        xhigh_req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "xhigh".into(),
        });
        let xhigh_res = infer::resolve_requested_model(&xhigh_req, Some(&model_meta)).unwrap();
        assert!(xhigh_res.max_mode);
        assert_eq!(
            xhigh_res.parameters,
            vec![
                proto::ModelParameter {
                    id: "effort".into(),
                    value: "xhigh".into(),
                },
                proto::ModelParameter {
                    id: "context".into(),
                    value: "1m".into(),
                },
            ]
        );

        // Verify wire encoding in RunInferenceRunRequest (field 1 -> field 3)
        let conversation = proto::RunConversation {
            id: "conv-1".into(),
            fork_source: None,
        };
        let client_run_msg =
            infer::encode_run_request_for(&conversation, "grok-4.6", &xhigh_res, &xhigh_req);
        let mut outer = proto::ProtoReader::new(&client_run_msg);
        let run_req_bytes = match outer.next_field().unwrap() {
            Some((1, proto::WireField::Bytes(b))) => b,
            other => panic!("expected RunInferenceClientMessage.run_request, got {other:?}"),
        };
        let mut rr = proto::ProtoReader::new(run_req_bytes);
        let mut rr_requested = None;
        while let Some((f, v)) = rr.next_field().unwrap() {
            assert_ne!(f, 28, "ordinary turns have no fork cache key");
            if f == 3
                && let proto::WireField::Bytes(b) = v
            {
                rr_requested = Some(decode_requested_model(b));
            }
        }
        assert_eq!(
            rr_requested,
            Some(("grok-4.6".into(), true, xhigh_res.parameters.clone()))
        );

        // Verify InferenceStreamRequest omits run-scoped fields 5/6/7/8 (rejected by live api2.cursor.sh)
        let stream_bytes = infer::encode_inference_stream_request(&xhigh_req).unwrap();
        let mut sr = proto::ProtoReader::new(&stream_bytes);
        let mut stream_fields = Vec::new();
        while let Some((f, _)) = sr.next_field().unwrap() {
            stream_fields.push(f);
        }
        assert!(stream_fields.contains(&1));
        for forbidden in [5u32, 6, 7, 8] {
            assert!(
                !stream_fields.contains(&forbidden),
                "InferenceStreamRequest must not set run-scoped field {forbidden}"
            );
        }

        // 3. TargetThinkingControl::Hidden -> default variant
        let mut hidden_req = base_req.clone();
        hidden_req.reasoning.target_control = Some(TargetThinkingControl::Hidden);
        let hidden_res = infer::resolve_requested_model(&hidden_req, Some(&model_meta)).unwrap();
        assert_eq!(hidden_res, default_res);

        // 4. Unsupported effort rejected with ErrorKind::Invalid
        let mut bad_req = base_req.clone();
        bad_req.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "max".into(),
        });
        let err = infer::resolve_requested_model(&bad_req, Some(&model_meta)).unwrap_err();
        assert!(matches!(err.kind, ErrorKind::Invalid));

        // 5. Discovered model without effort parameter: explicit target_control fails, bare level is ignored
        let no_effort_meta = stravia_vendor_sdk::ModelMetadata {
            id: Some("grok-fast".into()),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            extensions: [(discovery::META_PARAMETERS_KNOWN.into(), json!(true))]
                .into_iter()
                .collect(),
        };
        let mut level_only = base_req.clone();
        level_only.reasoning.level = Some(ThinkingLevel::High);
        let level_res = infer::resolve_requested_model(&level_only, Some(&no_effort_meta)).unwrap();
        assert!(level_res.parameters.is_empty());
        let mut explicit_on_no_effort = base_req.clone();
        explicit_on_no_effort.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "high".into(),
        });
        assert!(matches!(
            infer::resolve_requested_model(&explicit_on_no_effort, Some(&no_effort_meta))
                .unwrap_err()
                .kind,
            ErrorKind::Invalid
        ));

        // 6. Manual model (no metadata) forwards effort using default `reasoning` parameter ID
        let manual_res = infer::resolve_requested_model(&level_only, None).unwrap();
        assert_eq!(
            manual_res.parameters,
            vec![proto::ModelParameter {
                id: "reasoning".into(),
                value: "high".into(),
            }]
        );
    }
}
