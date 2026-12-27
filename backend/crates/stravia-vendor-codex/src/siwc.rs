mod login;
mod models;
mod responses;
use super::*;

pub(super) const CHANNEL: &str = "siwc";
const RESOURCE: &str = "https://api.openai.com/v1";

pub(super) fn channel() -> ChannelDescriptor {
    ChannelDescriptor {
        id: CHANNEL.into(),
        catalog_id: None,
        name: messages::channel_siwc(),
        description: Some(messages::siwc_description()),
        auth: Some(AuthDescriptor {
            flow: AuthFlow::AuthorizationCode,
            callback: Some(AuthCallback {
                bind_host: "127.0.0.1".into(),
                redirect_host: "127.0.0.1".into(),
                path: "/auth/callback".into(),
                port: AuthCallbackPort::Dynamic,
                manual_redirect_uri: Some("http://127.0.0.1:1457/auth/callback".into()),
                cancel_path: None,
            }),
            manual_input: Some(AuthManualInput {
                input_type: AuthManualInputType::CallbackUrl,
                label: messages::callback_url(),
                description: Some(messages::callback_description()),
                secret: false,
            }),
            supports_refresh_token: false,
        }),
        protocol: Some("open-responses".into()),
        protocols: vec![],
        static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Fixed(
            OPEN_RESPONSES_2026_04_24.to_string(),
        )),
        default_base_url: Some(RESOURCE.into()),
        default_models_source: None,
        consumes_catalog_models: false,
        capabilities: BTreeSet::from([
            Capability::Infer,
            Capability::ModelDiscovery,
            Capability::AuthOauth,
            Capability::ConfigValidation,
        ]),
        client_header_names: BTreeSet::new(),
        inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
            [stravia_vendor_sdk::ChannelFeature::NativeCustomTool],
            stravia_vendor_sdk::CapabilitySupport::Unsupported,
        ),
        supports_native_agent_message: false,
        model_capabilities: BTreeSet::new(),
    }
}
fn valid(provider: &ProviderSnapshot, options: &BTreeMap<String, Value>) -> bool {
    provider.base_url == RESOURCE
        && !options.contains_key(FAST_MODE_OPTION)
        && !options.contains_key("websocket_url")
}
pub(super) fn execute(
    host: &GuestHost,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if let OperationInput::ConfigValidation { provider, request } = input {
        return Ok(OperationOutput::ConfigValidation(
            ConfigValidationResponse {
                issues: if valid(&provider, &request.options) {
                    vec![]
                } else {
                    vec![ValidationIssue {
                        field: None,
                        code: "invalid_configuration".into(),
                        message: messages::siwc_config(),
                    }]
                },
                proposed_base_url: None,
                normalized_options: None,
                fallback_options: None,
            },
        ));
    }
    let p = input.provider();
    if !valid(p, &p.options) {
        return Err(invalid("Invalid Sign in with ChatGPT configuration"));
    }
    match input {
        OperationInput::Auth { provider, request } => {
            login::execute(host, &provider, request.step).map(OperationOutput::Auth)
        }
        OperationInput::Discover { provider, request } => {
            models::discover(host, &provider, request).map(OperationOutput::Discover)
        }
        OperationInput::Infer { provider, request } => responses::infer(host, &provider, request),
        _ => Err(unsupported(
            "Operation unavailable for Sign in with ChatGPT",
        )),
    }
}

fn authorization(p: &ProviderSnapshot) -> Result<Fields, PluginError> {
    let mut headers = Fields::new();
    headers.append(
        "authorization",
        format!("Bearer {}", secret(p, "access_token")?).into_bytes(),
    );
    Ok(headers)
}

fn options() -> Result<stravia_vendor_sdk::net::Options, PluginError> {
    let mut options = stravia_vendor_sdk::net::Options::new();
    options
        .set(stravia_vendor_sdk::net::keys::HTTP_REDIRECT, "manual")
        .map_err(|e| invalid(e.to_string()))?;
    Ok(options)
}
