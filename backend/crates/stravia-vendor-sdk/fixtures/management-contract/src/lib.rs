mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;
use stravia_vendor_sdk::{
    AiResponse, AiStreamDelta, AllowanceAmount, AllowanceBilling, AllowanceBillingKind,
    AllowanceBillingPeriod, AllowanceBillingPrice, AllowanceItem, AllowanceRequest,
    AllowanceResetResult, AllowanceResets, AllowanceResponse, AuthCallback, AuthCallbackPort,
    AuthDescriptor, AuthFlow, AuthManualInput, AuthManualInputType, AuthResponse, AuthStep,
    CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField, ConfigFieldKind,
    ConfigGroup, ConnectionCheckResponse, ConnectionCheckVerification, DataCompatibility,
    DiscoverResponse, DiscoveredModel, ErrorKind, Fields, GuestHost, ModelAllowance,
    NetworkDeclaration, Operation, OperationInput, OperationOutput, Options, PluginError,
    ProviderDescriptor, ProviderSnapshot, Request, VendorDescriptor, VendorGuest, VendorKind,
    read_http_body,
};

struct ManagementContractVendor;

#[derive(Clone, Copy)]
enum Profile {
    V1,
    V2,
    V3,
    Other,
    CoreTest,
}

impl Profile {
    fn current() -> Self {
        match option_env!("STRAVIA_FIXTURE_PROFILE").unwrap_or("v1") {
            "v1" => Self::V1,
            "v2" => Self::V2,
            "v3" => Self::V3,
            "other" => Self::Other,
            "core-test" => Self::CoreTest,
            profile => panic!("unknown management fixture profile: {profile}"),
        }
    }

    fn vendor_id(self) -> &'static str {
        match self {
            Self::Other => "fixture.management.other",
            Self::CoreTest => "fixture.core-test",
            _ => "fixture.management",
        }
    }

    fn version(self) -> &'static str {
        match self {
            Self::V1 | Self::Other | Self::CoreTest => "1.0.0",
            Self::V2 => "2.0.0",
            Self::V3 => "3.0.0",
        }
    }

    fn data_format(self) -> u32 {
        match self {
            Self::V3 => 2,
            _ => 1,
        }
    }
}

#[derive(Debug, serde::Serialize, Deserialize)]
struct PendingAuthorization {
    state: String,
    redirect_uri: String,
}

