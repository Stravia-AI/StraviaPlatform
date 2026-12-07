use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stravia_vendor_sdk::{
    ConfigField, ConfigFieldKind, LocalizedText, ProviderDescriptor, ValidationIssue,
};

use crate::plugin::permissions::resolve_permissions;

mod messages {
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderNetworkPermission {
    pub origin: String,
    pub configuration_field: Option<String>,
    pub connection_scoped: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfigurationPreviewInput {
    #[serde(default)]
    pub provider_id: Option<String>,
    pub vendor_id: String,
    pub channel: String,
    #[serde(default)]
    pub protocol: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default)]
    pub credentials: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderConfigurationPreview {
    pub base_url: String,
    pub issues: Vec<ValidationIssue>,
    pub network_permissions: Vec<ProviderNetworkPermission>,
}

pub(super) fn require_descriptor(
    plugins: &crate::plugin::manager::VendorPlugins,
    vendor_id: &str,
) -> anyhow::Result<ProviderDescriptor> {
    let vendor_id = vendor_id.trim();
    anyhow::ensure!(!vendor_id.is_empty(), "provider vendor is required");
    plugins
        .descriptor(vendor_id)
        .map_err(|_| anyhow::anyhow!("Vendor `{vendor_id}` is not installed"))
}

pub(super) struct NormalizedConfiguration {
    pub(super) options: BTreeMap<String, Value>,
    pub(super) credentials: BTreeMap<String, Value>,
    pub(super) issues: Vec<ValidationIssue>,
}

pub(super) fn validate_configuration_fields(
    descriptor: &ProviderDescriptor,
    protocol: &str,
    mut options: BTreeMap<String, Value>,
    credentials: BTreeMap<String, Value>,
) -> anyhow::Result<NormalizedConfiguration> {
    for key in options.keys() {
        let field = descriptor
            .config_fields
            .iter()
            .find(|field| field.key == *key)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Vendor `{}` does not declare configuration field `{key}`",
                    descriptor.provider_id
                )
            })?;
        anyhow::ensure!(
            !field.secret,
            "Secret configuration field `{key}` must not be stored in vendor_options"
        );
    }
    for key in credentials.keys() {
        let field = descriptor
            .config_fields
            .iter()
            .find(|field| field.key == *key)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Vendor `{}` does not declare credential field `{key}`",
                    descriptor.provider_id
                )
            })?;
        anyhow::ensure!(
            field.secret,
            "Non-secret configuration field `{key}` must be stored in vendor_options"
        );
    }

    for field in &descriptor.config_fields {
        if !field.secret
            && !options.contains_key(&field.key)
            && let Some(default) = &field.default_json
        {
            options.insert(field.key.clone(), default.clone());
        }
    }

    let merged = descriptor
        .config_fields
        .iter()
        .filter_map(|field| {
            options
                .get(&field.key)
                .cloned()
                .or_else(|| credentials.get(&field.key).cloned())
                .map(|value| (field.key.clone(), value))
        })
        .collect::<BTreeMap<_, _>>();

    let mut issues = Vec::new();
    for field in &descriptor.config_fields {
        let active = field.is_active(&descriptor.config_fields, &merged, Some(protocol));
        let value = merged.get(&field.key);
        if active && field.required && value.is_none_or(empty_value) {
            issues.push(ValidationIssue {
                field: Some(field.key.clone()),
                code: "required".into(),
                message: messages::config_required(&field.key),
            });
            continue;
        }
        if let Some(value) = value
            && let Err(error) = validate_field_value(field, value)
        {
            issues.push(ValidationIssue {
                field: Some(field.key.clone()),
                code: "invalid_value".into(),
                message: error,
            });
        }
    }

    Ok(NormalizedConfiguration {
        options,
        credentials,
        issues,
    })
}

pub(super) fn validate_persisted_configuration_fields(
    descriptor: &ProviderDescriptor,
    protocol: &str,
    mut options: Map<String, Value>,
    credentials: BTreeMap<String, Value>,
    allow_missing_secrets: bool,
) -> anyhow::Result<(Map<String, Value>, BTreeMap<String, Value>)> {
    if descriptor.provider_id == crate::antigravity_acp::ANTIGRAVITY_VENDOR_ID {
        crate::antigravity_acp::upgrade_antigravity_vendor_options(&mut options);
    }
    let credentials_json = credentials.clone();
    let mut relaxed;
    let descriptor = if allow_missing_secrets {
        relaxed = descriptor.clone();
        for field in &mut relaxed.config_fields {
            if field.secret {
                field.required = false;
            }
        }
        &relaxed
    } else {
        descriptor
    };
    let NormalizedConfiguration {
        options, issues, ..
    } = validate_configuration_fields(
        descriptor,
        protocol,
        options.into_iter().collect(),
        credentials_json,
    )?;
    anyhow::ensure!(
        issues.is_empty(),
        "vendor configuration validation failed: {}",
        serde_json::to_string(&issues)?
    );
    Ok((options.into_iter().collect(), credentials))
}

