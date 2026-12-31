//! OpenCode Zen 免费层专属 Vendor 插件。
//!
//! 免费层使用私有客户端门控；本插件按隔离抓包的官方 OpenCode `2.6.7`
//! （Bun `1.4.4`）构造 `opencode/latest/2.6.7/cli` UA、确定性 `ses_` 身份、
//! 40 位 hex `x-opencode-project`、W3C `traceparent` / `b3` 链路头、stream、
//! `max_completion_tokens` 与工具声明，并移除非默认 `tool_choice`。
//! 缺失的 `shell`/`read` 只补声明并追加不可调用禁令，不提供工具执行器，不覆盖
//! 客户端同名工具。成功实调不代表全部模型或未来门控都可用；原生拒绝照常返回。
//! 依据与实测：docs/research/opencode-free-models.md §3.4。
//!
//! 本插件独立发布：不负责 `/inference/go/openai/v1` 付费面（该面反向拒绝带 tools 的
//! 请求），也不接管 base 的 `opencode` Profile——免费通道是一个单独的
//! `opencode-free` Provider Profile，由管理员导入本插件后新增。

mod connection;
mod native_identity;
mod native_tools;

mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::{BTreeMap, BTreeSet};

use semver::Version;
use serde_json::Value;
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_common::common;
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::{
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField, ConfigFieldKind,
    ConfigGroup, DataCompatibility, DiscoverResponse, DiscoveredModel, ErrorKind, GuestHost,
    NetworkDeclaration, Operation, OperationInput, OperationOutput, PluginError,
    ProviderDescriptor, ProviderSnapshot, VendorDescriptor, VendorKind,
    net::{self, Fields, Request},
    read_http_body,
};

const VENDOR_ID: &str = "opencode-free";
const CHANNEL_ID: &str = "default";
/// 本插件已验证的 Chat Completions 面，不把其他模型协议宣称为已支持。
const PROTOCOL: &str = "openai-compatible/chat-completions/v1";
const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";
const MAX_MODELS_BODY: usize = 4 * 1024 * 1024;

const FREE_MODEL_SUFFIX: &str = "-free";
/// 不带 `-free` 后缀的免费模型。免费名单随上游轮换；轮换失效时上游返回
/// 明确的模型不可用错误，此处不扩列兜底。
const UNSUFFIXED_FREE_MODELS: &[&str] = &["big-pickle"];

/// 官方 2.6.7（Bun 1.4.4）两次独立隔离抓包实测的完整 UA，不能独立猜测版本或字段。
const CLIENT_USER_AGENT: &str = "opencode/latest/2.6.7/cli";

fn is_free_tier_model(model: &str) -> bool {
    model.ends_with(FREE_MODEL_SUFFIX) || UNSUFFIXED_FREE_MODELS.contains(&model)
}

fn is_discoverable_free_chat_model(entry: &Value) -> bool {
    let Some(id) = entry.get("id").and_then(Value::as_str) else {
        return false;
    };
    if !is_free_tier_model(id) {
        return false;
    }
    // 排除非 chat 类型（如 `jev-1.13-free` 的 `type: "decision"` / `systemone`）。
    if entry
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "chat")
    {
        return false;
    }
    if entry
        .get("api")
        .and_then(Value::as_object)
        .is_some_and(|api| !api.contains_key("chat-completions"))
    {
        return false;
    }
    if entry
        .pointer("/cost/text/input/price")
        .and_then(Value::as_f64)
        .is_some_and(|price| price != 0.0)
    {
        return false;
    }
    if entry
        .pointer("/cost/text/output/price")
        .and_then(Value::as_f64)
        .is_some_and(|price| price != 0.0)
    {
        return false;
    }
    true
}

fn set_header(headers: &mut Fields, name: &str, value: String) {
    headers.remove(name);
    headers.append(name, value.into_bytes());
}

fn bun_options() -> net::Options {
    let mut options = net::Options::new();
    options.shape("plugin:bun-1-4-4").expect("valid bun shape");
    options
        .response_decoding(&[
            net::Coding::Gzip,
            net::Coding::Deflate,
            net::Coding::Br,
            net::Coding::Zstd,
        ])
        .expect("valid response codings");
    options
}