#[derive(Debug, Deserialize)]
struct TokenWire {
    access_token: String,
    refresh_token: String,
    expires_at_unix_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ModelsWire {
    models: Vec<ModelWire>,
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelWire {
    id: String,
    display_name: String,
    family: Option<String>,
    selector: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AllowanceWire {
    remaining: Option<String>,
    resets_at: Option<i64>,
    second_remaining: Option<String>,
    model_remaining: Option<String>,
    resets: Option<AllowanceResets>,
    reset_result: Option<AllowanceResetResult>,
}

#[derive(Debug, Deserialize)]
struct ConnectionCheckWire {
    accepted: bool,
}

impl VendorGuest for ManagementContractVendor {
    fn descriptor() -> VendorDescriptor {
        let profile = Profile::current();
        if matches!(profile, Profile::CoreTest) {
            return core_test_descriptor();
        }
        let capabilities = BTreeSet::from([
            Capability::Infer,
            Capability::AuthOauth,
            Capability::ModelDiscovery,
            Capability::Allowance,
        ]);
        VendorDescriptor {
            vendor_id: profile.vendor_id().into(),
            version: semver::Version::parse(profile.version())
                .expect("management fixture version must be semver"),
            display_name: "Management Lifecycle Fixture".into(),
            icon_svg: None,
            description: Some(
                "Exercises OAuth, refresh, model discovery, allowance, and update fencing".into(),
            ),
            authors: vec!["Unverified management fixture author".into()],
            canonical_format_version: CANONICAL_FORMAT_VERSION,
            kind: VendorKind::Dedicated,
            supports_tool_feedback: false,
            native_custom_tool: false,
            forwards_responses_image_generation: None,
            egress_shapes: Vec::new(),
            providers: vec![ProviderDescriptor {
                provider_id: profile.vendor_id().into(),
                catalog_id: None,
                icon_svg: None,
                display_name: "Management Lifecycle Fixture".into(),
                description: None,
                channels: vec![ChannelDescriptor {
                    id: "default".into(),
                    catalog_id: None,
                    name: crate::messages::channel_default(),
                    description: None,
                    auth: Some(AuthDescriptor {
                        flow: AuthFlow::AuthorizationCode,
                        callback: Some(AuthCallback {
                            bind_host: "127.0.0.1".into(),
                            redirect_host: "127.0.0.1".into(),
                            path: "/callback".into(),
                            port: AuthCallbackPort::Dynamic,
                            manual_redirect_uri: Some("http://127.0.0.1:18765/callback".into()),
                            cancel_path: None,
                        }),
                        manual_input: Some(AuthManualInput {
                            input_type: AuthManualInputType::CallbackUrl,
                            label: crate::messages::authorization_callback(),
                            description: None,
                            secret: false,
                        }),
                        supports_refresh_token: false,
                    }),
                    protocol: Some("fixture-management".into()),
                    protocols: Vec::new(),
                    static_protocol: None,
                    default_base_url: None,
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: capabilities.clone(),
                    client_header_names: BTreeSet::new(),
                    supports_native_agent_message: false,
                    model_capabilities: BTreeSet::new(),
                    ..Default::default()
                }],
                capabilities,
                website: None,
                implementation: None,
                image_reference_limits: Default::default(),
                default_image_reference_limit: None,
                supports_transparent_image_background: false,
                config_groups: vec![ConfigGroup {
                    id: "connection".into(),
                    label: crate::messages::connection(),
                    generator: None,
                }],
                config_fields: vec![ConfigField {
                    key: "workspace".into(),
                    label: crate::messages::workspace(),
                    description: Some(crate::messages::workspace_description()),
                    kind: ConfigFieldKind::String { multiline: false },
                    required: true,
                    default_json: None,
                    group: Some("connection".into()),
                    secret: false,
                    min: None,
                    max: None,
                    max_length: Some(128),
                    pattern: None,
                    visible_when: None,
                }],
                network: NetworkDeclaration {
                    base_url_field: None,
                    extra_origins: Vec::new(),
                    field_origins: Vec::new(),
                },
                data_compat: DataCompatibility {
                    config_fields_format: profile.data_format(),
                    private_state_format: profile.data_format(),
                    credentials_format: profile.data_format(),
                    model_metadata_format: profile.data_format(),
                },
            }],
        }
    }

    fn check_connection(
        host: &GuestHost,
        _channel: &str,
        provider: ProviderSnapshot,
    ) -> Result<ConnectionCheckResponse, PluginError> {
        require_connection(&provider)?;
        if provider
            .credentials
            .get("access_token")
            .and_then(Value::as_str)
            == Some("fixture-static-check")
        {
            return Ok(ConnectionCheckResponse {
                verified: ConnectionCheckVerification::EndpointAndCredentials,
            });
        }
        let wire: ConnectionCheckWire = post_json(
            host,
            &provider,
            "connection_check",
            "/check",
            serde_json::json!({}),
            true,
        )
        .map_err(|failure| {
            if matches!(failure.kind, ErrorKind::Invalid) {
                error(
                    ErrorKind::InvalidResponse,
                    "invalid connection check response",
                )
            } else {
                failure
            }
        })?;
        if !wire.accepted {
            return Err(error(
                ErrorKind::Auth,
                "connection check credentials were rejected",
            ));
        }
        Ok(ConnectionCheckResponse {
            verified: ConnectionCheckVerification::EndpointAndCredentials,
        })
    }

    fn execute(
        host: &GuestHost,
        operation: Operation,
        _channel: &str,
        input: OperationInput,
    ) -> Result<OperationOutput, PluginError> {
        match (operation, input) {
            (Operation::Auth, OperationInput::Auth { provider, request }) => {
                auth(host, &provider, request.step).map(OperationOutput::Auth)
            }
            (Operation::Discover, OperationInput::Discover { provider, request }) => {
                discover(host, &provider, request.cursor).map(OperationOutput::Discover)
            }
            (Operation::Allowance, OperationInput::Allowance { provider, request }) => {
                allowance(host, &provider, request).map(OperationOutput::Allowance)
            }
            (Operation::Infer, OperationInput::Infer { provider, request }) => {
                infer(host, &provider, &request)
            }
            (kind, input) if kind == input.operation() => Err(error(
                ErrorKind::Unsupported,
                format!("management fixture does not implement {}", kind.as_str()),
            )),
            _ => Err(error(
                ErrorKind::Invalid,
                "management fixture operation/input mismatch",
            )),
        }
    }
}

fn auth(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    step: AuthStep,
) -> Result<AuthResponse, PluginError> {
    match step {
        AuthStep::Start {
            redirect_uri,
            state,
        } => {
            if state.trim().is_empty() || redirect_uri.trim().is_empty() {
                return Err(error(
                    ErrorKind::Invalid,
                    "OAuth state and redirect URI are required",
                ));
            }
            host.write_private_state(
                &serde_json::to_vec(&PendingAuthorization {
                    state: state.clone(),
                    redirect_uri: redirect_uri.clone(),
                })
                .map_err(invalid)?,
            )?;
            Ok(AuthResponse::Authorization {
                url: format!(
                    "{}/authorize?state={}&redirect_uri={}",
                    provider.base_url.trim_end_matches('/'),
                    state,
                    if matches!(Profile::current(), Profile::CoreTest) {
                        percent_encode_uri(&redirect_uri)
                    } else {
                        redirect_uri
                    }
                ),
                user_code: None,
                verification_uri: Some(format!(
                    "{}/authorize",
                    provider.base_url.trim_end_matches('/')
                )),
                interval_seconds: None,
                state: None,
            })
        }
        AuthStep::Exchange { callback_url } => {
            let pending: PendingAuthorization = serde_json::from_slice(
                &host
                    .read_private_state()?
                    .ok_or_else(|| error(ErrorKind::Invalid, "missing pending OAuth state"))?,
            )
            .map_err(invalid)?;
            if !callback_url.contains(&format!("state={}", pending.state)) {
                return Err(error(ErrorKind::Invalid, "OAuth callback state mismatch"));
            }
            let wire: TokenWire = post_json(
                host,
                provider,
                "oauth_exchange",
                "/oauth/exchange",
                serde_json::json!({
                    "callback_url": callback_url,
                    "redirect_uri": pending.redirect_uri,
                }),
                false,
            )?;
            host.write_private_state(b"exchange-complete")?;
            Ok(credentials(wire))
        }
        AuthStep::Refresh => {
            let refresh_token = credential(provider, "refresh_token")?;
            let wire: TokenWire = post_json(
                host,
                provider,
                "oauth_refresh",
                "/oauth/refresh",
                serde_json::json!({ "refresh_token": refresh_token }),
                true,
            )?;
            advance_state(host)?;
            Ok(credentials(wire))
        }
        AuthStep::ManualInput { value } if matches!(Profile::current(), Profile::CoreTest) => {
            if !value.contains("code=") {
                return Err(error(
                    ErrorKind::Invalid,
                    "manual authorization input must include an authorization code",
                ));
            }
            Ok(credentials(TokenWire {
                access_token: "fixture-manual-access".into(),
                refresh_token: "fixture-manual-refresh".into(),
                expires_at_unix_ms: Some(4_070_908_800_000),
            }))
        }
        AuthStep::ManualInput { .. }
        | AuthStep::RefreshToken { .. }
        | AuthStep::Poll
        | AuthStep::Revoke => Err(error(
            ErrorKind::Unsupported,
            "management fixture only supports authorization-code completion and refresh",
        )),
    }
}

fn credentials(wire: TokenWire) -> AuthResponse {
    AuthResponse::Credentials {
        values: BTreeMap::from([
            ("access_token".into(), Value::String(wire.access_token)),
            ("refresh_token".into(), Value::String(wire.refresh_token)),
            ("subject_id".into(), Value::String("fixture-account".into())),
        ]),
        expires_at_unix_ms: wire.expires_at_unix_ms,
    }
}

fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    cursor: Option<String>,
) -> Result<DiscoverResponse, PluginError> {
    require_connection(provider)?;
    let wire: ModelsWire = post_json(
        host,
        provider,
        "model_discovery",
        "/models",
        serde_json::json!({ "cursor": cursor }),
        true,
    )?;
    let version = Profile::current().version();
    let ModelsWire {
        models,
        next_cursor,
    } = wire;
    let models = models
        .into_iter()
        .map(|model| DiscoveredModel {
            id: model.id,
            display_name: model.display_name,
            family: model.family,
            selector: model.selector,
            capabilities: vec!["infer".into(), "tools".into()],
            metadata: BTreeMap::from([
                (
                    "modalities".into(),
                    serde_json::json!({ "input": ["text"], "output": ["text"] }),
                ),
                (
                    "provider".into(),
                    serde_json::json!({ "fixture_version": version }),
                ),
                ("fixture_version".into(), Value::String(version.into())),
            ]),
        })
        .collect();
    advance_state(host)?;
    Ok(DiscoverResponse {
        models,
        next_cursor,
    })
}

fn allowance(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    require_connection(provider)?;
    let (path, body) = match request.reset {
        Some(reset) => ("/reset", serde_json::to_value(reset).map_err(invalid)?),
        None => ("/allowance", serde_json::json!({})),
    };
    let wire: AllowanceWire = post_json(host, provider, "allowance", path, body, true)?;
    advance_state(host)?;
    let mut allowances = Vec::new();
    for (key, remaining) in [
        ("requests", wire.remaining),
        ("credits", wire.second_remaining),
    ] {
        let Some(remaining) = remaining else { continue };
        allowances.push(AllowanceItem {
            key: key.into(),
            label: key.into(),
            kind: "request_allowance".into(),
            used: None,
            remaining: Some(AllowanceAmount {
                value: remaining,
                unit: "requests".into(),
                currency: None,
            }),
            limit: Some(AllowanceAmount {
                value: "100".into(),
                unit: "requests".into(),
                currency: None,
            }),
            used_percent: None,
            window_seconds: Some(3600),
            upstream_allowed: None,
            resets_at_unix_ms: wire.resets_at,
            condition: None,
        });
    }
    let models = wire
        .model_remaining
        .map(|remaining| ModelAllowance {
            model: "management-model".into(),
            allowances: vec![AllowanceItem {
                key: "model-requests".into(),
                label: "Model requests".into(),
                kind: "request_allowance".into(),
                used: None,
                remaining: Some(AllowanceAmount {
                    value: remaining,
                    unit: "requests".into(),
                    currency: None,
                }),
                limit: None,
                used_percent: None,
                window_seconds: None,
                upstream_allowed: None,
                resets_at_unix_ms: None,
                condition: None,
            }],
        })
        .into_iter()
        .collect();
    Ok(AllowanceResponse {
        resets: wire.resets,
        reset_result: wire.reset_result,
        allowances,
        models,
        plan_label: Some(format!("fixture-{}", Profile::current().version())),
        account_label: Some(format!("  account-{}  ", Profile::current().version())),
        // 带空白与小写币种，核心层须规范化后再暴露。
        billing: Some(AllowanceBilling {
            kind: AllowanceBillingKind::Subscription,
            period: Some(AllowanceBillingPeriod::Month),
            price: Some(AllowanceBillingPrice {
                amount: " 20.00 ".into(),
                currency: "usd".into(),
            }),
        }),
        verification: None,
    })
}

fn infer(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: &stravia_vendor_sdk::AiRequest,
) -> Result<OperationOutput, PluginError> {
    require_connection(provider)?;
    let metadata = provider
        .model_metadata
        .as_ref()
        .ok_or_else(|| error(ErrorKind::Invalid, "discovered model metadata is required"))?;
    if !metadata.extensions.contains_key("fixture_version") {
        return Err(error(
            ErrorKind::Invalid,
            "discovered model metadata must be restored before inference",
        ));
    }
    host.emit_started()?;
    let response: AiResponse = post_json(host, provider, "infer", "/infer", request, true)?;
    if request.stream.enabled {
        for text in response.output_texts() {
            host.emit_delta(&AiStreamDelta::TextDelta(text.to_owned()))?;
        }
    }
    advance_state(host)?;
    host.emit_completed(&response)?;
    Ok(OperationOutput::Infer(Box::new(response)))
}

fn post_json<T: serde::Serialize, R: serde::de::DeserializeOwned>(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    operation: &str,
    path: &str,
    body: T,
    authenticated: bool,
) -> Result<R, PluginError> {
    let state_before = state_label(host)?;
    let mut headers: Vec<(String, String)> = vec![
        ("accept".into(), "application/json".into()),
        ("accept-encoding".into(), "identity".into()),
        ("user-agent".into(), "stravia-management-fixture".into()),
        ("content-type".into(), "application/json".into()),
        (
            "x-management-version".into(),
            Profile::current().version().into(),
        ),
        (
            "x-management-vendor".into(),
            Profile::current().vendor_id().into(),
        ),
        ("x-management-operation".into(), operation.into()),
        ("x-state-before".into(), state_before),
        (
            "x-workspace".into(),
            provider
                .options
                .get("workspace")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        ),
    ];
    if authenticated {
        headers.push((
            "authorization".into(),
            format!("Bearer {}", credential(provider, "access_token")?),
        ));
    }
    let mut fields = Fields::new();
    for (name, value) in headers {
        fields.append(name, String::into_bytes(value));
    }
    let mut options = Options::new();
    options.shape("default").map_err(invalid)?;
    let response = host.http_start(
        Request {
            method: "POST".into(),
            url: format!("{}{}", provider.base_url.trim_end_matches('/'), path),
            headers: fields,
            body: serde_json::to_vec(&body).map_err(invalid)?,
        },
        &options,
    )?;
    let status = response.status()?;
    let bytes = read_http_body(&response, 1024 * 1024)?;
    if !(200..300).contains(&status) {
        return Err(PluginError {
            kind: ErrorKind::upstream_unknown(),
            message: format!("management fixture upstream returned HTTP {status}"),
            upstream_status: Some(status),
        });
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}

fn require_connection(provider: &ProviderSnapshot) -> Result<(), PluginError> {
    let workspace = provider
        .options
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| error(ErrorKind::Invalid, "workspace configuration is required"))?;
    if workspace.len() > 128 {
        return Err(error(
            ErrorKind::Invalid,
            "workspace configuration is too long",
        ));
    }
    credential(provider, "access_token")?;
    Ok(())
}

fn credential<'a>(provider: &'a ProviderSnapshot, key: &str) -> Result<&'a str, PluginError> {
    provider
        .credentials
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| error(ErrorKind::Auth, format!("missing {key}")))
}