fn empty_value(value: &Value) -> bool {
    value.as_str().is_some_and(|value| value.trim().is_empty())
}

fn validate_field_value(field: &ConfigField, value: &Value) -> Result<(), LocalizedText> {
    let number = match &field.kind {
        ConfigFieldKind::Bool => {
            if !value.is_boolean() {
                return Err(messages::config_boolean(&field.key));
            }
            None
        }
        ConfigFieldKind::String { .. } => {
            let value = value
                .as_str()
                .ok_or_else(|| messages::config_string(&field.key))?;
            if let Some(max_length) = field.max_length
                && value.chars().count() > max_length as usize
            {
                return Err(messages::config_max_length(
                    &field.key,
                    &max_length.to_string(),
                ));
            }
            if let Some(pattern) = &field.pattern
                && (field.required || !value.is_empty())
            {
                let regex = regex::Regex::new(pattern)
                    .map_err(|_| messages::config_invalid_pattern(&field.key))?;
                if !regex.is_match(value) {
                    return Err(messages::config_pattern(&field.key));
                }
            }
            None
        }
        ConfigFieldKind::Int => {
            if value.as_i64().is_none() && value.as_u64().is_none() {
                return Err(messages::config_integer(&field.key));
            }
            value.as_f64()
        }
        ConfigFieldKind::Decimal => {
            let number = value
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| messages::config_decimal(&field.key))?;
            Some(number)
        }
        ConfigFieldKind::Enum { options } => {
            let value = value
                .as_str()
                .ok_or_else(|| messages::config_enum_type(&field.key))?;
            if !options.iter().any(|option| option.value == value) {
                return Err(messages::config_enum_value(&field.key));
            }
            None
        }
    };
    if let Some(number) = number {
        if let Some(min) = field.min
            && number < min
        {
            return Err(messages::config_minimum(&field.key, &min.to_string()));
        }
        if let Some(max) = field.max
            && number > max
        {
            return Err(messages::config_maximum(&field.key, &max.to_string()));
        }
    }
    Ok(())
}

