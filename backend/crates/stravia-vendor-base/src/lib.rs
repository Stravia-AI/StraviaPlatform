mod alibaba;
mod allowance;
mod anthropic;
mod catalog;
mod cloud;
mod codec;
mod connection_check;
mod deepseek;
mod generic;
mod image_models;
mod metadata;
mod minimax;
mod parameters;
mod volcengine;
mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}
mod openai;

use stravia_protocol_contract::protocol::ir::{AiErrorKind, AiRequest, AiStreamDelta};
use stravia_vendor_common::{EncodedRequest, common};
#[cfg(test)]
use stravia_vendor_sdk::DefaultModelsSource;
#[cfg(target_arch = "wasm32")]
use stravia_vendor_sdk::VendorGuest;
use stravia_vendor_sdk::{
    Capability, CatalogSyncOutcome, CatalogSyncRequest, ErrorKind, GuestHost, Operation,
    OperationInput, OperationOutput, PluginError, ProviderDescriptor, ProviderSnapshot,
    VendorDescriptor, VendorKind,
};

fn fields(headers: Vec<(String, String)>) -> stravia_vendor_sdk::net::Fields {
    let mut fields = stravia_vendor_sdk::net::Fields::new();
    for (name, value) in headers {
        fields.append(name, value.into_bytes());
    }
    fields
}

fn net_options() -> stravia_vendor_sdk::net::Options {
    let mut options = stravia_vendor_sdk::net::Options::new();
    options.shape("default").expect("default shape is valid");
    options
}

/// OpenCode Console / Go 要求客户端使用自有名称与版本标识自身，而非通用 SDK/HTTP 库名。
/// https://opencode.ai/docs/console/go#where-can-i-use-it
pub(crate) const OPENCODE_USER_AGENT: &str = concat!("Stravia/", env!("CARGO_PKG_VERSION"));

/// Profiles statically owned by this vendor — not catalog entries. `custom`
/// is the merged profile covering every selectable egress protocol.
pub(crate) const INTERNAL_PROVIDER_IDS: &[&str] =
    &["custom", "gateway", "ollama", "openai-compatible"];

fn provider_descriptor(provider_id: &str) -> Option<ProviderDescriptor> {
    let mut descriptor = match provider_id {
        "openai" => openai::descriptor(provider_id),
        "anthropic" => anthropic::descriptor(provider_id),
        "azure"
        | "amazon-bedrock"
        | "google-vertex"
        | "google-vertex-anthropic"
        | "sap-ai-core"
        | "gitlab"
        | "watsonx" => cloud::descriptor(provider_id),
        _ => metadata::descriptor(provider_id),
    }?;
    minimax::configure_descriptor(&mut descriptor);
    volcengine::configure_descriptor(&mut descriptor);
    alibaba::configure_descriptor(&mut descriptor);
    deepseek::configure_descriptor(&mut descriptor);
    Some(add_allowance_capabilities(descriptor))
}

/// The npm implementation a connection's profile claims. Runtime-registered
/// profiles carry it in the host-injected `vendor_profile`; bundled profiles
/// fall back to the embedded catalog list.
fn catalog_implementation(provider: &ProviderSnapshot) -> Option<String> {
    runtime_profile(provider)
        .and_then(|profile| profile.implementation)
        .or_else(|| {
            metadata::bundled_catalog_profile(&provider.provider_id)
                .map(|profile| profile.npm.to_owned())
        })
}

/// Host-injected effective Provider Profile for runtime-registered catalog
/// entries that have no static descriptor slot.
fn runtime_profile(provider: &ProviderSnapshot) -> Option<ProviderDescriptor> {
    provider
        .operation_metadata
        .get("vendor_profile")
        .and_then(|value| serde_json::from_value::<ProviderDescriptor>(value.clone()).ok())
        .filter(|profile| profile.provider_id == provider.provider_id)
}

fn is_static_profile(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "openai"
            | "anthropic"
            | "azure"
            | "amazon-bedrock"
            | "google-vertex"
            | "google-vertex-anthropic"
            | "sap-ai-core"
            | "gitlab"
            | "watsonx"
    ) || INTERNAL_PROVIDER_IDS.contains(&provider_id)
        || metadata::CATALOG_VENDOR_IDS.contains(&provider_id)
}

