mod acp;
mod acp_config;
mod aicode;
mod allowance;
mod auth;
mod business;
mod catalog;
mod client;
mod connection;
mod dpop;
mod lifecycle;
mod media_generation;
mod opencode_config;
mod opencode_prompt;
mod prompt_filter;
mod search;
mod selector;
mod ultra_allowance;
mod ultra_auth;
mod ultra_catalog;
mod ultra_wire;
mod wire;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::BTreeSet;

use stravia_protocol_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
use stravia_protocol_contract::protocol::ir::AiRequest;
use stravia_vendor_common::common;
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::{
    AuthCallback, AuthCallbackPort, AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType,
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField, ConfigFieldKind,
    ConfigGroup, ConfigGroupGenerator, ConfigValidationMode, DataCompatibility, ErrorKind,
    FieldCondition, GuestHost, NetworkDeclaration, Operation, OperationInput, OperationOutput,
    OriginDeclaration, PluginError, ProviderDescriptor, ProviderSnapshot, VendorDescriptor,
    VendorKind,
};

const VENDOR_ID: &str = "antigravity";
const CHANNEL: &str = "oauth";
const BUSINESS_CHANNEL: &str = "business";
pub(crate) const GOOGLE_AI_ULTRA_CHANNEL: &str = "google-ai-ultra";
const GOOGLE_INTERACTIONS_PROTOCOL: &str = "google-interactions";
const GOOGLE_INTERACTIONS_STATIC_PROTOCOL: &str = "google-interactions/v1beta";

const SYSTEM_PROMPT_PREFIX_OPTION: &str = "system_prompt_prefix";
const ACP_PROMPT_GROUP: &str = "acp_prompt";
pub(crate) const ACP_WORKSPACE_DIR_OPTION: &str = "acp_workspace_dir";
pub(crate) const ACP_APP_DATA_DIR_OPTION: &str = "acp_app_data_dir";
pub(crate) const ACP_APPEND_PROMPT_OPTION: &str = "acp_append_prompt";
pub(crate) const ACP_SYSTEM_PROMPT_ACK_OPTION: &str = "acp_system_prompt_ack";

pub(crate) const OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION: &str = "opencode_system_prompt_prefix";
pub(crate) const OPENCODE_PROMPT_GROUP: &str = "opencode_prompt";
pub(crate) const OPENCODE_WORKSPACE_DIR_OPTION: &str = "opencode_workspace_dir";
pub(crate) const OPENCODE_MCP_SERVER_OPTION: &str = "opencode_mcp_server";
pub(crate) const OPENCODE_APPEND_PROMPT_OPTION: &str = "opencode_append_prompt";
pub(crate) const OPENCODE_SYSTEM_PROMPT_ACK_OPTION: &str = "opencode_system_prompt_ack";

pub(crate) const API_BACKEND_OPTION: &str = "api_backend";
pub(crate) const BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
pub(crate) const PROD_BASE_URL: &str = "https://cloudcode-pa.googleapis.com";
pub(crate) const AICODE_BASE_URL: &str = "https://aicode.googleapis.com";
pub(crate) const ULTRA_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// 个人与企业版共享 ACP 能力，许可证、授权范围与上游服务按通道独立绑定。
fn cli_channel(business: bool, capabilities: BTreeSet<Capability>) -> ChannelDescriptor {
    let (id, name, description, instructions, base) = if business {
        (
            BUSINESS_CHANNEL,
            messages::channel_business(),
            messages::channel_business_description(),
            messages::business_authorization_description(),
            business::BASE_URL,
        )
    } else {
        (
            CHANNEL,
            messages::channel_oauth(),
            messages::channel_description(),
            messages::authorization_description(),
            BASE_URL,
        )
    };
    ChannelDescriptor {
        id: id.into(),
        catalog_id: None,
        name,
        description: Some(description),
        auth: Some(AuthDescriptor {
            flow: AuthFlow::AuthorizationCode,
            callback: None,
            manual_input: Some(AuthManualInput {
                input_type: AuthManualInputType::Text,
                label: if business {
                    messages::business_authorization_code()
                } else {
                    messages::authorization_code()
                },
                description: Some(instructions),
                secret: true,
            }),
            supports_refresh_token: true,
        }),
        protocol: Some("google-gemini".into()),
        protocols: Vec::new(),
        static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string(),
        )),
        default_base_url: Some(base.into()),
        default_models_source: None,
        consumes_catalog_models: false,
        capabilities,
        client_header_names: BTreeSet::new(),
        model_capabilities: BTreeSet::new(),
    }
}

