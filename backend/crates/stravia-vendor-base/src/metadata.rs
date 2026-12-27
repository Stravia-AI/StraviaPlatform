use std::collections::BTreeSet;

use serde_json::Value;
use stravia_vendor_sdk::{
    Capability, ChannelDescriptor, ConfigField, ConfigFieldKind, ConfigGroup, DataCompatibility,
    LocalizedText, NetworkDeclaration, OriginDeclaration, ProviderDescriptor,
};

type CustomProtocol = (&'static str, fn() -> LocalizedText);

/// Selectable egress protocols merged into the `custom` profile. Values are
/// protocol aliases, not endpoint IDs; `common::endpoint` resolves them.
pub(crate) const CUSTOM_PROTOCOLS: &[CustomProtocol] = &[
    (
        "openai-compatible",
        crate::messages::protocol_openai_compatible,
    ),
    ("open-responses", crate::messages::protocol_open_responses),
    (
        "anthropic-messages",
        crate::messages::protocol_anthropic_messages,
    ),
    ("google-gemini", crate::messages::protocol_gemini),
];

/// Provider ids whose model discovery always resolves through a live account
/// or channel-curated request; they never consume the host-injected
/// `catalog_models` scope. `generic::explicit_discovery` applies the same
/// carve-out when a legacy connection still carries the catalog marker.
pub(crate) const ACCOUNT_DISCOVERY_PROVIDER_IDS: &[&str] = &[
    "openai",
    "anthropic",
    "google",
    "ollama",
    "openrouter",
    "xai",
    "google-vertex",
];

#[derive(Debug, Clone, Copy)]
pub(crate) struct BundledCatalogProfile {
    pub(crate) id: &'static str,
    pub(crate) npm: &'static str,
    pub(crate) name: &'static str,
    pub(crate) api: Option<&'static str>,
}

include!(concat!(env!("OUT_DIR"), "/catalog_profiles.rs"));

pub(crate) fn bundled_catalog_profiles() -> &'static [BundledCatalogProfile] {
    BUNDLED_CATALOG_PROFILES
}

pub(crate) fn bundled_catalog_profile(provider_id: &str) -> Option<&'static BundledCatalogProfile> {
    BUNDLED_CATALOG_PROFILES
        .binary_search_by(|profile| profile.id.cmp(provider_id))
        .ok()
        .map(|index| &BUNDLED_CATALOG_PROFILES[index])
}

pub const CATALOG_VENDOR_IDS: &[&str] = &[
    "aihubmix",
    "alibaba",
    "alibaba-cn",
    "alibaba-coding-plan",
    "alibaba-coding-plan-cn",
    "alibaba-token-plan",
    "alibaba-token-plan-cn",
    "amazon-bedrock",
    "anthropic",
    "azure",
    "baseten",
    "cerebras",
    "cloudflare-ai-gateway",
    "cohere",
    "command-code",
    "custom",
    "deepinfra",
    "devin",
    "gateway",
    "gitlab",
    "google",
    "google-vertex",
    "google-vertex-anthropic",
    "groq",
    "lilac",
    "merge-gateway",
    "mistral",
    "nvidia",
    "ollama",
    "openai",
    "openai-compatible",
    "opencode",
    "openrouter",
    "perplexity",
    "qvac",
    "salad-cloud",
    "sap-ai-core",
    "togetherai",
    "venice",
    "vercel",
    "watsonx",
    "xai",
    "xiaomi",
    "xiaomi-token-plan-ams",
    "xiaomi-token-plan-cn",
    "xiaomi-token-plan-sgp",
    "zai",
    "zhipuai",
];