/// 仅用于专用适配器给既有清单追加生图。独立生图清单的新成员由 image_models 创建。
pub(crate) fn add_media_image_capability(model: &mut stravia_vendor_sdk::DiscoveredModel) {
    if model
        .metadata
        .get("operations")
        .is_some_and(|value| value.as_array().is_none_or(Vec::is_empty))
    {
        return;
    }
    model.metadata.insert("schema_version".into(), 2.into());
    if !model.metadata.contains_key("operations") {
        // 复用发现归一层翻译旧操作标签，避免新写入的整字段覆盖已有能力。
        let mut operations = if model.capabilities.is_empty() {
            Vec::new()
        } else {
            let row = serde_json::Map::from_iter([(
                "capabilities".into(),
                serde_json::json!(model.capabilities),
            )]);
            stravia_vendor_common::thinking::source_metadata(&row)
                .get("operations")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        // 既有对话清单未声明操作时，保持旧适配器的叠加语义；纯生图输出不补推理。
        if operations.is_empty()
            && model
                .metadata
                .get("modalities")
                .and_then(|m| m.get("output"))
                .and_then(serde_json::Value::as_array)
                .is_none_or(|output| output.iter().any(|v| v == "text"))
        {
            operations.push("infer".into());
        }
        model
            .metadata
            .insert("operations".into(), operations.into());
    }
    if let Some(values) = model
        .metadata
        .get_mut("operations")
        .and_then(serde_json::Value::as_array_mut)
        && !values.iter().any(|v| v == "image_generation")
    {
        values.push("image_generation".into());
    }
    if !model
        .capabilities
        .iter()
        .any(|capability| capability == Capability::MediaImage.as_str())
    {
        model
            .capabilities
            .push(Capability::MediaImage.as_str().into());
    }
}

fn add_allowance_capabilities(mut descriptor: ProviderDescriptor) -> ProviderDescriptor {
    for channel in &mut descriptor.channels {
        if allowance::supports(&descriptor.provider_id, &channel.id) {
            channel.capabilities.insert(Capability::Allowance);
        }
    }
    descriptor.capabilities = descriptor
        .channels
        .iter()
        .flat_map(|channel| channel.capabilities.iter().copied())
        .collect();
    descriptor
}

/// Returns the single fallback manifest exported by this component.
pub fn descriptor() -> VendorDescriptor {
    let providers = catalog::provider_set(
        metadata::bundled_catalog_profiles()
            .iter()
            .map(|profile| {
                metadata::catalog_profile_descriptor(
                    profile.id,
                    profile.name,
                    profile.npm,
                    profile.api,
                )
                .unwrap_or_else(|| {
                    panic!(
                        "bundled Catalog profile `{}` uses unsupported implementation `{}`",
                        profile.id, profile.npm
                    )
                })
            })
            .collect(),
    );

    VendorDescriptor {
        supports_tool_feedback: false,
        native_custom_tool: false,
        forwards_responses_image_generation: None,
        egress_shapes: Vec::new(),
        vendor_id: "base".into(),
        version: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("package version must be valid semver"),
        display_name: "Stravia Base Providers".into(),
        description: Some(
            "Built-in fallback implementation for standard protocols and provider integrations."
                .into(),
        ),
        icon_svg: Some(include_str!("assets/base.svg").into()),
        authors: vec!["Stravia".into()],
        canonical_format_version: stravia_vendor_sdk::CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Fallback,
        providers,
    }
}

pub fn select_protocol(
    operation: Operation,
    channel: &str,
    provider: &ProviderSnapshot,
    request: &AiRequest,
) -> Result<String, PluginError> {
    validate_target(provider, channel)?;
    match provider.provider_id.as_str() {
        "openai" => openai::select_protocol(operation, channel, provider, request),
        "azure" | "azure-cognitive-services"
            if operation == Operation::Infer && channel == "default" =>
        {
            Ok(azure_endpoint())
        }
        "custom" | "openai-compatible" => Ok(provider.protocol.clone()),
        provider_id if is_static_profile(provider_id) => Ok(provider.protocol.clone()),
        _ => match catalog_implementation(provider).as_deref() {
            Some("@ai-sdk/openai") => {
                openai::select_protocol(operation, channel, provider, request)
            }
            Some("@ai-sdk/azure") if operation == Operation::Infer && channel == "default" => {
                Ok(azure_endpoint())
            }
            _ => Ok(provider.protocol.clone()),
        },
    }
}

fn azure_endpoint() -> String {
    stravia_protocol_contract::protocol::ids::OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1.to_string()
}

pub fn check_connection(
    host: &GuestHost,
    channel: &str,
    provider: ProviderSnapshot,
) -> Result<stravia_vendor_sdk::ConnectionCheckResponse, PluginError> {
    validate_target(&provider, channel)?;
    if provider.channel != channel {
        return Err(error(
            ErrorKind::Invalid,
            "snapshot channel does not match execute channel",
        ));
    }
    connection_check::execute(host, channel, &provider)
}

/// Dispatches an operation by the supplier profile embedded in the snapshot.
pub fn execute(
    host: &GuestHost,
    operation: Operation,
    channel: &str,
    input: OperationInput,
) -> Result<OperationOutput, PluginError> {
    if input.operation() != operation {
        return Err(error(
            ErrorKind::Invalid,
            "operation kind does not match typed input",
        ));
    }
    let provider_id = input.provider().provider_id.clone();
    validate_target(input.provider(), channel)?;
    let minimax_discovery = operation == Operation::Discover && minimax::supports(&provider_id);
    let volcengine_discovery =
        operation == Operation::Discover && volcengine::supports(&provider_id);
    let volcengine_context =
        volcengine_discovery.then(|| volcengine::DiscoveryContext::from_provider(input.provider()));
    let alibaba_discovery = operation == Operation::Discover && alibaba::supports(&provider_id);
    let alibaba_context =
        alibaba_discovery.then(|| alibaba::DiscoveryContext::from_provider(input.provider()));
    let restrict_models = (minimax_discovery || volcengine_discovery || alibaba_discovery)
        && (input
            .provider()
            .operation_metadata
            .contains_key("static_models")
            || input
                .provider()
                .operation_metadata
                .get("models_source")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|source| {
                    let source = source.trim();
                    !source.is_empty() && source != stravia_vendor_sdk::MODELS_SOURCE_CATALOG
                }));

    if operation == Operation::Discover {
        let provider = input.provider();
        if let Some(response) = generic::explicit_discovery(&provider_id, provider)? {
            let response = if minimax_discovery {
                minimax::discover(host, &provider_id, response, restrict_models)?
            } else if let Some(ctx) = volcengine_context.as_ref() {
                volcengine::discover(host, ctx, response, restrict_models)?
            } else if let Some(ctx) = alibaba_context.as_ref() {
                alibaba::discover(host, ctx, response, restrict_models)?
            } else if deepseek::supports(&provider_id) {
                deepseek::decorate_discovery(response)
            } else {
                response
            };
            return Ok(OperationOutput::Discover(response));
        }
    }
    if operation == Operation::Search && deepseek::supports(&provider_id) {
        let OperationInput::Search { provider, request } = input else {
            return Err(error(ErrorKind::Invalid, "search input mismatch"));
        };
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "snapshot channel does not match execute channel",
            ));
        }
        return deepseek::search(host, &provider, request).map(OperationOutput::Search);
    }
    if operation == Operation::MediaImage && minimax::supports(&provider_id) {
        let OperationInput::MediaImage { provider, request } = input else {
            return Err(error(ErrorKind::Invalid, "image input mismatch"));
        };
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "snapshot channel does not match execute channel",
            ));
        }
        return minimax::generate(host, &provider, request).map(OperationOutput::MediaImage);
    }
    if operation == Operation::MediaImage && volcengine::supports(&provider_id) {
        let OperationInput::MediaImage { provider, request } = input else {
            return Err(error(ErrorKind::Invalid, "image input mismatch"));
        };
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "snapshot channel does not match execute channel",
            ));
        }
        return volcengine::generate(host, &provider, request).map(OperationOutput::MediaImage);
    }
    if operation == Operation::MediaImage && alibaba::supports(&provider_id) {
        let OperationInput::MediaImage { provider, request } = input else {
            return Err(error(ErrorKind::Invalid, "image input mismatch"));
        };
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "snapshot channel does not match execute channel",
            ));
        }
        return alibaba::generate(host, &provider, request).map(OperationOutput::MediaImage);
    }
    if operation == Operation::Allowance {
        let OperationInput::Allowance { provider, request } = input else {
            return Err(error(ErrorKind::Invalid, "allowance input mismatch"));
        };
        if provider.channel != channel {
            return Err(error(
                ErrorKind::Invalid,
                "snapshot channel does not match execute channel",
            ));
        }
        if !allowance::supports(&provider_id, channel) {
            return Err(error(
                ErrorKind::Unsupported,
                "provider channel does not support allowance",
            ));
        }
        return allowance::execute(&provider_id, host, provider, request)
            .map(OperationOutput::Allowance);
    }
    let output = match provider_id.as_str() {
        "openai" => openai::execute("openai", host, operation, channel, input),
        "anthropic" => anthropic::execute("anthropic", host, operation, channel, input),
        "azure" | "azure-cognitive-services" => {
            cloud::execute("azure", host, operation, channel, input)
        }
        "amazon-bedrock"
        | "google-vertex"
        | "google-vertex-anthropic"
        | "sap-ai-core"
        | "gitlab"
        | "watsonx" => cloud::execute(&provider_id, host, operation, channel, input),
        profile if is_static_profile(profile) => {
            generic::execute(&provider_id, host, operation, channel, input)
        }
        _ => match catalog_implementation(input.provider()).as_deref() {
            Some("@ai-sdk/openai") => openai::execute("openai", host, operation, channel, input),
            Some("@ai-sdk/anthropic") => {
                anthropic::execute("anthropic", host, operation, channel, input)
            }
            Some("@ai-sdk/azure") => cloud::execute("azure", host, operation, channel, input),
            Some("@ai-sdk/gateway") => generic::execute("gateway", host, operation, channel, input),
            _ => generic::execute(&provider_id, host, operation, channel, input),
        },
    }?;
    match output {
        OperationOutput::Discover(response) if minimax_discovery => {
            minimax::discover(host, &provider_id, response, restrict_models)
                .map(OperationOutput::Discover)
        }
        OperationOutput::Discover(response) if volcengine_context.is_some() => {
            volcengine::discover(
                host,
                volcengine_context.as_ref().unwrap(),
                response,
                restrict_models,
            )
            .map(OperationOutput::Discover)
        }
        OperationOutput::Discover(response) if alibaba_context.is_some() => alibaba::discover(
            host,
            alibaba_context.as_ref().unwrap(),
            response,
            restrict_models,
        )
        .map(OperationOutput::Discover),
        OperationOutput::Discover(response) if deepseek::supports(&provider_id) => Ok(
            OperationOutput::Discover(deepseek::decorate_discovery(response)),
        ),
        output => Ok(output),
    }
}