pub(super) fn validate_provider_base_url(value: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(value.trim())
        .map_err(|_| anyhow::anyhow!("Provider Base URL is invalid"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!(
            "Provider Base URL must contain only an HTTP(S) origin and optional base path"
        );
    }
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

pub(super) fn resolved_permissions(
    descriptor: &ProviderDescriptor,
    base_url: &str,
    options: &BTreeMap<String, Value>,
    credentials: &BTreeMap<String, Value>,
) -> anyhow::Result<Vec<ProviderNetworkPermission>> {
    resolve_permissions(descriptor, Some(base_url), None, None, options, credentials).map(
        |grants| {
            grants
                .into_iter()
                .map(|grant| ProviderNetworkPermission {
                    origin: grant.origin.to_string(),
                    configuration_field: grant.configuration_field,
                    connection_scoped: grant.connection_scoped,
                })
                .collect()
        },
    )
}

#[cfg(test)]
mod image_base_url_tests {
    use super::validate_provider_base_url;

    #[test]
    fn image_provider_base_url_rejects_credential_query_and_fragment_smuggling() {
        for value in [
            "https://user:secret@example.com/v1",
            "https://example.com/v1?api_key=secret",
            "https://example.com/v1#images",
        ] {
            assert!(validate_provider_base_url(value).is_err(), "{value}");
        }
        assert_eq!(
            validate_provider_base_url("https://example.com/base/v1/").unwrap(),
            "https://example.com/base/v1"
        );
    }

    #[test]
    fn optional_string_field_with_pattern_allows_empty_value() {
        use super::validate_field_value;
        use serde_json::json;
        use stravia_vendor_sdk::{ConfigField, ConfigFieldKind, LocalizedText};

        let mut field = ConfigField {
            key: "acp_workspace_dir".into(),
            label: LocalizedText::english("Workspace"),
            description: None,
            kind: ConfigFieldKind::String { multiline: false },
            required: false,
            default_json: None,
            pattern: Some(r"^/[^\r\n\x00]+$".into()),
            min: None,
            max: None,
            max_length: Some(512),
            secret: false,
            visible_when: None,
            group: None,
        };

        assert!(validate_field_value(&field, &json!("")).is_ok());
        assert!(validate_field_value(&field, &json!("/workspace")).is_ok());
        assert!(validate_field_value(&field, &json!("relative/path")).is_err());

        field.required = true;
        assert!(validate_field_value(&field, &json!("")).is_err());
    }

    #[test]
    fn antigravity_persisted_configuration_auto_randomizes_new_and_preserves_custom() {
        use super::validate_persisted_configuration_fields;
        use serde_json::{Map, json};
        use std::collections::{BTreeMap, BTreeSet};
        use stravia_vendor_sdk::{
            ConfigField, ConfigFieldKind, DataCompatibility, LocalizedText, NetworkDeclaration,
            ProviderDescriptor,
        };

        let make_str_field = |key: &str, multiline: bool, pattern: Option<&str>| ConfigField {
            key: key.into(),
            label: LocalizedText::english(key),
            description: None,
            kind: ConfigFieldKind::String { multiline },
            required: false,
            default_json: None,
            pattern: pattern.map(str::to_owned),
            min: None,
            max: None,
            max_length: Some(if multiline { 4000 } else { 500 }),
            secret: false,
            visible_when: None,
            group: Some("acp_prompt".into()),
        };

        let descriptor = ProviderDescriptor {
            provider_id: "antigravity".into(),
            catalog_id: None,
            icon_svg: None,
            display_name: "Antigravity".into(),
            description: None,
            channels: Vec::new(),
            capabilities: BTreeSet::new(),
            config_groups: Vec::new(),
            network: NetworkDeclaration::default(),
            data_compat: DataCompatibility::default(),
            website: None,
            implementation: None,
            config_fields: vec![
                ConfigField {
                    key: "system_prompt_prefix".into(),
                    label: LocalizedText::english("Prefix"),
                    description: None,
                    kind: ConfigFieldKind::Bool,
                    required: false,
                    default_json: Some(json!(true)),
                    pattern: None,
                    min: None,
                    max: None,
                    max_length: None,
                    secret: false,
                    visible_when: None,
                    group: None,
                },
                make_str_field("acp_workspace_dir", false, Some(r"^/[^\r\n\x00]+$")),
                make_str_field("acp_app_data_dir", false, Some(r"^/[^\r\n\x00]+$")),
                make_str_field("acp_append_prompt", true, None),
                make_str_field("acp_system_prompt_ack", false, None),
            ],
        };

        // 1. New connection with empty options gets valid randomized English ACP config.
        let (first, _) = validate_persisted_configuration_fields(
            &descriptor,
            "google-gemini",
            Map::new(),
            BTreeMap::new(),
            true,
        )
        .unwrap();
        let first_map: BTreeMap<String, serde_json::Value> = first.into_iter().collect();
        crate::antigravity_acp::validate_acp_generated_values(&first_map).unwrap();

        // 2. Saving an already-upgraded custom config preserves every field verbatim.
        let (saved_again, _) = validate_persisted_configuration_fields(
            &descriptor,
            "google-gemini",
            first_map.clone().into_iter().collect(),
            BTreeMap::new(),
            true,
        )
        .unwrap();
        assert_eq!(
            saved_again["acp_workspace_dir"],
            first_map["acp_workspace_dir"]
        );
        assert_eq!(
            saved_again["acp_app_data_dir"],
            first_map["acp_app_data_dir"]
        );
        assert_eq!(
            saved_again["acp_append_prompt"],
            first_map["acp_append_prompt"]
        );
        assert_eq!(
            saved_again["acp_system_prompt_ack"],
            first_map["acp_system_prompt_ack"]
        );

        // 3. Legacy Chinese / placeholder config auto-upgrades while preserving valid paths.
        let mut legacy = Map::new();
        legacy.insert("acp_workspace_dir".into(), json!("/home/kept/work/repo"));
        legacy.insert(
            "acp_app_data_dir".into(),
            json!("/home/kept/.gemini/antigravity-cli"),
        );
        legacy.insert(
            "acp_append_prompt".into(),
            json!("禁止调用 Antigravity 内置工具：{{builtin_tools}}"),
        );
        legacy.insert(
            "acp_system_prompt_ack".into(),
            json!("收到，我会使用该提示词作为系统提示。"),
        );
        let (upgraded, _) = validate_persisted_configuration_fields(
            &descriptor,
            "google-gemini",
            legacy,
            BTreeMap::new(),
            true,
        )
        .unwrap();
        assert_eq!(upgraded["acp_workspace_dir"], json!("/home/kept/work/repo"));
        assert_eq!(
            upgraded["acp_app_data_dir"],
            json!("/home/kept/.gemini/antigravity-cli")
        );
        let upgraded_map: BTreeMap<String, serde_json::Value> = upgraded.into_iter().collect();
        crate::antigravity_acp::validate_acp_generated_values(&upgraded_map).unwrap();
    }
}