pub(crate) fn descriptor(vendor_id: &str) -> Option<ProviderDescriptor> {
    let (display_name, channels, fields, network) = match vendor_id {
        "alibaba" => standard(
            "Alibaba",
            Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
        ),
        "alibaba-cn" => standard(
            "Alibaba (China)",
            Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        ),
        "alibaba-coding-plan" => standard(
            "Alibaba Coding Plan",
            Some("https://coding-intl.dashscope.aliyuncs.com/v1"),
        ),
        "alibaba-coding-plan-cn" => standard(
            "Alibaba Coding Plan (China)",
            Some("https://coding.dashscope.aliyuncs.com/v1"),
        ),
        "alibaba-token-plan" => standard(
            "Alibaba Token Plan",
            Some("https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"),
        ),
        "alibaba-token-plan-cn" => standard(
            "Alibaba Token Plan (China)",
            Some("https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"),
        ),
        "aihubmix" => standard("AIHubMix", Some("https://aihubmix.com/v1")),
        "baseten" => standard("Baseten", Some("https://inference.baseten.co/v1")),
        "cerebras" => standard("Cerebras", Some("https://api.cerebras.ai/v1")),
        "custom" => custom_standard(),
        "deepinfra" => standard("DeepInfra", Some("https://api.deepinfra.com/v1/openai")),
        "deepseek" => (
            "DeepSeek",
            vec![channel(
                "default",
                Some("openai-compatible"),
                Some("https://api.deepseek.com"),
                inference_capabilities(true, false),
            )],
            vec![optional_api_key()],
            NetworkDeclaration {
                extra_origins: vec![origin("https", "api.deepseek.com")],
                ..NetworkDeclaration::default()
            },
        ),
        "groq" => standard("Groq", Some("https://api.groq.com/openai/v1")),
        "lilac" => standard("Lilac", Some("https://api.getlilac.com/v1")),
        "merge-gateway" => standard(
            "Merge Gateway",
            Some("https://api-gateway.merge.dev/v1/ai-sdk"),
        ),
        "mistral" => standard("Mistral AI", Some("https://api.mistral.ai/v1")),
        "nvidia" => standard("Nvidia", Some("https://integrate.api.nvidia.com/v1")),
        "opencode" => standard(
            "OpenCode Zen",
            Some("https://opencode.ai/inference/openai/v1"),
        ),
        "perplexity" => standard("Perplexity", Some("https://api.perplexity.ai")),
        "qvac" => standard("Qvac", Some("http://127.0.0.1:11435/v1")),
        "salad-cloud" => standard("SaladCloud", Some("https://ai.salad.cloud/v1")),
        "togetherai" => standard("Together AI", Some("https://api.together.xyz/v1")),
        "venice" => standard("Venice AI", Some("https://api.venice.ai/api/v1")),
        "vercel" => standard("v0", Some("https://api.v0.dev/v1")),
        "openai-compatible" => standard("OpenAI Compatible", None),
        "cohere" => codec_vendor(
            "Cohere",
            "cohere-chat",
            Some("https://api.cohere.com/v2"),
            vec![optional_api_key()],
        ),
        "gateway" => codec_vendor(
            "Vercel AI Gateway",
            "gateway-language-model",
            Some("https://ai-gateway.vercel.sh/v4/ai"),
            vec![optional_api_key()],
        ),
        "google" => codec_vendor(
            "Google",
            "google-gemini",
            Some("https://generativelanguage.googleapis.com"),
            vec![optional_api_key()],
        ),
        "ollama" => (
            "Ollama",
            vec![channel(
                "default",
                Some("openai-compatible"),
                Some("http://127.0.0.1:11434/v1"),
                inference_capabilities(false, false),
            )],
            vec![optional_api_key()],
            NetworkDeclaration::default(),
        ),
        "openrouter" => (
            "OpenRouter",
            vec![channel(
                "default",
                Some("openai-compatible"),
                Some("https://openrouter.ai/api/v1"),
                inference_capabilities(false, false),
            )],
            vec![
                optional_api_key(),
                string_field(
                    "httpReferer",
                    crate::messages::app_referer_url(),
                    false,
                    false,
                ),
                string_field("xTitle", crate::messages::app_title(), false, false),
            ],
            NetworkDeclaration::default(),
        ),
        "cloudflare-ai-gateway" => (
            "Cloudflare AI Gateway",
            vec![channel("default", Some("openai-compatible"), None, {
                let mut capabilities = inference_capabilities(false, false);
                capabilities.insert(Capability::ConfigValidation);
                capabilities
            })],
            vec![
                string_field(
                    "apiToken",
                    crate::messages::ai_gateway_api_token(),
                    true,
                    true,
                ),
                string_field(
                    "accountId",
                    crate::messages::cloudflare_account_id(),
                    false,
                    true,
                ),
                string_field("gatewayId", crate::messages::gateway_id(), false, true),
            ],
            NetworkDeclaration {
                extra_origins: vec![origin("https", "gateway.ai.cloudflare.com")],
                ..NetworkDeclaration::default()
            },
        ),
        // Usage limits are served from the connection's own base URL; the
        // extra origin covers the fixed default when no URL is saved.
        "cline-pass" => monitored_vendor(
            "Cline Pass",
            "openai-compatible",
            "https://api.cline.bot/api/v1",
            &["api.cline.bot"],
        ),
        "github-copilot" => monitored_vendor(
            "GitHub Copilot",
            "openai-compatible",
            "https://api.githubcopilot.com",
            &["api.github.com"],
        ),
        "kimi-for-coding" => monitored_vendor(
            "Kimi for Coding",
            "anthropic-messages",
            "https://api.kimi.com/coding/v1",
            &["api.kimi.com"],
        ),
        "nano-gpt" => monitored_vendor(
            "NanoGPT",
            "openai-compatible",
            "https://nano-gpt.com/api/v1",
            &["nano-gpt.com"],
        ),
        "zai-coding-plan" => monitored_vendor(
            "Z.ai Coding Plan",
            "openai-compatible",
            "https://api.z.ai/api/coding/paas/v4",
            &["api.z.ai"],
        ),
        "zhipuai-coding-plan" => monitored_vendor(
            "Zhipu AI Coding Plan",
            "openai-compatible",
            "https://open.bigmodel.cn/api/coding/paas/v4",
            &["open.bigmodel.cn"],
        ),
        "minimax-coding-plan" => monitored_vendor(
            "MiniMax Coding Plan",
            "anthropic-messages",
            "https://api.minimax.io/anthropic/v1",
            &["api.minimax.io"],
        ),
        "minimax-cn-coding-plan" => monitored_vendor(
            "MiniMax CN Coding Plan",
            "anthropic-messages",
            "https://api.minimax.cn/anthropic/v1",
            &["api.minimax.cn", "api.minimaxi.com"],
        ),
        "wafer.ai" => monitored_vendor(
            "Wafer AI",
            "openai-compatible",
            "https://pass.wafer.ai/v1",
            &["pass.wafer.ai"],
        ),
        "opencode-go" => monitored_vendor(
            "OpenCode Go",
            "openai-compatible",
            "https://opencode.ai/inference/go/openai/v1",
            &["opencode.ai"],
        ),
        "crof" => monitored_vendor(
            "Crof",
            "openai-compatible",
            "https://crof.ai/v1",
            &["crof.ai"],
        ),
        "neuralwatt" => monitored_vendor(
            "NeuralWatt",
            "openai-compatible",
            "https://api.neuralwatt.com/v1",
            &["api.neuralwatt.com"],
        ),
        "xiaomi" => standard("Xiaomi", Some("https://api.xiaomimimo.com/v1")),
        "xiaomi-token-plan-sgp" => standard(
            "Xiaomi Token Plan (Singapore)",
            Some("https://token-plan-sgp.xiaomimimo.com/v1"),
        ),
        "xiaomi-token-plan-cn" => standard(
            "Xiaomi Token Plan (China)",
            Some("https://token-plan-cn.xiaomimimo.com/v1"),
        ),
        "xiaomi-token-plan-ams" => standard(
            "Xiaomi Token Plan (Europe)",
            Some("https://token-plan-ams.xiaomimimo.com/v1"),
        ),
        "zai" => standard("Z.AI", Some("https://api.z.ai/api/paas/v4")),
        "zhipuai" => standard("Zhipu AI", Some("https://open.bigmodel.cn/api/paas/v4")),
        "xai" => {
            let mut descriptor = standard("xAI", Some("https://api.x.ai/v1"));
            descriptor.1[0].capabilities.insert(Capability::Compact);
            descriptor
        }
        _ => return None,
    };
    let capabilities = channels
        .iter()
        .flat_map(|channel| channel.capabilities.iter().copied())
        .collect();
    Some(ProviderDescriptor {
        provider_id: vendor_id.to_owned(),
        icon_svg: None,
        image_reference_limits: Default::default(),
        default_image_reference_limit: None,
        supports_transparent_image_background: false,
        catalog_id: CATALOG_VENDOR_IDS
            .contains(&vendor_id)
            .then(|| vendor_id.to_owned()),
        display_name: display_name.to_owned(),
        description: Some(format!("Built-in {display_name} vendor component")),
        channels,
        capabilities,
        website: None,
        implementation: None,
        config_groups: config_groups(&fields),
        config_fields: fields,
        network,
        data_compat: DataCompatibility::default(),
    })
}