fn state_label(host: &GuestHost) -> Result<String, PluginError> {
    Ok(match host.read_private_state()? {
        None => "empty".into(),
        Some(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|value| value.to_string())
            .unwrap_or_else(|| "present".into()),
    })
}

fn advance_state(host: &GuestHost) -> Result<(), PluginError> {
    let next = host
        .read_private_state()?
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    host.write_private_state(next.to_string().as_bytes())
}

fn invalid(error: impl std::fmt::Display) -> PluginError {
    PluginError {
        kind: ErrorKind::Invalid,
        message: format!("management fixture payload error: {error}"),
        upstream_status: None,
    }
}

fn error(kind: ErrorKind, message: impl Into<String>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status: None,
    }
}

fn core_test_descriptor() -> VendorDescriptor {
    let default_caps = BTreeSet::from([Capability::Infer]);
    let oauth_caps = BTreeSet::from([Capability::Infer, Capability::AuthOauth]);
    let union_caps = BTreeSet::from([Capability::Infer, Capability::AuthOauth]);
    let text = |en: &'static str| stravia_vendor_sdk::LocalizedText::from_static(&[("en-US", en)]);
    VendorDescriptor {
        vendor_id: "fixture.core-test".into(),
        version: semver::Version::new(1, 0, 0),
        display_name: "Core Test Fixture".into(),
        description: Some("Synthetic fixture exercising OAuth sessions and vendor options".into()),
        icon_svg: None,
        authors: vec!["Stravia test fixture".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        supports_tool_feedback: false,
        native_custom_tool: false,
        forwards_responses_image_generation: None,
        egress_shapes: Vec::new(),
        providers: vec![ProviderDescriptor {
            provider_id: "fixture.core-test".into(),
            catalog_id: None,
            icon_svg: None,
            display_name: "Core Test Fixture".into(),
            description: None,
            channels: vec![
                ChannelDescriptor {
                    id: "default".into(),
                    catalog_id: None,
                    name: crate::messages::channel_default(),
                    description: None,
                    auth: None,
                    protocol: Some("fixture-core-test".into()),
                    protocols: Vec::new(),
                    static_protocol: None,
                    default_base_url: Some("https://fixture.example/api".into()),
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: default_caps,
                    supports_native_agent_message: false,
                    client_header_names: BTreeSet::new(),
                    model_capabilities: BTreeSet::new(),
                    ..Default::default()
                },
                ChannelDescriptor {
                    id: "oauth".into(),
                    catalog_id: None,
                    name: text("OAuth"),
                    description: None,
                    auth: Some(AuthDescriptor {
                        flow: AuthFlow::AuthorizationCode,
                        callback: Some(AuthCallback {
                            bind_host: "127.0.0.1".into(),
                            redirect_host: "localhost".into(),
                            path: "/auth/callback".into(),
                            port: AuthCallbackPort::Fixed {
                                primary: 1457,
                                fallback: None,
                            },
                            manual_redirect_uri: Some("http://localhost:1457/auth/callback".into()),
                            cancel_path: None,
                        }),
                        manual_input: Some(AuthManualInput {
                            input_type: AuthManualInputType::CallbackUrl,
                            label: crate::messages::authorization_callback(),
                            description: None,
                            secret: false,
                        }),
                        supports_refresh_token: true,
                    }),
                    protocol: Some("fixture-core-test".into()),
                    protocols: Vec::new(),
                    static_protocol: None,
                    default_base_url: Some("https://fixture.example/oauth".into()),
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: oauth_caps.clone(),
                    supports_native_agent_message: false,
                    client_header_names: BTreeSet::new(),
                    model_capabilities: BTreeSet::new(),
                    ..Default::default()
                },
                ChannelDescriptor {
                    id: "oauth-manual".into(),
                    catalog_id: None,
                    name: text("OAuth Manual"),
                    description: None,
                    auth: Some(AuthDescriptor {
                        flow: AuthFlow::AuthorizationCode,
                        callback: Some(AuthCallback {
                            bind_host: "127.0.0.1".into(),
                            redirect_host: "localhost".into(),
                            path: "/auth/callback".into(),
                            port: AuthCallbackPort::Fixed {
                                primary: 1457,
                                fallback: None,
                            },
                            manual_redirect_uri: Some("http://localhost:1457/auth/callback".into()),
                            cancel_path: None,
                        }),
                        manual_input: Some(AuthManualInput {
                            input_type: AuthManualInputType::Text,
                            label: crate::messages::authorization_callback(),
                            description: None,
                            secret: false,
                        }),
                        supports_refresh_token: true,
                    }),
                    protocol: Some("fixture-core-test".into()),
                    protocols: Vec::new(),
                    static_protocol: None,
                    default_base_url: Some("https://fixture.example/oauth".into()),
                    default_models_source: None,
                    consumes_catalog_models: false,
                    capabilities: oauth_caps,
                    supports_native_agent_message: false,
                    client_header_names: BTreeSet::new(),
                    model_capabilities: BTreeSet::new(),
                    ..Default::default()
                },
            ],
            capabilities: union_caps,
            website: None,
            implementation: None,
            image_reference_limits: Default::default(),
            default_image_reference_limit: None,
            supports_transparent_image_background: false,
            config_groups: Vec::new(),
            config_fields: vec![
                ConfigField {
                    key: "apiKey".into(),
                    label: text("API Key"),
                    description: None,
                    kind: ConfigFieldKind::String { multiline: false },
                    required: false,
                    default_json: None,
                    group: None,
                    secret: true,
                    min: None,
                    max: None,
                    max_length: Some(8192),
                    pattern: None,
                    visible_when: None,
                },
                ConfigField {
                    key: "zdr".into(),
                    label: text("Zero Data Retention"),
                    description: None,
                    kind: ConfigFieldKind::Bool,
                    required: false,
                    default_json: Some(Value::Bool(true)),
                    group: None,
                    secret: false,
                    min: None,
                    max: None,
                    max_length: None,
                    pattern: None,
                    visible_when: None,
                },
            ],
            network: NetworkDeclaration::default(),
            data_compat: DataCompatibility::default(),
        }],
    }
}

fn percent_encode_uri(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

stravia_vendor_sdk::export_vendor!(ManagementContractVendor);
