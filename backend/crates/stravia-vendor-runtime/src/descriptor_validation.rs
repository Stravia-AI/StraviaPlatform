//! Host-side structural validation for [`VendorDescriptor`] and [`ProviderDescriptor`].
//!
//! Validation runs on the host at component admission time (and in host/plugin tests)
//! rather than inside Wasm guest components, keeping `regex` and validation tables
//! out of guest binaries.

use std::collections::BTreeSet;

use stravia_vendor_sdk::{
    AuthCallbackPort, AuthFlow, AuthManualInputType, Capability, ConfigFieldKind,
    DefaultModelsSource, FieldCondition, MAX_EGRESS_SHAPES, MAX_PROVIDER_ICON_BYTES, OriginHost,
    ProviderDescriptor, VendorDescriptor, VendorKind, valid_client_header_name,
};

// 独立分发的 provider 图标还会写入市场目录 JSON（plugin::distribution）。
const MAX_CATALOG_ICON_BYTES: usize = 32 * 1024;
const MAX_RUNTIME_ICON_BYTES: usize = MAX_PROVIDER_ICON_BYTES;

/// Structural validation failures for [`validate_descriptor`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DescriptorError {
    #[error("descriptor declares more than 64 egress shapes")]
    TooManyEgressShapes,
    #[error("egress shape name `{0}` must contain lowercase ASCII letters, digits or hyphens")]
    InvalidEgressShapeName(String),
    #[error("duplicate egress shape name `{0}`")]
    DuplicateEgressShape(String),
    #[error("vendor_id must not be empty")]
    EmptyVendorId,
    #[error("vendor_id must contain only lowercase ASCII letters, digits, '.', '-', or '_'")]
    InvalidVendorId,
    #[error("display_name must not be empty")]
    EmptyDisplayName,
    #[error("fallback vendor_id must be `base`")]
    InvalidFallbackVendorId,
    #[error(
        "dedicated vendor must declare exactly one provider whose provider_id equals vendor_id"
    )]
    InvalidDedicatedProvider,
    #[error("descriptor must declare at least one provider")]
    NoProviders,
    #[error("provider_id must not be empty")]
    EmptyProviderId,
    #[error(
        "provider_id `{0}` must contain only lowercase ASCII letters, digits, '.', '-', or '_'"
    )]
    InvalidProviderId(String),
    #[error("duplicate provider_id `{0}`")]
    DuplicateProvider(String),
    #[error("catalog_id `{0}` must contain only lowercase ASCII letters, digits, '.', '-', or '_'")]
    InvalidCatalogId(String),
    #[error("dedicated provider `{0}` icon_svg exceeds the catalog limit of 32 KiB")]
    CatalogIconTooLarge(String),
    #[error("provider `{0}` icon_svg exceeds 512 KiB")]
    ProviderIconTooLarge(String),
    #[error("provider `{0}` icon_svg must contain an SVG image")]
    InvalidProviderIcon(String),
    #[error("provider `{0}` display_name must not be empty")]
    EmptyProviderDisplayName(String),
    #[error("provider must declare at least one channel")]
    NoChannels,
    #[error("descriptor must declare at least one capability")]
    NoCapabilities,
    #[error("channel id must not be empty")]
    EmptyChannelId,
    #[error("duplicate channel id `{0}`")]
    DuplicateChannel(String),
    #[error("channel `{0}` declares no capabilities")]
    ChannelWithoutCapabilities(String),
    #[error("channel `{channel}` declares forbidden or invalid client header `{name}`")]
    InvalidClientHeaderName { channel: String, name: String },
    #[error("channel `{0}` declares an invalid authentication callback policy")]
    InvalidAuthPolicy(String),
    #[error(
        "channel `{0}` defaults to the catalog model source without consuming injected catalog models"
    )]
    CatalogDefaultWithoutConsumption(String),
    #[error("top-level capabilities must equal the union of channel capabilities")]
    CapabilityUnionMismatch,
    #[error(
        "config group id `{0}` must contain only lowercase ASCII letters, digits, '.', '-', or '_'"
    )]
    InvalidConfigGroupId(String),
    #[error("duplicate config group id `{0}`")]
    DuplicateConfigGroup(String),
    #[error("config field references unknown group `{0}`")]
    UnknownConfigGroup(String),
    #[error("config group `{0}` generator has empty or oversized prompt")]
    InvalidConfigGroupGeneratorPrompt(String),
    #[error("config group `{0}` generator requires at least one non-secret string field")]
    ConfigGroupGeneratorWithoutTargetFields(String),
    #[error("config group `{0}` generator declares an invalid placeholder specification")]
    InvalidConfigGroupGeneratorPlaceholder(String),
    #[error("duplicate config field key")]
    DuplicateConfigField,
    #[error("config field key must not be empty")]
    EmptyConfigFieldKey,
    #[error("config field key `{0}` is reserved for form context")]
    ReservedConfigFieldKey(String),
    #[error("secret config field `{0}` must not declare a default")]
    SecretDefault(String),
    #[error("config field `{0}` has invalid numeric bounds")]
    InvalidBounds(String),
    #[error("config field `{0}` has a default that does not match its type")]
    InvalidDefault(String),
    #[error("network declaration references unknown config field `{0}`")]
    UnknownNetworkField(String),
    #[error("network address field `{0}` must be a string")]
    NetworkFieldNotString(String),
    #[error("visible_when references unknown config field `{0}`")]
    UnknownConditionField(String),
    #[error("config field `{0}` protocol condition must compare a non-empty protocol string")]
    InvalidProtocolCondition(String),
    #[error("origin scheme `{0}` is not one of http/https/ws/wss")]
    BadOriginScheme(String),
    #[error("origin host `{0}` is empty or contains a wildcard")]
    BadOriginHost(String),
    #[error("origin host regex `{0}` is invalid for full-host matching")]
    BadOriginHostRegex(String),
    #[error("enum field `{0}` declares no options")]
    EmptyEnum(String),
    #[error("enum field `{0}` declares a duplicate option value")]
    DuplicateEnumValue(String),
    #[error("channel `{0}` declares an invalid selectable protocol set")]
    InvalidProtocols(String),
}