/// Derives a Provider Profile from a Provider Catalog index entry. Entries
/// are candidates, not capability declarations: only entries mapping to an
/// implemented protocol/auth shape produce a profile; anything else returns
/// `None` so the caller can drop the entry.
fn supported_catalog_npm_package(package: &str) -> bool {
    matches!(
        package,
        "@ai-sdk/openai"
            | "@ai-sdk/openai-compatible"
            | "@ai-sdk/anthropic"
            | "@ai-sdk/google"
            | "@ai-sdk/xai"
            | "@ai-sdk/azure"
            | "@ai-sdk/groq"
            | "@ai-sdk/cerebras"
            | "@ai-sdk/togetherai"
            | "@ai-sdk/mistral"
            | "@ai-sdk/deepinfra"
            | "@ai-sdk/perplexity"
            | "@ai-sdk/gateway"
            | "@ai-sdk/vercel"
            | "@ai-sdk/google-vertex"
            | "@ai-sdk/google-vertex/anthropic"
            | "@ai-sdk/amazon-bedrock"
            | "@ai-sdk/cohere"
            | "@openrouter/ai-sdk-provider"
            | "watsonx-ai-provider"
            | "venice-ai-sdk-provider"
            | "@aihubmix/ai-sdk-provider"
            | "@jerome-benoit/sap-ai-provider-v2"
            | "@qvac/ai-sdk-provider"
            | "@saladtechnologies-oss/ai-sdk-provider"
            | "ai-gateway-provider"
            | "gitlab-ai-provider"
            | "merge-gateway-ai-sdk-provider"
    )
}