fn setting<'a>(provider: &'a ProviderSnapshot, key: &str) -> Option<&'a str> {
    provider
        .credentials
        .get(key)
        .or_else(|| provider.options.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn apply_auth(provider: &ProviderSnapshot, headers: &mut Fields) {
    // Zen 官方客户端无 key 时发送字面量 `Bearer public`，上游对
    // `allowAnonymous` 免费模型放行并改用 IP 限流。
    let token = setting(provider, "apiKey").unwrap_or("public");
    set_header(headers, "Authorization", format!("Bearer {token}"));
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

// OpenCode 2.6.7's OpenAI chat protocol (`packages/ai/src/protocols/openai-chat.ts`)
// emits this closed Chat surface, using `max_completion_tokens` for OpenCode Console.
// Function schemas and arguments are application data, not request controls.
fn project_body(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    object.retain(|name, _| {
        matches!(
            name.as_str(),
            "model"
                | "messages"
                | "stream"
                | "stream_options"
                | "temperature"
                | "top_p"
                | "max_completion_tokens"
                | "max_tokens"
                | "stop"
                | "frequency_penalty"
                | "presence_penalty"
                | "seed"
                | "response_format"
                | "tools"
                | "tool_choice"
                | "reasoning_effort"
                | "verbosity"
                | "user"
        )
    });
    if let Some(max_tokens) = object.remove("max_tokens") {
        object
            .entry("max_completion_tokens".to_owned())
            .or_insert(max_tokens);
    }
    let streaming = object.get("stream").and_then(Value::as_bool) == Some(true);
    if let Some(options) = object
        .get_mut("stream_options")
        .and_then(Value::as_object_mut)
    {
        options.retain(|name, _| name == "include_usage");
        // Native streaming always requests usage, independently of downstream usage events.
        if streaming {
            if let Some(include_usage) = options.get_mut("include_usage") {
                *include_usage = Value::Bool(true);
            } else {
                options.insert("include_usage".into(), Value::Bool(true));
            }
        }
    } else if streaming {
        object.insert(
            "stream_options".into(),
            serde_json::json!({"include_usage": true}),
        );
    }
    if let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| tool.get("type").and_then(Value::as_str) == Some("function"));
        for tool in tools {
            if let Some(tool) = tool.as_object_mut() {
                tool.retain(|name, _| matches!(name.as_str(), "type" | "function"));
                if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
                    function.retain(|name, _| {
                        matches!(
                            name.as_str(),
                            "name" | "description" | "parameters" | "strict"
                        )
                    });
                }
            }
        }
    }
}

// OpenCode model-resolver.ts 为官方 HTTPS 推理启用 gzip；自定义网关不假设支持解压。
fn inference_options(url: &str, headers: &mut Fields) -> net::Options {
    let mut options = bun_options();
    if url.starts_with("https://")
        && stravia_vendor_common::account_hold::is_official_host(url, &["opencode.ai"])
    {
        headers.append("Content-Encoding", b"gzip".to_vec());
        options
            .request_encoding(net::Coding::Gzip)
            .expect("valid gzip encoding");
    }
    options
}

fn execute_inference(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    mut request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    let model = provider
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| common::plugin_error(ErrorKind::Invalid, "inference requires a model"))?;
    request.model = model.to_owned();
    if matches!(
        request.tool_choice,
        Some(stravia_protocol_contract::protocol::ir::ToolChoice::Native(
            _
        ))
    ) {
        request.tool_choice = None;
    }
    request.parameters.native_tools.clear();
    if is_free_tier_model(model) {
        native_tools::prepare(&mut request);
    }
    let mut encoded = common::encode_inference_request(PROTOCOL, request)?;
    project_body(&mut encoded.body);
    let mut headers = Fields::new();
    apply_auth(provider, &mut headers);
    let url = common::endpoint_url(&provider.base_url, &encoded.path)?;
    let options = inference_options(&url, &mut headers);
    headers.append("Content-Type", b"application/json".to_vec());
    native_identity::apply(provider, &mut headers, Operation::Infer)?;
    headers.append("Connection", b"keep-alive".to_vec());
    headers.append("Accept", b"*/*".to_vec());
    headers.slot("Host");
    headers.append("Accept-Encoding", b"gzip, deflate, br, zstd".to_vec());
    headers.slot("Content-Length");
    let body = serde_json::to_vec(&encoded.body).map_err(|error| {
        common::plugin_error(
            ErrorKind::Invalid,
            format!("failed to serialize codec request: {error}"),
        )
    })?;
    host.emit_started()?;
    let response = host.http_start(
        Request {
            method: "POST".to_owned(),
            url,
            headers,
            body,
        },
        &options,
    )?;
    common::decode_inference(host, PROTOCOL, response)
}