/// `sync-catalog` export: fetch and derive the complete Provider Profile set
/// owned by this vendor for the given snapshot.
pub fn sync_catalog(
    host: &GuestHost,
    request: &CatalogSyncRequest,
) -> Result<CatalogSyncOutcome, PluginError> {
    let mut outcome = catalog::sync_catalog(host, request)?;
    outcome.providers = catalog::provider_set(std::mem::take(&mut outcome.providers));
    Ok(outcome)
}

pub(crate) fn encode_inference_request(
    protocol: &str,
    mut request: AiRequest,
    metadata: Option<&stravia_vendor_sdk::ModelMetadata>,
) -> Result<EncodedRequest, PluginError> {
    stravia_vendor_common::ensure_native_platform();
    request.normalize_parameters();
    let Some(adapter) = codec::adapter(protocol) else {
        return common::encode_inference_request(protocol, request);
    };
    let endpoint = adapter.id();
    if endpoint == stravia_protocol_contract::protocol::ids::BEDROCK_CONVERSE_V1 {
        codec::bedrock::prepare_history(&mut request)
            .map_err(|error| common::plugin_error(ErrorKind::Invalid, error))?;
    }
    stravia_vendor_sdk::codec::prune_request(
        &endpoint.to_string(),
        adapter.capabilities(),
        &mut request,
    )
    .map_err(|err| err.into_request_plugin_error())?;
    let path = adapter.request_path(&request.model, request.stream.enabled);
    let (body, headers) = adapter
        .encode_request_with_metadata(request, metadata)
        .map_err(|source| {
            common::plugin_error(
                ErrorKind::Invalid,
                format!("failed to encode {endpoint} request: {source}"),
            )
        })?;
    Ok(EncodedRequest {
        path,
        headers,
        body,
        metadata: None,
    })
}