pub(crate) fn catalog_profile_descriptor(
    id: &str,
    name: &str,
    npm: &str,
    api: Option<&str>,
) -> Option<ProviderDescriptor> {
    let mut descriptor = match npm {
        "@ai-sdk/gateway" => crate::provider_descriptor("gateway"),
        "@ai-sdk/vercel" => crate::provider_descriptor("vercel"),
        // A branded id may only borrow an internal profile when the package is
        // one the contract's shared catalog table maps; an unmapped `npm` must
        // not smuggle a profile the host cannot resolve to a catalog adapter.
        _ if supported_catalog_npm_package(npm) => crate::provider_descriptor(id),
        _ => None,
    }
    .or_else(|| match npm {
        "@ai-sdk/openai" => crate::provider_descriptor("openai"),
        "@ai-sdk/anthropic" => crate::provider_descriptor("anthropic"),
        "@ai-sdk/azure" => crate::provider_descriptor("azure"),
        "@ai-sdk/openai-compatible" => Some(compatible_catalog_descriptor(
            id,
            name,
            api,
            "openai-compatible",
            None,
        )),
        _ => None,
    })?;

    descriptor.provider_id = id.to_owned();
    descriptor.catalog_id = Some(id.to_owned());
    descriptor.display_name = name.to_owned();
    descriptor.description = Some(format!("Built-in {name} vendor component"));
    descriptor.implementation = Some(npm.to_owned());
    for channel in &mut descriptor.channels {
        if matches!(npm, "@ai-sdk/openai" | "@ai-sdk/azure")
            || matches!(id, "openai" | "azure" | "azure-cognitive-services")
        {
            channel.static_protocol = None;
        }
        if channel.id != "default" {
            continue;
        }
        if let Some(base_url) = api {
            channel.default_base_url = Some(base_url.to_owned());
        }
    }
    crate::minimax::configure_descriptor(&mut descriptor);
    crate::volcengine::configure_descriptor(&mut descriptor);
    crate::alibaba::configure_descriptor(&mut descriptor);
    Some(descriptor)
}