fn discover(host: &GuestHost, provider: &ProviderSnapshot) -> Result<OperationOutput, PluginError> {
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let mut headers = Fields::new();
    headers.append("accept", b"application/json".to_vec());
    native_identity::apply(provider, &mut headers, Operation::Discover)?;
    apply_auth(provider, &mut headers);
    headers.append("accept-encoding", b"gzip, deflate, br, zstd".to_vec());
    let response = host.http_start(
        Request {
            method: "GET".to_owned(),
            url,
            headers,
            body: Vec::new(),
        },
        &bun_options(),
    )?;
    let status = response.status()?;
    let response_headers = response.headers()?;
    let body = read_http_body(&response, MAX_MODELS_BODY)?;
    if !(200..300).contains(&status) {
        return Err(common::upstream_error(status, &response_headers, &body));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| common::plugin_error(ErrorKind::Invalid, "model list is not valid JSON"))?;
    parse_discovery(&value)
}

fn parse_discovery(value: &Value) -> Result<OperationOutput, PluginError> {
    // 本插件只暴露免费 chat-completions 模型：付费模型走 base 的 `opencode` Profile，
    // 非 chat 协议模型（如 `jev-1.13-free` 的 `systemone` decision 模型）不在此面暴露。
    let models = value
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| is_discoverable_free_chat_model(entry))
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .map(|id| DiscoveredModel {
            id: id.to_owned(),
            display_name: id.to_owned(),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            metadata: BTreeMap::from([("operations".into(), serde_json::json!(["infer"]))]),
        })
        .collect();
    Ok(OperationOutput::Discover(DiscoverResponse {
        models,
        next_cursor: None,
    }))
}

pub fn select_protocol(
    _operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    _request: &AiRequest,
) -> Result<String, PluginError> {
    check_provider(channel, provider)?;
    Ok(PROTOCOL.to_owned())
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    check_provider(channel, &provider)?;
    connection::check(host, &provider)
}

pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    match input {
        OperationInput::Infer { provider, request } if operation == Operation::Infer => {
            check_provider(channel, &provider)?;
            execute_inference(host, &provider, request)
        }
        OperationInput::Discover { provider, .. } if operation == Operation::Discover => {
            check_provider(channel, &provider)?;
            discover(host, &provider)
        }
        other => Err(common::unsupported(
            other.operation().as_str(),
            VENDOR_ID,
            channel,
        )),
    }
}

fn string_field(
    key: &str,
    label: stravia_vendor_sdk::LocalizedText,
    description: Option<stravia_vendor_sdk::LocalizedText>,
    secret: bool,
    group: &str,
) -> ConfigField {
    ConfigField {
        key: key.to_owned(),
        label,
        description,
        kind: ConfigFieldKind::String { multiline: false },
        required: false,
        default_json: None::<Value>,
        group: Some(group.to_owned()),
        secret,
        min: None,
        max: None,
        max_length: Some(16_384),
        pattern: None,
        visible_when: None,
    }
}

pub fn descriptor() -> VendorDescriptor {
    let capabilities = BTreeSet::from([Capability::Infer, Capability::ModelDiscovery]);
    VendorDescriptor {
        supports_tool_feedback: false,
        native_custom_tool: false,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![
            serde_json::from_str(include_str!("../egress-shape.json"))
                .expect("valid OpenCode Free egress shape"),
        ],
        vendor_id: VENDOR_ID.into(),
        version: Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "OpenCode Zen Free".into(),
        icon_svg: None,
        description: Some(
            "OpenCode Zen free-tier models (anonymous or Zen key) over the chat-completions surface."
                .into(),
        ),
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            // 目录 ID 复用 `opencode` 以共享目录图标；本插件不消费目录模型。
            catalog_id: Some("opencode".into()),
            icon_svg: Some(
                include_str!("../../../../frontend/stravia-webui/src/assets/icons/opencode-logo-light.svg")
                    .into(),
            ),
            display_name: "OpenCode Zen Free".into(),
            description: Some(
                "Free-tier models on OpenCode Zen. Works without an API key; anonymous use is IP-rate-limited upstream."
                    .into(),
            ),
            channels: vec![ChannelDescriptor {
                id: CHANNEL_ID.into(),
                catalog_id: None,
                name: messages::default_channel(),
                description: None,
                auth: None,
                protocol: Some("openai-compatible".into()),
                protocols: Vec::new(),
                static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(PROTOCOL.into())),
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
            website: Some("https://opencode.ai".into()),
            implementation: None,
            image_reference_limits: Default::default(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: vec![
                ConfigGroup {
                    id: "credentials".into(),
                    label: messages::credentials_group(),
                    generator: None,
                },
            ],
            config_fields: vec![
                string_field(
                    "apiKey",
                    messages::api_key(),
                    Some(messages::api_key_description()),
                    true,
                    "credentials",
                ),
            ],
            network: NetworkDeclaration::default(),
            data_compat: DataCompatibility::default(),
        }],
    }
}