pub(crate) fn decode_inference(
    host: &GuestHost,
    protocol: &str,
    response: stravia_vendor_sdk::net::HttpResponse,
) -> Result<OperationOutput, PluginError> {
    let Some(adapter) = codec::adapter(protocol) else {
        // 协议级错误识别只认受保护推理拒绝（签名/密文被上游拒收），
        // 宿主按请求错误结束本次操作；其余错误保持原分类。
        let classify = common::endpoint(protocol)
            .map(|endpoint| generic::inference_error_classifier_for(endpoint.protocol))
            .unwrap_or(generic::no_inference_error_classification);
        return common::decode_inference_with_error_classifier(
            host,
            protocol,
            response,
            common::HttpResponseMode::HeaderDetected,
            classify,
        );
    };
    decode_inference_with_adapter(host, adapter, response)
}

pub(crate) fn decode_inference_with_adapter(
    host: &GuestHost,
    adapter: &dyn codec::PrivateAdapter,
    response: stravia_vendor_sdk::net::HttpResponse,
) -> Result<OperationOutput, PluginError> {
    stravia_vendor_common::ensure_native_platform();
    let classify = generic::inference_error_classifier_for(adapter.id().protocol);
    let status = response.status()?;
    let headers = response.headers()?;
    if !(200..300).contains(&status) {
        let body = stravia_vendor_sdk::read_http_body(&response, 256 * 1024)?;
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(mut error) = classify(&value, false)
        {
            error.upstream_status.get_or_insert(status);
            return Err(error);
        }
        return Err(common::upstream_error(status, &headers, &body));
    }
    let streaming = headers.iter().any(|field| {
        if !field.name.eq_ignore_ascii_case("content-type") {
            return false;
        }
        let value = String::from_utf8_lossy(&field.bytes).to_ascii_lowercase();
        value.contains("text/event-stream")
            || value.contains("application/x-ndjson")
            || value.contains("application/connect+proto")
            || value.contains("application/vnd.amazon.eventstream")
    });
    let complete = if streaming {
        let mut decoder = adapter.open_stream_decoder()?;
        let mut accumulator = stravia_vendor_sdk::codec::open_accumulator()
            .map_err(|err| err.into_response_plugin_error())?;
        // 与 vendor-common 的 saw_response_event 语义一致：推理拒绝只允许
        // 发生在任何响应输出之前，已发布的内容不可重放。
        let mut saw_response_event = false;
        while let Some(chunk) = response.read_body()? {
            let deltas = decoder.decode_chunk(&chunk)?;
            classify_stream_deltas(&deltas, &mut saw_response_event, classify)?;
            common::emit_deltas(host, &mut accumulator, &deltas)?;
        }
        let deltas = decoder.finish()?;
        classify_stream_deltas(&deltas, &mut saw_response_event, classify)?;
        common::emit_deltas(host, &mut accumulator, &deltas)?;
        let complete = accumulator
            .finish()
            .map_err(|err| err.into_response_plugin_error())?;
        host.emit_completed(&complete)?;
        complete
    } else {
        let body = stravia_vendor_sdk::read_http_body(&response, 32 * 1024 * 1024)?;
        let value = serde_json::from_slice(&body).map_err(|error| {
            common::model_error(
                AiErrorKind::ServerError,
                format!("upstream returned invalid JSON: {error}"),
            )
        })?;
        let mut decoded = adapter.decode_response(value).map_err(|source| {
            common::model_error(
                AiErrorKind::ServerError,
                format!("failed to decode {} response: {source}", adapter.id()),
            )
        })?;
        stravia_vendor_sdk::codec::normalize_response_reasoning(&mut decoded)
            .map_err(|err| err.into_response_plugin_error())?;
        decoded
    };
    Ok(OperationOutput::Infer(Box::new(complete)))
}