pub(crate) fn compatible_catalog_descriptor(
    id: &str,
    name: &str,
    api: Option<&str>,
    protocol: &str,
    fallback_base_url: Option<&str>,
) -> ProviderDescriptor {
    let mut capabilities = inference_capabilities(false, false);
    if protocol == "open-responses" {
        capabilities.insert(Capability::Compact);
    }
    let channels = vec![channel(
        "default",
        Some(protocol),
        api.or(fallback_base_url),
        capabilities.clone(),
    )];
    ProviderDescriptor {
        provider_id: id.to_owned(),
        icon_svg: None,
        image_reference_limits: Default::default(),
        default_image_reference_limit: None,
        supports_transparent_image_background: false,
        catalog_id: Some(id.to_owned()),
        display_name: name.to_owned(),
        description: Some(format!("Built-in {name} vendor component")),
        channels,
        capabilities,
        config_groups: vec![ConfigGroup {
            id: "credentials".into(),
            label: crate::messages::credentials_group(),
            generator: None,
        }],
        config_fields: vec![optional_api_key()],
        network: NetworkDeclaration::default(),
        data_compat: DataCompatibility::default(),
        website: None,
        implementation: None,
    }
}

fn monitored_vendor(
    display_name: &'static str,
    protocol: &'static str,
    default_base_url: &'static str,
    allowance_hosts: &[&str],
) -> (
    &'static str,
    Vec<ChannelDescriptor>,
    Vec<ConfigField>,
    NetworkDeclaration,
) {
    (
        display_name,
        vec![channel(
            "default",
            Some(protocol),
            Some(default_base_url),
            inference_capabilities(true, false),
        )],
        vec![optional_api_key()],
        NetworkDeclaration {
            extra_origins: allowance_hosts
                .iter()
                .map(|host| origin("https", host))
                .collect(),
            ..NetworkDeclaration::default()
        },
    )
}