/// Validate structural invariants the host enforces on component admission.
pub fn validate_descriptor(descriptor: &VendorDescriptor) -> Result<(), DescriptorError> {
    if descriptor.vendor_id.is_empty() {
        return Err(DescriptorError::EmptyVendorId);
    }
    if !valid_id(&descriptor.vendor_id) {
        return Err(DescriptorError::InvalidVendorId);
    }
    if descriptor.display_name.trim().is_empty() {
        return Err(DescriptorError::EmptyDisplayName);
    }
    if descriptor.providers.is_empty() {
        return Err(DescriptorError::NoProviders);
    }
    match descriptor.kind {
        VendorKind::Fallback if descriptor.vendor_id != "base" => {
            return Err(DescriptorError::InvalidFallbackVendorId);
        }
        VendorKind::Dedicated
            if descriptor.vendor_id == "base"
                || descriptor.providers.len() != 1
                || descriptor.providers[0].provider_id != descriptor.vendor_id =>
        {
            return Err(DescriptorError::InvalidDedicatedProvider);
        }
        VendorKind::Fallback | VendorKind::Dedicated => {}
    }

    if descriptor.egress_shapes.len() > MAX_EGRESS_SHAPES {
        return Err(DescriptorError::TooManyEgressShapes);
    }
    let mut shape_names = BTreeSet::new();
    for shape in &descriptor.egress_shapes {
        if shape.name.is_empty()
            || !shape
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(DescriptorError::InvalidEgressShapeName(shape.name.clone()));
        }
        if !shape_names.insert(shape.name.as_str()) {
            return Err(DescriptorError::DuplicateEgressShape(shape.name.clone()));
        }
    }
    let mut provider_ids = BTreeSet::new();
    for provider in &descriptor.providers {
        if provider.provider_id.is_empty() {
            return Err(DescriptorError::EmptyProviderId);
        }
        if provider.provider_id == "base" || !valid_id(&provider.provider_id) {
            return Err(DescriptorError::InvalidProviderId(
                provider.provider_id.clone(),
            ));
        }
        if !provider_ids.insert(provider.provider_id.as_str()) {
            return Err(DescriptorError::DuplicateProvider(
                provider.provider_id.clone(),
            ));
        }
        if provider
            .catalog_id
            .as_deref()
            .is_some_and(|catalog_id| !valid_id(catalog_id))
        {
            return Err(DescriptorError::InvalidCatalogId(
                provider.catalog_id.clone().unwrap_or_default(),
            ));
        }
        if descriptor.kind == VendorKind::Dedicated
            && provider
                .icon_svg
                .as_ref()
                .is_some_and(|svg| svg.len() > MAX_CATALOG_ICON_BYTES)
        {
            return Err(DescriptorError::CatalogIconTooLarge(
                provider.provider_id.clone(),
            ));
        }
        validate_provider(provider)?;
    }
    Ok(())
}