/// 在 emit 前扫描一批流 delta：StreamError 携带的原始上游错误体交给分类器
/// （识别受保护推理被拒），同时跟踪是否已经出现过响应性输出。
fn classify_stream_deltas(
    deltas: &[AiStreamDelta],
    saw_response_event: &mut bool,
    classify: fn(&serde_json::Value, bool) -> Option<PluginError>,
) -> Result<(), PluginError> {
    for delta in deltas {
        if let AiStreamDelta::StreamError { error } = delta
            && let Some(raw) = &error.raw
            && let Some(classified) = classify(raw, *saw_response_event)
        {
            return Err(classified);
        }
        *saw_response_event |= !matches!(
            delta,
            AiStreamDelta::StreamError { .. } | AiStreamDelta::UnexpectedEof
        );
    }
    Ok(())
}

fn validate_target(provider: &ProviderSnapshot, channel: &str) -> Result<(), PluginError> {
    let provider_id = provider.provider_id.as_str();
    let declared = match (provider_id, channel) {
        ("anthropic", "default") => true,
        ("google-vertex", "native" | "openai") => true,
        ("google-vertex", _) => false,
        (_, "default") => {
            is_static_profile(provider_id)
                || metadata::bundled_catalog_profile(provider_id).is_some()
                || runtime_profile(provider).is_some()
        }
        _ => false,
    };
    if !declared {
        return Err(error(
            ErrorKind::Unsupported,
            format!("provider channel `{provider_id}/{channel}` is not owned by base"),
        ));
    }
    Ok(())
}