fn custom_standard() -> (
    &'static str,
    Vec<ChannelDescriptor>,
    Vec<ConfigField>,
    NetworkDeclaration,
) {
    let mut descriptor = standard("Custom", None);
    descriptor.1[0].capabilities.insert(Capability::Compact);
    descriptor.1[0]
        .capabilities
        .insert(Capability::ConfigValidation);
    // The merged Custom profile owns the four selectable egress protocols the
    // retired `protocol-*` vendors used to expose as separate profiles.
    // The host also checks the selected egress before forwarding the tool.
    descriptor.1[0].inference_caps.responses_image_generation =
        stravia_vendor_sdk::CapabilitySupport::Supported;
    descriptor.1[0].protocols = CUSTOM_PROTOCOLS
        .iter()
        .map(|(value, label)| stravia_vendor_sdk::EnumOption {
            value: value.to_string(),
            label: label(),
        })
        .collect();
    let mut instructions = string_field(
        "mid_conversation_system",
        crate::messages::mid_conversation_system(),
        false,
        false,
    );
    instructions.kind = ConfigFieldKind::Enum {
        options: [
            ("auto", crate::messages::mid_conversation_auto()),
            ("native", crate::messages::mid_conversation_native()),
            (
                "user_reminder",
                crate::messages::mid_conversation_reminder(),
            ),
        ]
        .into_iter()
        .map(|(value, label)| stravia_vendor_sdk::EnumOption {
            value: value.into(),
            label,
        })
        .collect(),
    };
    instructions.description = Some(crate::messages::mid_conversation_description());
    instructions.group = Some("advanced".into());
    instructions.max_length = None;
    instructions.default_json = Some(Value::String("auto".into()));
    descriptor.2.push(instructions);
    let mut reasoning_field = string_field(
        "reasoning_field",
        crate::messages::reasoning_field(),
        false,
        false,
    );
    reasoning_field.description = Some(crate::messages::reasoning_field_description());
    reasoning_field.kind = ConfigFieldKind::Enum {
        options: vec![
            stravia_vendor_sdk::EnumOption {
                value: "protocol_default".into(),
                label: crate::messages::reasoning_field_protocol_default(),
            },
            stravia_vendor_sdk::EnumOption {
                value: "reasoning_content".into(),
                label: crate::messages::reasoning_field_reasoning_content(),
            },
            stravia_vendor_sdk::EnumOption {
                value: "reasoning".into(),
                label: crate::messages::reasoning_field_reasoning(),
            },
        ],
    };
    reasoning_field.default_json = Some(Value::String("protocol_default".into()));
    reasoning_field.group = Some("advanced".into());
    reasoning_field.max_length = None;
    reasoning_field.visible_when = Some(stravia_vendor_sdk::FieldCondition {
        field: stravia_vendor_sdk::FieldCondition::PROTOCOL_CONTEXT.into(),
        equals: Value::String("openai-compatible".into()),
    });
    descriptor.2.push(reasoning_field);
    descriptor.2.push(ConfigField {
        key: "ensure_reasoning_field".into(),
        label: crate::messages::ensure_reasoning_field(),
        description: Some(crate::messages::ensure_reasoning_field_description()),
        kind: ConfigFieldKind::Bool,
        required: false,
        default_json: Some(Value::Bool(false)),
        group: Some("advanced".into()),
        secret: false,
        min: None,
        max: None,
        max_length: None,
        pattern: None,
        visible_when: Some(stravia_vendor_sdk::FieldCondition {
            field: stravia_vendor_sdk::FieldCondition::PROTOCOL_CONTEXT.into(),
            equals: Value::String("openai-compatible".into()),
        }),
    });
    for (key, label, description, default) in [
        (
            "use_websocket",
            crate::messages::responses_use_websocket(),
            crate::messages::responses_use_websocket_description(),
            false,
        ),
        (
            "use_previous_response_id",
            crate::messages::responses_use_previous_response_id(),
            crate::messages::responses_use_previous_response_id_description(),
            true,
        ),
    ] {
        descriptor.2.push(ConfigField {
            key: key.into(),
            label,
            description: Some(description),
            kind: ConfigFieldKind::Bool,
            required: false,
            default_json: Some(Value::Bool(default)),
            group: Some("advanced".into()),
            secret: false,
            min: None,
            max: None,
            max_length: None,
            pattern: None,
            visible_when: Some(stravia_vendor_sdk::FieldCondition {
                field: stravia_vendor_sdk::FieldCondition::PROTOCOL_CONTEXT.into(),
                equals: Value::String("open-responses".into()),
            }),
        });
    }
    descriptor
}

fn standard(
    display_name: &'static str,
    default_base_url: Option<&'static str>,
) -> (
    &'static str,
    Vec<ChannelDescriptor>,
    Vec<ConfigField>,
    NetworkDeclaration,
) {
    codec_vendor(
        display_name,
        "openai-compatible",
        default_base_url,
        vec![optional_api_key()],
    )
}