pub fn validate_provider(provider: &ProviderDescriptor) -> Result<(), DescriptorError> {
    if let Some(svg) = &provider.icon_svg {
        if svg.len() > MAX_RUNTIME_ICON_BYTES {
            return Err(DescriptorError::ProviderIconTooLarge(
                provider.provider_id.clone(),
            ));
        }
        let mut root = svg.trim_start();
        if root.starts_with("<?xml") {
            root = root
                .split_once("?>")
                .map(|(_, rest)| rest.trim_start())
                .unwrap_or_default();
        }
        if !root.strip_prefix("<svg").is_some_and(|rest| {
            rest.starts_with('>') || rest.starts_with('/') || rest.starts_with(char::is_whitespace)
        }) || !root.contains('>')
        {
            return Err(DescriptorError::InvalidProviderIcon(
                provider.provider_id.clone(),
            ));
        }
    }
    if provider.display_name.trim().is_empty() {
        return Err(DescriptorError::EmptyProviderDisplayName(
            provider.provider_id.clone(),
        ));
    }
    if provider.channels.is_empty() {
        return Err(DescriptorError::NoChannels);
    }
    if provider.capabilities.is_empty() {
        return Err(DescriptorError::NoCapabilities);
    }
    let mut channel_ids = BTreeSet::new();
    for ch in &provider.channels {
        if ch.id.is_empty() {
            return Err(DescriptorError::EmptyChannelId);
        }
        if !channel_ids.insert(ch.id.clone()) {
            return Err(DescriptorError::DuplicateChannel(ch.id.clone()));
        }
        if ch
            .catalog_id
            .as_deref()
            .is_some_and(|catalog_id| !valid_id(catalog_id))
        {
            return Err(DescriptorError::InvalidCatalogId(
                ch.catalog_id.clone().unwrap_or_default(),
            ));
        }
        if ch.capabilities.is_empty() {
            return Err(DescriptorError::ChannelWithoutCapabilities(ch.id.clone()));
        }
        for name in &ch.client_header_names {
            if !valid_client_header_name(name) {
                return Err(DescriptorError::InvalidClientHeaderName {
                    channel: ch.id.clone(),
                    name: name.clone(),
                });
            }
        }
        if ch.default_models_source == Some(DefaultModelsSource::Catalog)
            && !ch.consumes_catalog_models
        {
            return Err(DescriptorError::CatalogDefaultWithoutConsumption(
                ch.id.clone(),
            ));
        }
        if let Some(auth) = &ch.auth {
            let callback_expected = matches!(auth.flow, AuthFlow::AuthorizationCode);
            // 网站回调后复制授权码的流程仍是 OAuth；不为它伪造本地监听器。
            let manual_code = callback_expected
                && auth.callback.is_none()
                && auth
                    .manual_input
                    .as_ref()
                    .is_some_and(|input| input.input_type == AuthManualInputType::Text);
            if (callback_expected != auth.callback.is_some() && !manual_code)
                || (matches!(auth.flow, AuthFlow::Manual) && auth.manual_input.is_none())
                || (matches!(auth.flow, AuthFlow::Manual) && auth.supports_refresh_token)
                || (matches!(auth.flow, AuthFlow::DeviceCode) && auth.manual_input.is_some())
                || auth.manual_input.as_ref().is_some_and(|input| {
                    input.label.english_text().trim().is_empty()
                        || matches!(auth.flow, AuthFlow::Manual)
                            && input.input_type != AuthManualInputType::Text
                })
            {
                return Err(DescriptorError::InvalidAuthPolicy(ch.id.clone()));
            }
            if let Some(callback) = &auth.callback {
                let valid_path = |path: &str| {
                    path.starts_with('/')
                        && path.bytes().all(|byte| byte.is_ascii_graphic())
                        && !path.contains(['?', '#', '{', '}'])
                        && path
                            .split('/')
                            .all(|segment| !segment.starts_with([':', '*']))
                };
                let loopback_host = |host: &str| {
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                };
                let valid_port = match callback.port {
                    AuthCallbackPort::Fixed { primary, fallback } => {
                        primary != 0
                            && fallback.is_none_or(|fallback| fallback != 0 && fallback != primary)
                    }
                    AuthCallbackPort::Dynamic => true,
                };
                if !loopback_host(&callback.bind_host)
                    || !loopback_host(&callback.redirect_host)
                    || !valid_path(&callback.path)
                    || callback
                        .cancel_path
                        .as_deref()
                        .is_some_and(|path| path == callback.path || !valid_path(path))
                    || callback
                        .manual_redirect_uri
                        .as_deref()
                        .is_some_and(|uri| uri.trim().is_empty())
                    || (auth.manual_input.is_some() && callback.manual_redirect_uri.is_none())
                    || !valid_port
                {
                    return Err(DescriptorError::InvalidAuthPolicy(ch.id.clone()));
                }
            }
        }
        if !ch.protocols.is_empty() {
            let mut values = BTreeSet::new();
            for option in &ch.protocols {
                if option.value.trim().is_empty()
                    || option.label.english_text().trim().is_empty()
                    || !values.insert(option.value.as_str())
                {
                    return Err(DescriptorError::InvalidProtocols(ch.id.clone()));
                }
            }
            if let Some(protocol) = &ch.protocol
                && !values.contains(protocol.as_str())
            {
                return Err(DescriptorError::InvalidProtocols(ch.id.clone()));
            }
        }
    }
    let declared: BTreeSet<Capability> = provider
        .channels
        .iter()
        .flat_map(|c| c.capabilities.iter().copied())
        .collect();
    if declared != provider.capabilities {
        return Err(DescriptorError::CapabilityUnionMismatch);
    }
    let mut group_ids = BTreeSet::new();
    for group in &provider.config_groups {
        if !valid_id(&group.id) {
            return Err(DescriptorError::InvalidConfigGroupId(group.id.clone()));
        }
        if !group_ids.insert(group.id.as_str()) {
            return Err(DescriptorError::DuplicateConfigGroup(group.id.clone()));
        }
        if let Some(generator) = &group.generator {
            let trimmed = generator.prompt.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 8192 {
                return Err(DescriptorError::InvalidConfigGroupGeneratorPrompt(
                    group.id.clone(),
                ));
            }
            let has_target_field = provider.config_fields.iter().any(|field| {
                field.group.as_deref() == Some(group.id.as_str())
                    && !field.secret
                    && matches!(field.kind, ConfigFieldKind::String { .. })
            });
            if !has_target_field {
                return Err(DescriptorError::ConfigGroupGeneratorWithoutTargetFields(
                    group.id.clone(),
                ));
            }
            let mut seen_placeholders = BTreeSet::new();
            for placeholder in &generator.placeholders {
                let Some(target) = provider.config_fields.iter().find(|field| {
                    field.key == placeholder.field
                        && field.group.as_deref() == Some(group.id.as_str())
                        && !field.secret
                        && matches!(field.kind, ConfigFieldKind::String { .. })
                }) else {
                    return Err(DescriptorError::InvalidConfigGroupGeneratorPlaceholder(
                        group.id.clone(),
                    ));
                };
                let multiline = matches!(target.kind, ConfigFieldKind::String { multiline: true });
                let valid_segment = |value: &str| {
                    !value.is_empty()
                        && !value.contains('\0')
                        && (multiline || !value.contains(['\r', '\n']))
                };
                if placeholder.token.is_empty()
                    || placeholder.token != placeholder.token.trim()
                    || placeholder.token.contains(['\r', '\n', '\0'])
                    || !seen_placeholders
                        .insert((placeholder.field.as_str(), placeholder.token.as_str()))
                    || placeholder.items.is_empty()
                    || placeholder.separators.is_empty()
                    || !placeholder.items.iter().all(|item| valid_segment(item))
                    || !placeholder.separators.iter().all(|sep| valid_segment(sep))
                {
                    return Err(DescriptorError::InvalidConfigGroupGeneratorPlaceholder(
                        group.id.clone(),
                    ));
                }
            }
        }
    }
    let field_keys: BTreeSet<&str> = provider
        .config_fields
        .iter()
        .map(|f| f.key.as_str())
        .collect();
    if field_keys.len() != provider.config_fields.len() {
        return Err(DescriptorError::DuplicateConfigField);
    }
    if let Some(field) = &provider.network.base_url_field {
        let Some(config) = provider
            .config_fields
            .iter()
            .find(|candidate| candidate.key == *field)
        else {
            return Err(DescriptorError::UnknownNetworkField(field.clone()));
        };
        if !matches!(config.kind, ConfigFieldKind::String { .. }) {
            return Err(DescriptorError::NetworkFieldNotString(field.clone()));
        }
    }
    for field in &provider.network.field_origins {
        let Some(config) = provider
            .config_fields
            .iter()
            .find(|candidate| candidate.key == *field)
        else {
            return Err(DescriptorError::UnknownNetworkField(field.clone()));
        };
        if !matches!(config.kind, ConfigFieldKind::String { .. }) {
            return Err(DescriptorError::NetworkFieldNotString(field.clone()));
        }
    }
    for origin in &provider.network.extra_origins {
        if !matches!(origin.scheme.as_str(), "http" | "https" | "ws" | "wss") {
            return Err(DescriptorError::BadOriginScheme(origin.scheme.clone()));
        }
        match &origin.host {
            OriginHost::Exact(host) => {
                if host.is_empty() || host.contains('*') {
                    return Err(DescriptorError::BadOriginHost(host.clone()));
                }
            }
            OriginHost::Regex { regex } => {
                // 先拒绝借外层括号才能闭合的表达式，再验证与 Host 相同的包装。
                if regex::Regex::new(regex).is_err()
                    || regex::Regex::new(&format!(r"\A(?:{regex})\z")).is_err()
                {
                    return Err(DescriptorError::BadOriginHostRegex(regex.clone()));
                }
            }
        }
    }
    for field in &provider.config_fields {
        if field.key.is_empty() {
            return Err(DescriptorError::EmptyConfigFieldKey);
        }
        if field.key == FieldCondition::PROTOCOL_CONTEXT {
            return Err(DescriptorError::ReservedConfigFieldKey(field.key.clone()));
        }
        if let Some(group) = &field.group
            && !group_ids.contains(group.as_str())
        {
            return Err(DescriptorError::UnknownConfigGroup(group.clone()));
        }
        if field.secret && field.default_json.is_some() {
            return Err(DescriptorError::SecretDefault(field.key.clone()));
        }
        if field.min.is_some_and(|value| !value.is_finite())
            || field.max.is_some_and(|value| !value.is_finite())
            || matches!((field.min, field.max), (Some(min), Some(max)) if min > max)
        {
            return Err(DescriptorError::InvalidBounds(field.key.clone()));
        }
        if let Some(cond) = &field.visible_when {
            if cond.field == FieldCondition::PROTOCOL_CONTEXT {
                if cond.equals.as_str().is_none_or(str::is_empty) {
                    return Err(DescriptorError::InvalidProtocolCondition(field.key.clone()));
                }
            } else if !field_keys.contains(cond.field.as_str()) {
                return Err(DescriptorError::UnknownConditionField(cond.field.clone()));
            }
        }
        if let ConfigFieldKind::Enum { options } = &field.kind {
            if options.is_empty() {
                return Err(DescriptorError::EmptyEnum(field.key.clone()));
            }
            let values: BTreeSet<&str> =
                options.iter().map(|option| option.value.as_str()).collect();
            if values.len() != options.len() {
                return Err(DescriptorError::DuplicateEnumValue(field.key.clone()));
            }
        }
        if let Some(default) = &field.default_json
            && !default_matches_kind(default, &field.kind)
        {
            return Err(DescriptorError::InvalidDefault(field.key.clone()));
        }
    }
    Ok(())
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        })
}