#[cfg(target_arch = "wasm32")]
struct OpencodeFreeVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for OpencodeFreeVendor {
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
stravia_vendor_sdk::export_vendor!(OpencodeFreeVendor);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn non_free_model_decision() {
        assert!(is_free_tier_model("mimo-v2.6-flash-free"));
        assert!(is_free_tier_model("deepseek-v4.1-flash-free"));
        assert!(is_free_tier_model("big-pickle"));
        assert!(!is_free_tier_model("gpt-5.5"));
        assert!(!is_free_tier_model("freedom"));
    }

    #[test]
    fn discovery_filter_excludes_non_chat_and_paid_models() {
        let OperationOutput::Discover(page) =
            parse_discovery(&json!({"data":[{"id":"big-pickle"}]})).unwrap()
        else {
            panic!("expected discovery")
        };
        assert_eq!(page.models[0].metadata["operations"], json!(["infer"]));
        assert!(is_discoverable_free_chat_model(&json!({
            "id": "big-pickle",
            "type": "chat",
            "api": {"chat-completions": {"base_url": "https://opencode.ai/inference/openai/v1"}},
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}
        })));
        assert!(is_discoverable_free_chat_model(&json!({
            "id": "mimo-v2.6-flash-free",
            "type": "chat",
            "api": {"chat-completions": {"base_url": "https://opencode.ai/inference/openai/v1"}},
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}
        })));
        // OpenAI-only fallback without models.dev metadata still works.
        assert!(is_discoverable_free_chat_model(
            &json!({"id": "big-pickle"})
        ));
        // Decision / SystemOne free models must not be exposed on chat-completions.
        assert!(!is_discoverable_free_chat_model(&json!({
            "id": "jev-1.13-free",
            "type": "decision",
            "api": {"systemone": {"base_url": "https://opencode.ai/inference/systemone/v1"}},
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}
        })));
        // Free-suffixed models that became paid must be excluded when cost metadata is present.
        assert!(!is_discoverable_free_chat_model(&json!({
            "id": "retired-free",
            "type": "chat",
            "api": {"chat-completions": {}},
            "cost": {"text": {"input": {"price": 0.5}, "output": {"price": 1.0}}}
        })));
        assert!(!is_discoverable_free_chat_model(&json!({
            "id": "gpt-5.5",
            "type": "chat",
            "api": {"chat-completions": {}},
            "cost": {"text": {"input": {"price": 2.0}, "output": {"price": 8.0}}}
        })));
    }

    #[test]
    fn gzip_header_and_host_encoding_are_paired_only_for_official_https_inference() {
        for (url, gzip) in [
            (DEFAULT_BASE_URL, true),
            ("http://opencode.ai/v1", false),
            ("https://opencode.ai.example/v1", false),
            ("https://localhost/v1", false),
        ] {
            let mut headers = Fields::new();
            let options = inference_options(url, &mut headers);
            assert_eq!(
                headers.get("Content-Encoding"),
                gzip.then_some(b"gzip".as_slice())
            );
            assert_eq!(
                options
                    .iter()
                    .find(|(k, _)| *k == net::keys::REQUEST_ENCODING)
                    .map(|(_, v)| v),
                gzip.then_some("gzip")
            );
        }
    }

    #[test]
    fn native_body_projection_drops_unknown_controls_not_schema_data() {
        let mut body = json!({
            "model":"big-pickle","messages":[{"role":"user","content":"hello"}],
            "stream":true,"stream_options":{"include_usage":false,"future":true},
            "max_tokens":1024,
            "verbosity":"low","top_k":99,"parallel_tool_calls":false,
            "extra_body":{"tools":[{"type":"computer"}]},"metadata":{"injected":true},
            "tools":[{"type":"function","future":true,"function":{
                "name":"read","future":true,
                "parameters":{"type":"object","properties":{"future":{"type":"string"}}}
            }},{"type":"computer","name":"foreign"}]
        });
        project_body(&mut body);
        assert!(body.get("extra_body").is_none());
        assert!(body.get("metadata").is_none());
        assert!(body.get("top_k").is_none());
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 1024);
        assert_eq!(body["verbosity"], "low");
        assert_eq!(body["stream_options"], json!({"include_usage":true}));
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert!(body["tools"][0].get("future").is_none());
        assert!(body["tools"][0]["function"].get("future").is_none());
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["future"]["type"],
            "string"
        );
    }
}