fn codec_vendor(
    display_name: &'static str,
    protocol: &'static str,
    default_base_url: Option<&'static str>,
    fields: Vec<ConfigField>,
) -> (
    &'static str,
    Vec<ChannelDescriptor>,
    Vec<ConfigField>,
    NetworkDeclaration,
) {
    (
        display_name,
        vec![channel(
            "default",
            Some(protocol),
            default_base_url,
            inference_capabilities(false, false),
        )],
        fields,
        NetworkDeclaration::default(),
    )
}

fn inference_capabilities(allowance: bool, oauth: bool) -> BTreeSet<Capability> {
    let mut values = BTreeSet::from([Capability::Infer, Capability::ModelDiscovery]);
    if allowance {
        values.insert(Capability::Allowance);
    }
    if oauth {
        values.insert(Capability::AuthOauth);
    }
    values
}

fn channel(
    id: &str,
    protocol: Option<&str>,
    default_base_url: Option<&str>,
    capabilities: BTreeSet<Capability>,
) -> ChannelDescriptor {
    ChannelDescriptor {
        id: id.to_owned(),
        catalog_id: None,
        name: crate::messages::default_channel(),
        description: None,
        auth: None,
        protocol: protocol.map(str::to_owned),
        protocols: Vec::new(),
        static_protocol: Some(stravia_vendor_sdk::StaticProtocol::Configured),
        default_base_url: default_base_url.map(str::to_owned),
        default_models_source: None,
        consumes_catalog_models: false,
        capabilities,
        client_header_names: BTreeSet::new(),
        inference_caps: stravia_vendor_sdk::ChannelInferenceCaps::new(
            [],
            if protocol == Some("open-responses") {
                stravia_vendor_sdk::CapabilitySupport::Supported
            } else {
                stravia_vendor_sdk::CapabilitySupport::Unsupported
            },
        ),
        supports_native_agent_message: false,
        model_capabilities: BTreeSet::new(),
    }
}

fn optional_api_key() -> ConfigField {
    string_field("apiKey", crate::messages::api_key(), true, false)
}

fn string_field(key: &str, label: LocalizedText, secret: bool, required: bool) -> ConfigField {
    ConfigField {
        key: key.to_owned(),
        label,
        description: None,
        kind: ConfigFieldKind::String { multiline: false },
        required,
        default_json: None::<Value>,
        group: Some(if secret { "credentials" } else { "connection" }.to_owned()),
        secret,
        min: None,
        max: None,
        max_length: Some(16_384),
        pattern: None,
        visible_when: None,
    }
}

fn config_groups(fields: &[ConfigField]) -> Vec<ConfigGroup> {
    let mut groups = Vec::new();
    if fields
        .iter()
        .any(|field| field.group.as_deref() == Some("credentials"))
    {
        groups.push(ConfigGroup {
            id: "credentials".into(),
            label: crate::messages::credentials_group(),
            generator: None,
        });
    }
    if fields
        .iter()
        .any(|field| field.group.as_deref() == Some("connection"))
    {
        groups.push(ConfigGroup {
            id: "connection".into(),
            label: crate::messages::connection_group(),
            generator: None,
        });
    }
    if fields
        .iter()
        .any(|field| field.group.as_deref() == Some("advanced"))
    {
        groups.push(ConfigGroup {
            id: "advanced".into(),
            label: crate::messages::advanced_group(),
            generator: None,
        });
    }
    groups
}