/// 声明本插件的通道、能力、固定网络范围与配置表单。
pub fn descriptor() -> VendorDescriptor {
    let oauth_capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::Search,
        Capability::MediaImage,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
        Capability::ConfigValidation,
    ]);
    let ultra_capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
        Capability::ConfigValidation,
    ]);
    let capabilities: BTreeSet<Capability> = oauth_capabilities
        .union(&ultra_capabilities)
        .copied()
        .collect();
    VendorDescriptor {
        supports_tool_feedback: true,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![
            serde_json::from_str(include_str!("../egress-shape.json"))
                .expect("valid Antigravity egress shape"),
            serde_json::from_str(include_str!("../egress-shape-opencode.json"))
                .expect("valid OpenCode Google AI Ultra egress shape"),
        ],
        vendor_id: VENDOR_ID.into(),
        version: semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("valid package version"),
        display_name: "Antigravity".into(),
        description: Some("Antigravity CLI personal and Business models, Google AI Ultra (OpenCode) Interactions, grounded web search, native image generation, and account quota monitoring.".into()),
        icon_svg: None,
        authors: vec!["Stravia".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            image_reference_limits: Default::default(),
            default_image_reference_limit: Some(media_generation::IMAGE_REFERENCE_LIMIT),
            supports_transparent_image_background: false,
            catalog_id: None,
            icon_svg: Some(include_str!("assets/antigravity.svg").into()),
            display_name: "Antigravity".into(),
            description: Some("Third-party OAuth access may violate Google's terms and lead to account suspension.".into()),
            channels: vec![
                cli_channel(false, oauth_capabilities.clone()),
                cli_channel(true, oauth_capabilities),
                ChannelDescriptor {
                    id: GOOGLE_AI_ULTRA_CHANNEL.into(),
                    catalog_id: Some("google".into()),
                    name: messages::channel_google_ai_ultra(),
                    description: Some(messages::channel_google_ai_ultra_description()),
                    auth: Some(AuthDescriptor {
                        flow: AuthFlow::AuthorizationCode,
                        callback: Some(AuthCallback {
                            bind_host: "127.0.0.1".into(),
                            redirect_host: "127.0.0.1".into(),
                            path: "/oauth2callback".into(),
                            port: AuthCallbackPort::Dynamic,
                            manual_redirect_uri: Some(
                                "http://127.0.0.1:41923/oauth2callback".into(),
                            ),
                            cancel_path: None,
                        }),
                        manual_input: Some(AuthManualInput {
                            input_type: AuthManualInputType::CallbackUrl,
                            label: messages::ultra_callback_url(),
                            description: Some(messages::ultra_callback_url_description()),
                            secret: true,
                        }),
                        supports_refresh_token: true,
                    }),
                    protocol: Some(GOOGLE_INTERACTIONS_PROTOCOL.into()),
                    protocols: Vec::new(),
                    static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
                        GOOGLE_INTERACTIONS_STATIC_PROTOCOL.into(),
                    )),
                    default_base_url: Some(ULTRA_BASE_URL.into()),
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: ultra_capabilities,
                    client_header_names: BTreeSet::new(),
                    model_capabilities: BTreeSet::new(),
                },
            ],
            capabilities,
            website: Some("https://antigravity.google".into()),
            implementation: None,
            config_groups: vec![
                ConfigGroup {
                    id: ACP_PROMPT_GROUP.into(),
                    label: messages::acp_prompt_group(),
                    generator: Some(ConfigGroupGenerator {
                        label: messages::acp_prompt_generator_label(),
                        description: Some(messages::acp_prompt_generator_description()),
                        prompt: acp::CONFIG_GENERATOR_PROMPT.into(),
                        placeholders: Vec::new(),
                        ignore_ui_locale: true,
                        style_hints: acp_config::STYLE_HINTS
                            .into_iter()
                            .map(str::to_owned)
                            .collect(),
                    }),
                },
                ConfigGroup {
                    id: OPENCODE_PROMPT_GROUP.into(),
                    label: messages::opencode_prompt_group(),
                    generator: Some(ConfigGroupGenerator {
                        label: messages::opencode_prompt_generator_label(),
                        description: Some(messages::opencode_prompt_generator_description()),
                        prompt: opencode_prompt::CONFIG_GENERATOR_PROMPT.into(),
                        placeholders: Vec::new(),
                        ignore_ui_locale: true,
                        style_hints: acp_config::STYLE_HINTS
                            .into_iter()
                            .map(str::to_owned)
                            .collect(),
                    }),
                },
            ],
            // `api_backend` 暂不暴露到管理端 config_fields：当前上游 `enable-inference-traffic-migration`
            // 尚未放量，默认固定走 CCPA；AICode 双栈实现保留在 `aicode.rs`，后续需要时再开放或切换。
            config_fields: vec![
                ConfigField {
                    key: SYSTEM_PROMPT_PREFIX_OPTION.into(),
                    label: messages::system_prompt_prefix(),
                    description: Some(messages::system_prompt_prefix_description()),
                    kind: ConfigFieldKind::Bool,
                    required: false,
                    default_json: Some(serde_json::Value::Bool(true)),
                    group: None,
                    secret: false,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: FieldCondition::PROTOCOL_CONTEXT.into(),
                        equals: serde_json::Value::String("google-gemini".into()),
                    }),
                },
                ConfigField {
                    key: ACP_WORKSPACE_DIR_OPTION.into(),
                    label: messages::acp_workspace_dir(),
                    description: Some(messages::acp_workspace_dir_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: Some(ACP_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(256),
                    pattern: Some("^/[^\\r\\n\\x00]+$".into()),
                    visible_when: Some(FieldCondition {
                        field: SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: ACP_APP_DATA_DIR_OPTION.into(),
                    label: messages::acp_app_data_dir(),
                    description: Some(messages::acp_app_data_dir_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: Some(ACP_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(256),
                    pattern: Some("^/[^\\r\\n\\x00]+$".into()),
                    visible_when: Some(FieldCondition {
                        field: SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: ACP_APPEND_PROMPT_OPTION.into(),
                    label: messages::acp_append_prompt(),
                    description: Some(messages::acp_append_prompt_description()),
                    kind: ConfigFieldKind::String { multiline: true },
                    required: false,
                    default_json: None,
                    group: Some(ACP_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(4000),
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: ACP_SYSTEM_PROMPT_ACK_OPTION.into(),
                    label: messages::acp_system_prompt_ack(),
                    description: Some(messages::acp_system_prompt_ack_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: Some(ACP_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(500),
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                    label: messages::opencode_system_prompt_prefix(),
                    description: Some(messages::opencode_system_prompt_prefix_description()),
                    kind: ConfigFieldKind::Bool,
                    required: false,
                    default_json: Some(serde_json::Value::Bool(true)),
                    group: None,
                    secret: false,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: FieldCondition::PROTOCOL_CONTEXT.into(),
                        equals: serde_json::Value::String(GOOGLE_INTERACTIONS_PROTOCOL.into()),
                    }),
                },
                ConfigField {
                    key: OPENCODE_WORKSPACE_DIR_OPTION.into(),
                    label: messages::opencode_workspace_dir(),
                    description: Some(messages::opencode_workspace_dir_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: Some(OPENCODE_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(256),
                    pattern: Some("^/[^\\r\\n\\x00]+$".into()),
                    visible_when: Some(FieldCondition {
                        field: OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: OPENCODE_MCP_SERVER_OPTION.into(),
                    label: messages::opencode_mcp_server(),
                    description: Some(messages::opencode_mcp_server_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: Some(serde_json::Value::String("client".into())),
                    group: Some(OPENCODE_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(24),
                    pattern: Some("^[A-Za-z][A-Za-z0-9_-]{0,23}$".into()),
                    visible_when: Some(FieldCondition {
                        field: OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: OPENCODE_APPEND_PROMPT_OPTION.into(),
                    label: messages::opencode_append_prompt(),
                    description: Some(messages::opencode_append_prompt_description()),
                    kind: ConfigFieldKind::String { multiline: true },
                    required: false,
                    default_json: None,
                    group: Some(OPENCODE_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(4000),
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
                ConfigField {
                    key: OPENCODE_SYSTEM_PROMPT_ACK_OPTION.into(),
                    label: messages::opencode_system_prompt_ack(),
                    description: Some(messages::opencode_system_prompt_ack_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: Some(OPENCODE_PROMPT_GROUP.into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(500),
                    pattern: None,
                    visible_when: Some(FieldCondition {
                        field: OPENCODE_SYSTEM_PROMPT_PREFIX_OPTION.into(),
                        equals: serde_json::Value::Bool(true),
                    }),
                },
            ],
            network: NetworkDeclaration {
                base_url_field: None,
                extra_origins: [
                    "oauth2.googleapis.com",
                    "aicode.googleapis.com",
                    business::HOST,
                    "generativelanguage.googleapis.com",
                    "www.googleapis.com",
                    search::GROUNDING_HOST,
                ]
                .into_iter()
                .map(|host| OriginDeclaration {
                    scheme: "https".into(),
                    host: host.into(),
                    port: None,
                })
                .chain(business::regional_origins())
                .collect(),
                field_origins: Vec::new(),
            },
            data_compat: DataCompatibility::default(),
        }],
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Oauth,
    GoogleAiUltra,
}

fn require_route(channel: &str, provider: &ProviderSnapshot) -> Result<Route, PluginError> {
    if provider.provider_id != VENDOR_ID || provider.channel != channel {
        return Err(common::plugin_error(
            ErrorKind::Unsupported,
            "Antigravity requires a supported channel",
        ));
    }
    match channel {
        BUSINESS_CHANNEL if provider.base_url.trim_end_matches('/') != business::BASE_URL => {
            Err(common::plugin_error(
                ErrorKind::Invalid,
                "Antigravity Business requires https://businessaicode.googleapis.com; the license determines the region",
            ))
        }
        CHANNEL | BUSINESS_CHANNEL => Ok(Route::Oauth),
        GOOGLE_AI_ULTRA_CHANNEL => Ok(Route::GoogleAiUltra),
        _ => Err(common::plugin_error(
            ErrorKind::Unsupported,
            "Antigravity requires its OAuth, Business, or Google AI Ultra channel",
        )),
    }
}

pub fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    _request: &AiRequest,
) -> Result<String, PluginError> {
    let route = require_route(channel, provider)?;
    if operation != Operation::Infer {
        return Err(common::unsupported(operation.as_str(), VENDOR_ID, channel));
    }
    match route {
        Route::Oauth => Ok(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string()),
        Route::GoogleAiUltra => Ok(GOOGLE_INTERACTIONS_STATIC_PROTOCOL.to_string()),
    }
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    match require_route(channel, &provider)? {
        Route::Oauth => connection::execute(host, &provider),
        Route::GoogleAiUltra => ultra_catalog::check_connection(host, &provider),
    }
}

pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    let route = require_route(channel, input.provider())?;
    if input.operation() != operation {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "operation input does not match operation",
        ));
    }
    match (route, input) {
        (
            _,
            OperationInput::ConfigValidation {
                provider: _,
                request,
            },
        ) => {
            let response = match &request.mode {
                ConfigValidationMode::GeneratedGroup { group_id }
                | ConfigValidationMode::FallbackGroup { group_id }
                    if group_id == OPENCODE_PROMPT_GROUP =>
                {
                    opencode_config::validate_config(&request)
                }
                ConfigValidationMode::GeneratedGroup { group_id }
                | ConfigValidationMode::FallbackGroup { group_id }
                    if group_id == ACP_PROMPT_GROUP =>
                {
                    acp_config::validate_config(&request)
                }
                _ => match route {
                    Route::Oauth => acp_config::validate_config(&request),
                    Route::GoogleAiUltra => opencode_config::validate_config(&request),
                },
            };
            Ok(OperationOutput::ConfigValidation(response))
        }
        (Route::Oauth, OperationInput::Infer { provider, request }) => {
            wire::infer(host, provider, request)
                .map(Box::new)
                .map(OperationOutput::Infer)
        }
        (Route::Oauth, OperationInput::Search { provider, request }) => {
            search::execute(host, &provider, request).map(OperationOutput::Search)
        }
        (Route::Oauth, OperationInput::MediaImage { provider, request }) => {
            media_generation::generate(host, &provider, request).map(OperationOutput::MediaImage)
        }
        (Route::Oauth, OperationInput::Auth { provider, request }) => {
            auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        (
            Route::Oauth,
            OperationInput::Discover {
                provider,
                request: _,
            },
        ) => catalog::execute(host, &provider).map(OperationOutput::Discover),
        (
            Route::Oauth,
            OperationInput::Allowance {
                provider,
                request: _,
            },
        ) => allowance::execute(host, &provider).map(OperationOutput::Allowance),

        (Route::GoogleAiUltra, OperationInput::Infer { provider, request }) => {
            ultra_wire::infer(host, provider, request)
                .map(Box::new)
                .map(OperationOutput::Infer)
        }
        (Route::GoogleAiUltra, OperationInput::Auth { provider, request }) => {
            ultra_auth::execute(host, &provider, request).map(OperationOutput::Auth)
        }
        (
            Route::GoogleAiUltra,
            OperationInput::Discover {
                provider,
                request: _,
            },
        ) => ultra_catalog::discover(host, &provider).map(OperationOutput::Discover),
        (
            Route::GoogleAiUltra,
            OperationInput::Allowance {
                provider,
                request: _,
            },
        ) => ultra_allowance::execute(host, &provider).map(OperationOutput::Allowance),
        _ => Err(common::unsupported(operation.as_str(), VENDOR_ID, channel)),
    }
}

#[cfg(target_arch = "wasm32")]
struct AntigravityVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for AntigravityVendor {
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
stravia_vendor_sdk::export_vendor!(AntigravityVendor);