fn default_matches_kind(value: &serde_json::Value, kind: &ConfigFieldKind) -> bool {
    match kind {
        ConfigFieldKind::Bool => value.is_boolean(),
        ConfigFieldKind::String { .. } => value.is_string(),
        ConfigFieldKind::Int => value.as_i64().is_some() || value.as_u64().is_some(),
        ConfigFieldKind::Decimal => value.is_number(),
        ConfigFieldKind::Enum { options } => value
            .as_str()
            .is_some_and(|candidate| options.iter().any(|option| option.value == candidate)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_vendor_sdk::{
        AuthDescriptor, AuthManualInput, ChannelDescriptor, ConfigField, ConfigGroup,
        DataCompatibility, LocalizedText, NetworkDeclaration, OriginDeclaration,
    };

    fn provider(provider_id: &str) -> ProviderDescriptor {
        let capabilities = BTreeSet::from([Capability::Infer]);
        ProviderDescriptor {
            provider_id: provider_id.into(),
            catalog_id: None,
            icon_svg: None,
            display_name: provider_id.into(),
            description: None,
            channels: vec![ChannelDescriptor {
                id: "default".into(),
                catalog_id: None,
                name: LocalizedText::english("Default"),
                description: None,
                auth: None,
                protocol: Some("test".into()),
                protocols: Vec::new(),
                static_protocol: None,
                default_base_url: None,
                default_models_source: None,
                consumes_catalog_models: false,
                capabilities: capabilities.clone(),
                client_header_names: BTreeSet::new(),
                inference_caps: Default::default(),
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
            network: NetworkDeclaration::default(),
            data_compat: DataCompatibility::default(),
        }
    }

    fn manifest(
        vendor_id: &str,
        kind: VendorKind,
        providers: Vec<ProviderDescriptor>,
    ) -> VendorDescriptor {
        VendorDescriptor {
            vendor_id: vendor_id.into(),
            version: semver::Version::new(1, 0, 0),
            display_name: "Test vendor".into(),
            description: None,
            icon_svg: None,
            authors: Vec::new(),
            canonical_format_version: 1,
            kind,
            providers,
            supports_tool_feedback: false,
            native_custom_tool: false,
            forwards_responses_image_generation: None,
            egress_shapes: Vec::new(),
        }
    }

    #[test]
    fn exact_origin_hosts_preserve_string_wire_format_and_validation() {
        let json = serde_json::json!({
            "scheme": "https",
            "host": "api.example.com",
            "port": null
        });
        let declaration: OriginDeclaration = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            declaration.host,
            OriginHost::Exact("api.example.com".into())
        );
        assert_eq!(serde_json::to_value(&declaration).unwrap(), json);
        let mut profile = provider("alpha");
        profile.network.extra_origins.push(declaration);
        assert_eq!(validate_provider(&profile), Ok(()));
        for host in ["", "*", "*.example.com"] {
            profile.network.extra_origins[0].host = host.into();
            assert_eq!(
                validate_provider(&profile),
                Err(DescriptorError::BadOriginHost(host.into()))
            );
        }
    }

    #[test]
    fn regex_origin_hosts_round_trip_and_validate_full_host_pattern() {
        let json = serde_json::json!({
            "scheme": "https",
            "host": {"regex": r"cdn-[0-9]+\.example\.com|images\.example\.com"},
            "port": 8443
        });
        let declaration: OriginDeclaration = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            declaration.host,
            OriginHost::Regex {
                regex: r"cdn-[0-9]+\.example\.com|images\.example\.com".into()
            }
        );
        assert_eq!(serde_json::to_value(&declaration).unwrap(), json);
        let mut profile = provider("alpha");
        profile.network.extra_origins.push(declaration);
        assert_eq!(validate_provider(&profile), Ok(()));
        for pattern in ["[", "(?=cdn)", r"(?x)#", r"x)\z|(?:.*"] {
            profile.network.extra_origins[0].host = OriginHost::Regex {
                regex: pattern.into(),
            };
            assert_eq!(
                validate_provider(&profile),
                Err(DescriptorError::BadOriginHostRegex(pattern.into()))
            );
        }
        profile.network.extra_origins[0].host = OriginHost::Regex {
            regex: r"cdn\.example\.com".into(),
        };
        profile.network.extra_origins[0].scheme = "file".into();
        assert_eq!(
            validate_provider(&profile),
            Err(DescriptorError::BadOriginScheme("file".into()))
        );
    }

    #[test]
    fn authorization_code_without_listener_requires_manual_text_input() {
        let mut profile = provider("antigravity");
        profile.channels[0]
            .capabilities
            .insert(Capability::AuthOauth);
        profile.capabilities.insert(Capability::AuthOauth);
        profile.channels[0].auth = Some(AuthDescriptor {
            flow: AuthFlow::AuthorizationCode,
            callback: None,
            manual_input: Some(AuthManualInput {
                input_type: AuthManualInputType::Text,
                label: LocalizedText::english("Authorization code"),
                description: None,
                secret: true,
            }),
            supports_refresh_token: false,
        });
        assert!(validate_provider(&profile).is_ok());
        profile.channels[0]
            .auth
            .as_mut()
            .unwrap()
            .supports_refresh_token = true;
        assert!(validate_provider(&profile).is_ok());
        let manual_only = AuthDescriptor {
            flow: AuthFlow::Manual,
            callback: None,
            manual_input: Some(AuthManualInput {
                input_type: AuthManualInputType::Text,
                label: LocalizedText::english("Token"),
                description: None,
                secret: true,
            }),
            supports_refresh_token: true,
        };
        profile.channels[0].auth = Some(manual_only);
        assert!(validate_provider(&profile).is_err());

        profile.channels[0].auth = Some(AuthDescriptor {
            flow: AuthFlow::AuthorizationCode,
            callback: None,
            manual_input: None,
            supports_refresh_token: false,
        });
        assert!(validate_provider(&profile).is_err());
        profile.channels[0].auth.as_mut().unwrap().manual_input = Some(AuthManualInput {
            input_type: AuthManualInputType::CallbackUrl,
            label: LocalizedText::english("Callback URL"),
            description: None,
            secret: true,
        });
        assert!(validate_provider(&profile).is_err());
    }

    #[test]
    fn client_header_declarations_are_exact_and_optional() {
        let mut profile = provider("alpha");
        assert!(!profile.channels[0].allows_client_header("x-client-metadata"));
        profile.channels[0].client_header_names =
            BTreeSet::from(["x-client-metadata".into(), "x-client-trace".into()]);
        assert!(
            validate_descriptor(&manifest(
                "alpha",
                VendorKind::Dedicated,
                vec![profile.clone()],
            ))
            .is_ok()
        );
        let channel = &profile.channels[0];
        assert!(channel.allows_client_header("x-client-metadata"));
        assert!(channel.allows_client_header("x-client-trace"));
        assert!(!channel.allows_client_header("x-client-metadata-extra"));
        assert!(!channel.allows_client_header("X-Client-Metadata"));
        assert!(!channel.allows_client_header("x-client-*"));
    }

    #[test]
    fn unsafe_client_header_declarations_are_rejected_without_runtime_grants() {
        for name in [
            "",
            "X-Client-Metadata",
            "x-client-*",
            "*",
            "x client",
            "x:client",
            "x/client",
            "x\r\nclient",
            "x\tclient",
            "x-client-\u{7f}",
            "x-cliënt",
            "authorization",
            "proxy-authorization",
            "www-authenticate",
            "proxy-authenticate",
            "authentication-info",
            "proxy-authentication-info",
            "cookie",
            "cookie2",
            "set-cookie",
            "set-cookie2",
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
        ] {
            let mut profile = provider("alpha");
            profile.channels[0].client_header_names.insert(name.into());
            assert!(!profile.channels[0].allows_client_header(name), "{name:?}");
            assert_eq!(
                validate_descriptor(&manifest("alpha", VendorKind::Dedicated, vec![profile])),
                Err(DescriptorError::InvalidClientHeaderName {
                    channel: "default".into(),
                    name: name.into(),
                }),
                "{name:?}",
            );
        }
    }

    #[test]
    fn egress_shape_declarations_are_optional_bounded_and_unique() {
        let mut descriptor = manifest("alpha", VendorKind::Dedicated, vec![provider("alpha")]);
        let shape: stravia_vendor_sdk::net::EgressShape =
            serde_json::from_str(r#"{"name":"example-1","revision":1,"tls":{}}"#).unwrap();
        descriptor.egress_shapes.push(shape.clone());
        assert_eq!(validate_descriptor(&descriptor), Ok(()));
        descriptor.egress_shapes.push(shape.clone());
        assert_eq!(
            validate_descriptor(&descriptor),
            Err(DescriptorError::DuplicateEgressShape("example-1".into()))
        );
        descriptor.egress_shapes.pop();
        for name in ["", "Upper", "plugin:example", "foo_bar", "a.b"] {
            descriptor.egress_shapes[0].name = name.into();
            assert_eq!(
                validate_descriptor(&descriptor),
                Err(DescriptorError::InvalidEgressShapeName(name.into()))
            );
        }
        descriptor.egress_shapes = vec![shape; MAX_EGRESS_SHAPES + 1];
        assert_eq!(
            validate_descriptor(&descriptor),
            Err(DescriptorError::TooManyEgressShapes)
        );
    }

    #[test]
    fn provider_icon_rejects_empty_and_non_svg_payloads() {
        for payload in [
            "",
            " \n",
            "<html/>",
            "<?xml version=\"1.0\"?><html/>",
            "<svg-script/>",
            "<svg",
        ] {
            let mut profile = provider("alpha");
            profile.icon_svg = Some(payload.into());
            assert_eq!(
                validate_descriptor(&manifest("alpha", VendorKind::Dedicated, vec![profile])),
                Err(DescriptorError::InvalidProviderIcon("alpha".into()))
            );
        }
    }

    #[test]
    fn dedicated_icons_must_fit_the_catalog_before_installation() {
        for (id, kind, kib, allowed) in [
            ("alpha", VendorKind::Dedicated, 32, true),
            ("alpha", VendorKind::Dedicated, 33, false),
            ("base", VendorKind::Fallback, 33, true),
        ] {
            let mut profile = provider("alpha");
            profile.icon_svg = Some(format!(
                "<svg>{}</svg>",
                " ".repeat(kib * 1024 - "<svg></svg>".len())
            ));
            let result = validate_descriptor(&manifest(id, kind, vec![profile]));
            assert_eq!(result.is_ok(), allowed, "{id} {kib} KiB: {result:?}");
            if !allowed {
                assert!(result.unwrap_err().to_string().contains("32 KiB"));
            }
        }
    }

    #[test]
    fn provider_icon_accepts_svg_and_enforces_the_byte_limit() {
        let mut profile = provider("alpha");
        profile.icon_svg = Some(" \n<?xml version=\"1.0\"?>\n<svg/>".into());
        assert!(
            validate_descriptor(&manifest(
                "alpha",
                VendorKind::Dedicated,
                vec![profile.clone()],
            ))
            .is_ok()
        );
        let mut svg = String::from("<svg>");
        svg.extend(std::iter::repeat_n(
            ' ',
            MAX_RUNTIME_ICON_BYTES - "<svg></svg>".len(),
        ));
        svg.push_str("</svg>");
        profile.icon_svg = Some(svg.clone());
        assert!(
            validate_descriptor(&manifest(
                "base",
                VendorKind::Fallback,
                vec![profile.clone()],
            ))
            .is_ok()
        );
        svg.push(' ');
        profile.icon_svg = Some(svg);
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![profile])),
            Err(DescriptorError::ProviderIconTooLarge("alpha".into()))
        );
    }

    #[test]
    fn rejects_manifests_that_violate_package_profile_identity() {
        assert_eq!(
            validate_descriptor(&manifest(
                "not-base",
                VendorKind::Fallback,
                vec![provider("alpha")]
            )),
            Err(DescriptorError::InvalidFallbackVendorId)
        );
        assert_eq!(
            validate_descriptor(&manifest(
                "alpha",
                VendorKind::Dedicated,
                vec![provider("beta")]
            )),
            Err(DescriptorError::InvalidDedicatedProvider)
        );
        assert_eq!(
            validate_descriptor(&manifest(
                "base",
                VendorKind::Dedicated,
                vec![provider("base")]
            )),
            Err(DescriptorError::InvalidDedicatedProvider)
        );
        assert_eq!(
            validate_descriptor(&manifest(
                "base",
                VendorKind::Fallback,
                vec![provider("alpha"), provider("alpha")],
            )),
            Err(DescriptorError::DuplicateProvider("alpha".into()))
        );
    }

    #[test]
    fn channel_default_models_source_accepts_only_catalog() {
        let mut valid = provider("alpha");
        valid.channels[0].default_models_source = Some(DefaultModelsSource::Catalog);
        valid.channels[0].consumes_catalog_models = true;
        let descriptor = manifest("base", VendorKind::Fallback, vec![valid]);
        assert!(validate_descriptor(&descriptor).is_ok());

        let mut invalid = serde_json::to_value(descriptor).expect("descriptor JSON");
        invalid["providers"][0]["channels"][0]["default_models_source"] =
            serde_json::json!("https://inventory.test/models");
        assert!(serde_json::from_value::<VendorDescriptor>(invalid).is_err());
    }

    #[test]
    fn catalog_default_requires_consuming_injected_models() {
        let mut invalid = provider("alpha");
        invalid.channels[0].default_models_source = Some(DefaultModelsSource::Catalog);
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![invalid])),
            Err(DescriptorError::CatalogDefaultWithoutConsumption(
                "default".into()
            ))
        );
    }

    #[test]
    fn protocol_condition_is_distinct_from_unknown_configuration_fields() {
        let mut profile = provider("alpha");
        profile.config_fields.push(
            serde_json::from_value(serde_json::json!({
                "key": "reasoning_field",
                "label": {"en-US": "Reasoning field"},
                "kind": {"type": "string"},
                "visible_when": {"field": "$protocol", "equals": "test"}
            }))
            .unwrap(),
        );
        assert_eq!(validate_provider(&profile), Ok(()));

        profile.config_fields[0]
            .visible_when
            .as_mut()
            .unwrap()
            .field = "unknown".into();
        assert_eq!(
            validate_provider(&profile),
            Err(DescriptorError::UnknownConditionField("unknown".into()))
        );
    }

    #[test]
    fn config_groups_require_unique_ids_and_resolved_field_references() {
        let mut valid = provider("alpha");
        valid.config_groups.push(ConfigGroup {
            id: "account".into(),
            label: LocalizedText::english("Account"),
            generator: None,
        });
        valid.config_fields.push(ConfigField {
            key: "token".into(),
            label: LocalizedText::english("Token"),
            description: None,
            kind: ConfigFieldKind::String { multiline: false },
            required: false,
            default_json: None,
            group: Some("account".into()),
            secret: true,
            min: None,
            max: None,
            max_length: None,
            pattern: None,
            visible_when: None,
        });
        assert!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![valid.clone()],))
                .is_ok()
        );

        valid.config_groups.push(ConfigGroup {
            id: "account".into(),
            label: LocalizedText::english("Another account"),
            generator: None,
        });
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![valid.clone()])),
            Err(DescriptorError::DuplicateConfigGroup("account".into()))
        );
        valid.config_groups.pop();
        valid.config_groups[0].id = "Bad Group".into();
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![valid.clone()])),
            Err(DescriptorError::InvalidConfigGroupId("Bad Group".into()))
        );
        valid.config_groups[0].id = "account".into();
        valid.config_fields[0].group = Some("missing".into());
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![valid])),
            Err(DescriptorError::UnknownConfigGroup("missing".into()))
        );
    }

    #[test]
    fn config_group_generator_placeholders_must_target_group_fields_with_valid_items() {
        let mut valid = provider("alpha");
        valid.config_fields.push(ConfigField {
            key: "prompt".into(),
            label: LocalizedText::english("Prompt"),
            description: None,
            kind: ConfigFieldKind::String { multiline: false },
            required: false,
            default_json: None,
            group: Some("profile".into()),
            secret: false,
            min: None,
            max: None,
            max_length: None,
            pattern: None,
            visible_when: None,
        });
        valid.config_groups.push(ConfigGroup {
            id: "profile".into(),
            label: LocalizedText::english("Profile"),
            generator: Some(stravia_vendor_sdk::ConfigGroupGenerator {
                label: LocalizedText::english("Generate"),
                description: None,
                prompt: "Generate a profile".into(),
                placeholders: vec![stravia_vendor_sdk::ConfigGroupGeneratorPlaceholder {
                    field: "prompt".into(),
                    token: "{{tools}}".into(),
                    items: vec!["read_file".into(), "edit_file".into()],
                    separators: vec![", ".into(), " | ".into()],
                }],
                ignore_ui_locale: false,
                style_hints: Vec::new(),
            }),
        });
        assert!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![valid.clone()]))
                .is_ok()
        );

        let mut bad_field = valid.clone();
        bad_field.config_groups[0]
            .generator
            .as_mut()
            .unwrap()
            .placeholders[0]
            .field = "missing".into();
        assert_eq!(
            validate_descriptor(&manifest("base", VendorKind::Fallback, vec![bad_field])),
            Err(DescriptorError::InvalidConfigGroupGeneratorPlaceholder(
                "profile".into()
            ))
        );

        let mut empty_separators = valid.clone();
        empty_separators.config_groups[0]
            .generator
            .as_mut()
            .unwrap()
            .placeholders[0]
            .separators
            .clear();
        assert_eq!(
            validate_descriptor(&manifest(
                "base",
                VendorKind::Fallback,
                vec![empty_separators]
            )),
            Err(DescriptorError::InvalidConfigGroupGeneratorPlaceholder(
                "profile".into()
            ))
        );

        let mut newline_in_single_line = valid.clone();
        newline_in_single_line.config_groups[0]
            .generator
            .as_mut()
            .unwrap()
            .placeholders[0]
            .separators = vec!["\n".into()];
        assert_eq!(
            validate_descriptor(&manifest(
                "base",
                VendorKind::Fallback,
                vec![newline_in_single_line]
            )),
            Err(DescriptorError::InvalidConfigGroupGeneratorPlaceholder(
                "profile".into()
            ))
        );
    }

    #[test]
    fn channel_catalog_id_is_validated_like_provider_catalog_id() {
        let mut valid = provider("acme");
        valid.channels[0].catalog_id = Some("google".into());
        assert!(validate_descriptor(&manifest("acme", VendorKind::Dedicated, vec![valid])).is_ok());

        let mut invalid = provider("acme");
        invalid.channels[0].catalog_id = Some("Google/Bad".into());
        assert_eq!(
            validate_descriptor(&manifest("acme", VendorKind::Dedicated, vec![invalid])),
            Err(DescriptorError::InvalidCatalogId("Google/Bad".into()))
        );
    }
}