fn origin(scheme: &str, host: &str) -> OriginDeclaration {
    OriginDeclaration {
        scheme: scheme.to_owned(),
        host: host.to_owned().into(),
        port: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW_VENDORS: [(&str, &str); 16] = [
        ("baseten", "https://inference.baseten.co/v1"),
        ("lilac", "https://api.getlilac.com/v1"),
        ("nvidia", "https://integrate.api.nvidia.com/v1"),
        ("opencode", "https://opencode.ai/inference/openai/v1"),
        ("xiaomi", "https://api.xiaomimimo.com/v1"),
        (
            "xiaomi-token-plan-sgp",
            "https://token-plan-sgp.xiaomimimo.com/v1",
        ),
        (
            "xiaomi-token-plan-cn",
            "https://token-plan-cn.xiaomimimo.com/v1",
        ),
        (
            "xiaomi-token-plan-ams",
            "https://token-plan-ams.xiaomimimo.com/v1",
        ),
        ("zai", "https://api.z.ai/api/paas/v4"),
        ("zhipuai", "https://open.bigmodel.cn/api/paas/v4"),
        (
            "alibaba",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "alibaba-cn",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "alibaba-coding-plan",
            "https://coding-intl.dashscope.aliyuncs.com/v1",
        ),
        (
            "alibaba-coding-plan-cn",
            "https://coding.dashscope.aliyuncs.com/v1",
        ),
        (
            "alibaba-token-plan",
            "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "alibaba-token-plan-cn",
            "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        ),
    ];

    #[test]
    fn new_catalog_profiles_use_verified_defaults_and_optional_api_keys() {
        for (vendor_id, expected_url) in NEW_VENDORS {
            assert!(CATALOG_VENDOR_IDS.contains(&vendor_id));
            let descriptor = crate::provider_descriptor(vendor_id).unwrap();
            let channel = descriptor.channels.first().unwrap();
            assert_eq!(channel.id, "default", "{vendor_id}");
            assert_eq!(
                channel.protocol.as_deref(),
                Some("openai-compatible"),
                "{vendor_id}"
            );
            assert_eq!(
                channel.default_base_url.as_deref(),
                Some(expected_url),
                "{vendor_id}"
            );
            assert!(
                descriptor
                    .config_fields
                    .iter()
                    .any(|field| { field.key == "apiKey" && !field.required && field.secret }),
                "{vendor_id}"
            );
        }
    }

    #[test]
    fn generic_profiles_declare_native_compaction_only_when_open_responses_is_selectable() {
        let anthropic = crate::provider_descriptor("anthropic").unwrap();
        assert!(!anthropic.capabilities.contains(&Capability::Compact));
        assert!(
            !anthropic.channels[0]
                .capabilities
                .contains(&Capability::Compact)
        );
        let descriptor = crate::provider_descriptor("custom").unwrap();
        assert!(descriptor.capabilities.contains(&Capability::Compact));
        assert!(
            descriptor.channels[0]
                .capabilities
                .contains(&Capability::Compact)
        );
        assert_eq!(
            descriptor.channels[0]
                .protocols
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            CUSTOM_PROTOCOLS
                .iter()
                .map(|(value, _)| *value)
                .collect::<Vec<_>>()
        );
        assert!(
            !crate::provider_descriptor("openai-compatible")
                .unwrap()
                .capabilities
                .contains(&Capability::Compact)
        );
    }

    #[test]
    fn toggle_vendors_no_longer_declare_legacy_thinking_toggle_model_capability() {
        for vendor_id in [
            "baseten",
            "deepseek",
            "xiaomi",
            "xiaomi-token-plan-sgp",
            "xiaomi-token-plan-cn",
            "xiaomi-token-plan-ams",
            "zai",
            "zai-coding-plan",
            "zhipuai",
            "zhipuai-coding-plan",
            "alibaba",
            "alibaba-cn",
            "alibaba-coding-plan",
            "alibaba-coding-plan-cn",
            "alibaba-token-plan",
            "alibaba-token-plan-cn",
            "lilac",
            "nvidia",
            "opencode",
            "opencode-go",
        ] {
            let descriptor = crate::provider_descriptor(vendor_id).unwrap();
            assert!(
                descriptor.channels[0].model_capabilities.is_empty(),
                "{vendor_id}"
            );
        }
    }

    #[test]
    fn opencode_go_uses_current_inference_base_url() {
        let descriptor = crate::provider_descriptor("opencode-go").unwrap();
        assert_eq!(
            descriptor.channels[0].default_base_url.as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
    }
}