fn error(kind: ErrorKind, message: impl Into<String>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status: None,
    }
}

#[cfg(target_arch = "wasm32")]
struct BaseVendor;

#[cfg(target_arch = "wasm32")]
impl VendorGuest for BaseVendor {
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

    fn sync_catalog(
        host: &GuestHost,
        request: CatalogSyncRequest,
    ) -> Result<CatalogSyncOutcome, PluginError> {
        sync_catalog(host, &request)
    }
}

#[cfg(target_arch = "wasm32")]
stravia_vendor_sdk::export_vendor!(BaseVendor);

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn assert_image_reference_boundary(
        provider_id: &str,
        model: &str,
        selector: Option<&str>,
        limit: usize,
        build: impl Fn(
            Option<&str>,
            &stravia_vendor_sdk::MediaImageRequest,
        ) -> Result<Vec<u8>, PluginError>,
        generate: impl Fn(
            &GuestHost,
            &ProviderSnapshot,
            stravia_vendor_sdk::MediaImageRequest,
        ) -> Result<stravia_vendor_sdk::MediaImageResponse, PluginError>,
    ) {
        let npm = metadata::bundled_catalog_profile(provider_id)
            .map_or("@ai-sdk/openai-compatible", |profile| profile.npm);
        let profile = metadata::catalog_profile_descriptor(provider_id, provider_id, npm, None)
            .expect("image provider profile");
        assert_eq!(profile.max_image_references_for(model, selector), limit);
        let mut request = stravia_vendor_sdk::MediaImageRequest {
            prompt: "combine reference images".into(),
            references: (0..limit)
                .map(|_| stravia_vendor_sdk::MediaReference {
                    media_type: "image/png".into(),
                    bytes: vec![1],
                })
                .collect(),
            aspect_ratio: None,
            resolution: None,
            background: None,
        };
        let normalized_selector = selector.map(str::trim).filter(|s| !s.is_empty());
        let body: serde_json::Value = serde_json::from_slice(
            &build(normalized_selector, &request).expect("exact limit must be accepted"),
        )
        .expect("request JSON");
        assert_eq!(body["model"], normalized_selector.unwrap_or(model));
        let encoded_count = body
            .get("images")
            .or_else(|| body.get("image"))
            .and_then(serde_json::Value::as_array)
            .map(Vec::len)
            .unwrap_or_else(|| {
                body.pointer("/input/messages/0/content")
                    .and_then(serde_json::Value::as_array)
                    .expect("reference image array")
                    .iter()
                    .filter(|part| part.get("image").is_some())
                    .count()
            });
        assert_eq!(encoded_count, limit);
        request.references.push(stravia_vendor_sdk::MediaReference {
            media_type: "image/png".into(),
            bytes: vec![1],
        });
        let error = build(normalized_selector, &request).expect_err("limit + 1 must be rejected");
        assert!(matches!(error.kind, ErrorKind::Invalid));
        let expected = format!(
            "Image model {} allows at most {limit} reference images",
            normalized_selector.unwrap_or(model)
        );
        assert_eq!(error.message, expected);
        let provider = ProviderSnapshot {
            provider_id: provider_id.into(),
            channel: "default".into(),
            base_url: "https://example.invalid/v1".into(),
            protocol: "openai-compatible".into(),
            credentials: [("apiKey".into(), serde_json::json!("test-key"))].into(),
            options: Default::default(),
            operation_metadata: Default::default(),
            client_headers: Vec::new(),
            model: Some(model.into()),
            model_metadata: selector.map(|selector| stravia_vendor_sdk::ModelMetadata {
                selector: Some(selector.into()),
                ..Default::default()
            }),
        };
        // Native GuestHost has no generation imports: reaching emit_started or
        // HTTP would trap, rather than return this local validation error.
        let error = generate(&GuestHost::new(), &provider, request)
            .expect_err("excess references must never reach the host send boundary");
        assert!(matches!(error.kind, ErrorKind::Invalid));
        assert_eq!(error.message, expected);
    }

    #[test]
    fn image_generation_is_not_a_vendor_wide_claim() {
        use stravia_vendor_sdk::CapabilitySupport;
        let vendor = descriptor();
        assert_eq!(vendor.forwards_responses_image_generation, None);
        for (id, expected) in [
            ("openai", CapabilitySupport::Supported),
            ("anthropic", CapabilitySupport::Unsupported),
        ] {
            let channel = &vendor.provider(id).unwrap().channels[0];
            assert_eq!(
                channel.responses_image_generation_support(&vendor),
                expected,
                "{id}"
            );
        }
    }

    #[test]
    fn fallback_manifest_preserves_every_bundled_catalog_profile() {
        let descriptor = descriptor();
        stravia_vendor_runtime::validate_descriptor(&descriptor).expect("valid base descriptor");
        assert_eq!(
            descriptor.providers.len(),
            metadata::bundled_catalog_profiles().len() + INTERNAL_PROVIDER_IDS.len()
        );
        for provider_id in [
            "minimax",
            "minimax-cn",
            "azure-cognitive-services",
            "meta",
            "v0",
            "vercel",
        ] {
            let profile = descriptor
                .provider(provider_id)
                .unwrap_or_else(|| panic!("missing bundled Catalog profile {provider_id}"));
            assert_eq!(profile.catalog_id.as_deref(), Some(provider_id));
        }
        for provider_id in ["amazon-bedrock", "watsonx"] {
            let channel = &descriptor
                .provider(provider_id)
                .expect("cloud profile")
                .channels[0];
            assert_eq!(
                channel.default_models_source,
                Some(DefaultModelsSource::Catalog)
            );
            assert!(channel.consumes_catalog_models);
        }
        for provider_id in ["openai", "google", "minimax", "azure-cognitive-services"] {
            let channel = &descriptor
                .provider(provider_id)
                .expect("live profile")
                .channels[0];
            assert_eq!(channel.default_models_source, None);
        }
        for provider_id in ["minimax", "azure-cognitive-services"] {
            assert!(
                descriptor
                    .provider(provider_id)
                    .expect("catalog-consuming profile")
                    .channels[0]
                    .consumes_catalog_models
            );
        }
        for provider_id in ["openai", "google", "ollama", "google-vertex"] {
            assert!(
                !descriptor
                    .provider(provider_id)
                    .expect("account-discovery profile")
                    .channels[0]
                    .consumes_catalog_models
            );
        }
        for dedicated in ["openai-codex", "xai-grok", "command-code", "devin"] {
            assert!(descriptor.provider(dedicated).is_none(), "{dedicated}");
        }

        let minimax = descriptor.provider("minimax").expect("MiniMax profile");
        assert_eq!(minimax.channels.len(), 1);
        assert!(minimax.channels[0].auth.is_none());
        assert_eq!(
            minimax.channels[0].protocol.as_deref(),
            Some("anthropic-messages")
        );
        assert!(minimax.capabilities.contains(&Capability::ConfigValidation));

        let meta = descriptor.provider("meta").expect("Meta profile");
        assert_eq!(meta.channels.len(), 1);
        assert!(meta.channels[0].auth.is_none());
        assert!(meta.capabilities.contains(&Capability::Compact));
        assert!(meta.capabilities.contains(&Capability::ConfigValidation));
        assert!(
            meta.config_fields
                .iter()
                .any(|field| field.key == "websocket_url")
        );
        assert_eq!(
            descriptor
                .provider("vercel")
                .expect("Vercel profile")
                .channels[0]
                .protocol
                .as_deref(),
            Some("gateway-language-model")
        );
        assert_eq!(
            descriptor.provider("v0").expect("v0 profile").channels[0]
                .protocol
                .as_deref(),
            Some("openai-compatible")
        );

        let json = serde_json::to_vec(&descriptor).expect("descriptor JSON");
        assert!(
            json.len() < 2 * 1024 * 1024,
            "descriptor size: {}",
            json.len()
        );
    }

    #[test]
    fn static_protocol_declarations_match_select_protocol_behavior() {
        let mut manifest = descriptor();
        // Catalog packages may reuse a dynamic provider ID. ID dispatch takes
        // precedence over the borrowed package's configured protocol.
        manifest
            .providers
            .extend(["openai", "azure", "azure-cognitive-services"].map(|id| {
                metadata::catalog_profile_descriptor(id, id, "@ai-sdk/gateway", None)
                    .expect("catalog gateway profile")
            }));
        let request = AiRequest::new(
            "gpt-4o",
            vec![stravia_protocol_contract::protocol::ir::AiItem::output_text("hello")],
        );

        assert!(
            manifest.provider("openai").expect("openai").channels[0]
                .static_protocol
                .is_none(),
            "openai must stay dynamic so Responses auto-upgrade still runs"
        );
        assert!(
            manifest.provider("azure").expect("azure").channels[0]
                .static_protocol
                .is_none(),
            "azure must stay dynamic"
        );

        let mut verified = 0usize;
        for profile in &manifest.providers {
            for channel in &profile.channels {
                let Some(policy) = &channel.static_protocol else {
                    continue;
                };
                let configured = channel
                    .protocol
                    .clone()
                    .or_else(|| channel.protocols.first().map(|opt| opt.value.clone()))
                    .unwrap_or_else(|| "openai-compatible".into());
                let mut options = std::collections::BTreeMap::new();
                if let Some(npm) = &profile.implementation {
                    options.insert(
                        "catalog_implementation".into(),
                        serde_json::Value::String(npm.clone()),
                    );
                }
                let snapshot = ProviderSnapshot {
                    provider_id: profile.provider_id.clone(),
                    channel: channel.id.clone(),
                    base_url: channel
                        .default_base_url
                        .clone()
                        .unwrap_or_else(|| "https://example.invalid".into()),
                    protocol: configured.clone(),
                    credentials: std::collections::BTreeMap::new(),
                    options,
                    operation_metadata: std::collections::BTreeMap::new(),
                    client_headers: Vec::new(),
                    model: None,
                    model_metadata: None,
                };
                let expected = match policy {
                    stravia_vendor_sdk::StaticProtocol::Configured => configured.clone(),
                    stravia_vendor_sdk::StaticProtocol::Fixed(fixed) => fixed.clone(),
                };
                let actual = select_protocol(Operation::Infer, &channel.id, &snapshot, &request)
                    .unwrap_or_else(|err| {
                        panic!(
                            "select_protocol failed for {}/{}: {err:?}",
                            profile.provider_id, channel.id
                        )
                    });
                assert_eq!(
                    actual, expected,
                    "static_protocol drifted for {}/{}",
                    profile.provider_id, channel.id
                );
                verified += 1;
            }
        }
        assert!(
            verified > 20,
            "expected static base profiles, got {verified}"
        );
    }
}
