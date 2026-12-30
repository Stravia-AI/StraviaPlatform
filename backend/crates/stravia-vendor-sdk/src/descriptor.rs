//! `VendorDescriptor` — the manifest a plugin reports through the `descriptor`
//! export. The host validates it at load; nothing here grants trust by itself.
//! Self-reported `authors`/`display_name` are never presented as verified.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::language_tag::valid_language_tag;

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

/// Human-facing text keyed by BCP 47 locale. The wire format is the map itself,
/// never a string or a wrapper object. `en-US` is required for fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct LocalizedText(BTreeMap<String, String>);

impl LocalizedText {
    /// Construct translations embedded in a component by generated message accessors.
    pub fn from_static(translations: &[(&str, &str)]) -> Self {
        Self::from_translations(translations.iter().copied())
    }

    /// Construct embedded translations whose placeholders were rendered at call time.
    /// Takes ownership of formatted strings without cloning them again.
    pub fn from_translations<K, V>(translations: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        let mut text = BTreeMap::new();
        for (locale, translation) in translations {
            assert!(
                text.insert(locale.into(), translation.into()).is_none(),
                "localized text contains a duplicate language tag"
            );
        }
        let text = Self(text);
        assert!(
            text.validate().is_ok(),
            "localized text contains invalid translations"
        );
        text
    }

    /// Construct deliberately untranslated text with an English fallback.
    pub fn english(en: impl Into<String>) -> Self {
        let text = Self(BTreeMap::from([("en-US".into(), en.into())]));
        assert!(text.validate().is_ok(), "localized text must not be blank");
        text
    }

    /// English fallback for diagnostics, not localized UI presentation.
    pub fn english_text(&self) -> &str {
        &self.0["en-US"]
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !self
            .0
            .get("en-US")
            .is_some_and(|text| !text.trim().is_empty())
        {
            return Err("localized text requires a nonblank en-US translation");
        }
        for (locale, text) in &self.0 {
            if !valid_language_tag(locale) {
                return Err("localized text contains an invalid language tag");
            }
            if text.trim().is_empty() {
                return Err("localized text contains a blank translation");
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for LocalizedText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Self(BTreeMap::deserialize(deserializer)?);
        text.validate().map_err(D::Error::custom)?;
        Ok(text)
    }
}

/// An optional vendor capability. Each channel declares its own non-empty set;
/// the provider-level set is the union used for coarse admission checks.
/// Required connection checks are not advertised as capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Chat inference over the canonical contract.
    Infer,
    /// Native compaction of canonical history.
    Compact,
    /// Full web search returning a cited report (single shot, no continuation).
    Search,
    /// Image generation / reference-image editing.
    MediaImage,
    /// OAuth or custom credential exchange.
    AuthOauth,
    /// Model discovery / metadata sync.
    ModelDiscovery,
    /// Upstream allowance / quota read.
    Allowance,
    /// Plugin-side validation of proposed config values.
    ConfigValidation,
}

impl Capability {
    /// Stable snake_case identifier used in bindings, diagnostics, and APIs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Infer => "infer",
            Self::Compact => "compact",
            Self::Search => "search",
            Self::MediaImage => "media_image",
            Self::AuthOauth => "auth_oauth",
            Self::ModelDiscovery => "model_discovery",
            Self::Allowance => "allowance",
            Self::ConfigValidation => "config_validation",
        }
    }

    /// Parse a stable identifier back into a capability.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "infer" => Self::Infer,
            "compact" => Self::Compact,
            "search" => Self::Search,
            "media_image" => Self::MediaImage,
            "auth_oauth" => Self::AuthOauth,
            "model_discovery" => Self::ModelDiscovery,
            "allowance" => Self::Allowance,
            "config_validation" => Self::ConfigValidation,
            _ => return None,
        })
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Authentication flow a channel exposes to the host-owned session UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFlow {
    AuthorizationCode,
    DeviceCode,
    Manual,
}

/// Callback listener port policy. Fixed ports are part of a vendor protocol;
/// dynamic ports are chosen by the host and supplied in `AuthStep::Start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthCallbackPort {
    Fixed { primary: u16, fallback: Option<u16> },
    Dynamic,
}

/// Host-owned callback listener policy declared by a channel. No vendor id is
/// consulted when binding listeners or constructing callback routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthCallback {
    pub bind_host: String,
    pub redirect_host: String,
    pub path: String,
    pub port: AuthCallbackPort,
    pub manual_redirect_uri: Option<String>,
    pub cancel_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthManualInputType {
    Text,
    CallbackUrl,
}

/// Host-rendered input requested by a manual flow or offered as a fallback for
/// an authorization-code flow. The guest receives only the submitted value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthManualInput {
    #[serde(rename = "type")]
    pub input_type: AuthManualInputType,
    pub label: LocalizedText,
    pub description: Option<LocalizedText>,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthDescriptor {
    pub flow: AuthFlow,
    pub callback: Option<AuthCallback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_input: Option<AuthManualInput>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_refresh_token: bool,
}

/// `models_source` marker selecting the host-owned catalog inventory. Guests
/// must treat it as an opaque source selector, never as a request URL.
pub const MODELS_SOURCE_CATALOG: &str = "catalog";

/// Host-owned model inventory source a channel may select by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultModelsSource {
    Catalog,
}

impl DefaultModelsSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => MODELS_SOURCE_CATALOG,
        }
    }
}

/// Static egress protocol policy when `select-protocol` does not depend on
/// request contents. Allows the host to skip guest instantiation and full
/// request serialization during protocol selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum StaticProtocol {
    /// Always returns the provider snapshot's configured `protocol` string.
    Configured,
    /// Always returns this fixed egress protocol endpoint identifier.
    Fixed(String),
}

/// Coarse declaration of whether a capability is available.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySupport {
    #[default]
    Unknown,
    Unsupported,
    Supported,
}

/// Channel-specific inference feature, with forward-compatible unknown values.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ChannelFeature {
    NativeCustomTool,
    ToolSearch,
    ToolFeedback,
    Other(String),
}

impl Serialize for ChannelFeature {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::NativeCustomTool => "native_custom_tool",
            Self::ToolSearch => "tool_search",
            Self::ToolFeedback => "tool_feedback",
            Self::Other(value) => value,
        })
    }
}

impl<'de> Deserialize<'de> for ChannelFeature {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "native_custom_tool" => Self::NativeCustomTool,
            "tool_search" => Self::ToolSearch,
            "tool_feedback" => Self::ToolFeedback,
            _ => Self::Other(value),
        })
    }
}

/// Capabilities specific to one inference channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChannelInferenceCaps {
    #[serde(default)]
    pub features: BTreeSet<ChannelFeature>,
    #[serde(default)]
    pub responses_image_generation: CapabilitySupport,
}

impl ChannelInferenceCaps {
    pub fn new(
        features: impl IntoIterator<Item = ChannelFeature>,
        responses_image_generation: CapabilitySupport,
    ) -> Self {
        Self {
            features: features.into_iter().collect(),
            responses_image_generation,
        }
    }
}

/// One channel = one auth/service entry point under the same vendor identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelDescriptor {
    /// Stable channel id within the vendor (e.g. `"default"`, `"oauth"`).
    pub id: String,
    /// Optional Provider Catalog scope id for this channel (e.g. `"google"`
    /// when a dedicated multi-channel vendor wants one channel's model
    /// discovery to enrich from an upstream catalog scope without changing the
    /// provider's directory identity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
    /// Human-facing name.
    pub name: LocalizedText,
    pub description: Option<LocalizedText>,
    /// Host-owned authentication/callback policy for this channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthDescriptor>,
    /// Initial egress protocol hint when the administrator has not selected
    /// one. A saved connection hint takes precedence; the guest must implement
    /// it or reject it. `None` is valid for a custom vendor wire protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Selectable wire protocols for multi-protocol channels (e.g. the single
    /// base `custom` profile). When non-empty the admin UI renders a required
    /// select and the host rejects protocol values outside this set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protocols: Vec<EnumOption>,
    /// Optional static egress protocol declaration allowing the host to skip
    /// invoking guest `select-protocol` when protocol choice is request-independent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_protocol: Option<StaticProtocol>,
    /// Vendor-declared initial base URL presented when creating a connection.
    /// Runtime authority still comes from the saved provider snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_base_url: Option<String>,
    /// Default model discovery source applied when the connection does not
    /// explicitly select one. Currently only the host-owned catalog is valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_models_source: Option<DefaultModelsSource>,
    /// `true` when catalog-sourced discovery on this channel consumes the
    /// host-injected `catalog_models` scope. The host resolves the catalog
    /// scope only for channels declaring this; channels that resolve
    /// `catalog` into a live account request must leave it `false`.
    #[serde(default)]
    pub consumes_catalog_models: bool,
    /// Capabilities actually usable through this channel. Non-empty.
    pub capabilities: BTreeSet<Capability>,
    /// Extra client request headers this channel may read, matched exactly.
    /// Names must be lowercase HTTP tokens; credentials and hop-by-hop headers
    /// remain forbidden even when declared. An omitted set grants no access.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub client_header_names: BTreeSet<String>,
    /// Channel-specific capability declarations. Omitted by older plugins.
    #[serde(default)]
    pub inference_caps: ChannelInferenceCaps,
    /// Channel accepts structured agent messages and handles target-specific projection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_native_agent_message: bool,
    /// Positive model capability defaults, supplemented by discovered model
    /// metadata. Explicit negative canonical model facts still take precedence.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub model_capabilities: BTreeSet<String>,
}

impl ChannelDescriptor {
    pub fn has_feature(&self, vendor: &VendorDescriptor, feature: &ChannelFeature) -> bool {
        if self.inference_caps.features.contains(feature) {
            return true;
        }
        match feature {
            ChannelFeature::NativeCustomTool => vendor.native_custom_tool,
            ChannelFeature::ToolFeedback => vendor.supports_tool_feedback,
            ChannelFeature::ToolSearch | ChannelFeature::Other(_) => false,
        }
    }

    pub fn responses_image_generation_support(
        &self,
        vendor: &VendorDescriptor,
    ) -> CapabilitySupport {
        match self.inference_caps.responses_image_generation {
            CapabilitySupport::Unknown => match vendor.forwards_responses_image_generation {
                Some(true) => CapabilitySupport::Supported,
                Some(false) => CapabilitySupport::Unsupported,
                None => CapabilitySupport::Unknown,
            },
            support => support,
        }
    }

    /// Whether this channel may read an additional client header. Rechecks the
    /// safety policy so unvalidated descriptors cannot grant unsafe access.
    pub fn allows_client_header(&self, lowercase_name: &str) -> bool {
        self.client_header_names.contains(lowercase_name)
            && valid_client_header_name(lowercase_name)
    }
}

impl Default for ChannelDescriptor {
    fn default() -> Self {
        Self {
            id: String::new(),
            catalog_id: None,
            name: LocalizedText::english("Default"),
            description: None,
            auth: None,
            protocol: None,
            protocols: Vec::new(),
            static_protocol: None,
            default_base_url: None,
            default_models_source: None,
            consumes_catalog_models: false,
            capabilities: BTreeSet::new(),
            client_header_names: BTreeSet::new(),
            inference_caps: ChannelInferenceCaps::default(),
            supports_native_agent_message: false,
            model_capabilities: BTreeSet::new(),
        }
    }
}

pub fn valid_client_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
        && !matches!(
            name,
            "authorization"
                | "proxy-authorization"
                | "www-authenticate"
                | "proxy-authenticate"
                | "authentication-info"
                | "proxy-authentication-info"
                | "cookie"
                | "cookie2"
                | "set-cookie"
                | "set-cookie2"
                | "x-api-key"
                | "api-key"
                | "x-goog-api-key"
                | "connection"
                | "proxy-connection"
                | "keep-alive"
                | "transfer-encoding"
                | "upgrade"
                | "host"
                | "content-length"
                | "te"
                | "trailer"
        )
}

/// Simple conditional display for a config field. No expressions or scripts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldCondition {
    /// Key of another field in the same form, or `$protocol` for the selected
    /// connection protocol. This context is not a persisted option.
    pub field: String,
    /// Show this field only when `field` currently equals this value.
    pub equals: serde_json::Value,
}

impl FieldCondition {
    pub const PROTOCOL_CONTEXT: &'static str = "$protocol";
}

/// One selectable value of an enum config field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnumOption {
    pub value: String,
    pub label: LocalizedText,
}

/// Declared type of a config field; drives the host-generated form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConfigFieldKind {
    Bool,
    String {
        /// Long-form text (e.g. service-account JSON); renders a textarea.
        #[serde(default)]
        multiline: bool,
    },
    Int,
    Decimal,
    Enum {
        options: Vec<EnumOption>,
    },
}

/// One admin-configurable field. Secrets are flagged separately so the host
/// never echoes them back into option views.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigField {
    /// Stable key referenced by operations and `visible_when`.
    pub key: String,
    pub label: LocalizedText,
    pub description: Option<LocalizedText>,
    pub kind: ConfigFieldKind,
    #[serde(default)]
    pub required: bool,
    /// Default encoded as JSON matching `kind`.
    #[serde(default)]
    pub default_json: Option<serde_json::Value>,
    /// Optional form grouping.
    #[serde(default)]
    pub group: Option<String>,
    /// Secret fields are stored/loaded through the credential channel, never
    /// round-tripped into the admin UI.
    #[serde(default)]
    pub secret: bool,
    /// Numeric bounds for `Int`/`Decimal`.
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    /// Length cap for string fields.
    #[serde(default)]
    pub max_length: Option<u32>,
    /// Regex constraint for string fields.
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub visible_when: Option<FieldCondition>,
}

impl ConfigField {
    /// Evaluate this field and its dependency chain against the selected
    /// protocol and normalized configuration. A hidden parent hides dependents;
    /// missing dependencies and cycles are inactive.
    pub fn is_active(
        &self,
        fields: &[Self],
        values: &BTreeMap<String, serde_json::Value>,
        protocol: Option<&str>,
    ) -> bool {
        let mut current = self;
        // 每次只沿一个条件前进；有界遍历避免循环声明导致无限递归。
        for _ in 0..=fields.len() {
            let Some(condition) = current.visible_when.as_ref() else {
                return true;
            };
            if condition.field == FieldCondition::PROTOCOL_CONTEXT {
                return protocol.is_some_and(|value| condition.equals.as_str() == Some(value));
            }
            if values.get(&condition.field) != Some(&condition.equals) {
                return false;
            }
            let Some(parent) = fields.iter().find(|field| field.key == condition.field) else {
                return false;
            };
            current = parent;
        }
        false
    }
}

/// Placeholder token required in a generated field value and expanded by the
/// host into a randomized, concrete list before returning values to the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGroupGeneratorPlaceholder {
    /// Target non-secret string field key within the same [`ConfigGroup`].
    pub field: String,
    /// Exact literal placeholder the Platform Task Model must emit (e.g. `{{builtin_tools}}`).
    pub token: String,
    /// Concrete items shuffled into a random order for each expansion.
    pub items: Vec<String>,
    /// Candidate separators; one is selected at random for each expansion.
    pub separators: Vec<String>,
}

/// Optional platform-LLM-assisted generator declared for a [`ConfigGroup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGroupGenerator {
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    /// Prompt instructions executed by the host's configured Platform Task Model
    /// to synthesize unique values for the group's non-secret string fields.
    pub prompt: String,
    /// Required placeholder tokens verified in the model output and expanded
    /// into randomized concrete lists before returning to the caller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placeholders: Vec<ConfigGroupGeneratorPlaceholder>,
    /// When true, do not pass the admin UI locale hint to the Platform Task
    /// Model (for groups whose prompt requires a fixed output language).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore_ui_locale: bool,
    /// Optional formatting style hints substituted into `{{style_hint}}` (or
    /// appended) across generation attempts; when non-empty the host retries
    /// once with a different hint if generation or validation fails.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_hints: Vec<String>,
}

/// Named form section; fields reference its stable `id` through `group`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGroup {
    pub id: String,
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<ConfigGroupGenerator>,
}

/// 固定声明的主机范围。精确主机保留 JSON 字符串形式，不支持通配符；
/// 正则使用 `{"regex":"..."}`，只匹配规范化后的完整主机，不匹配 URL 或路径。
///
/// Host 将正则包装为 `\A(?:PATTERN)\z`，在操作快照中编译并冻结；
/// 正则不会放宽声明的 scheme 和有效端口，运行时数据不能扩展权限。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum OriginHost {
    Exact(String),
    Regex { regex: String },
}

impl From<String> for OriginHost {
    fn from(host: String) -> Self {
        Self::Exact(host)
    }
}

impl From<&str> for OriginHost {
    fn from(host: &str) -> Self {
        Self::Exact(host.into())
    }
}

/// One additional origin scope the plugin is allowed to reach.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OriginDeclaration {
    /// `http`, `https`, `ws`, or `wss`.
    pub scheme: String,
    pub host: OriginHost,
    /// `None` = scheme default port.
    pub port: Option<u16>,
}

/// Network footprint declared at install and pinned to the operation snapshot.
/// The plugin cannot extend it at runtime, through private state, or via
/// upstream responses.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NetworkDeclaration {
    /// Key of the config field whose saved value supplies the base origin.
    /// `None` = use the host-configured provider base URL; the plugin does not
    /// have to re-declare a field for it.
    #[serde(default)]
    pub base_url_field: Option<String>,
    /// 固定的额外来源范围（如精确认证端点或正则 CDN 主机），在安装时声明，
    /// 不接受 guest 输出、私有状态或上游响应追加权限。
    #[serde(default)]
    pub extra_origins: Vec<OriginDeclaration>,
    /// Config field keys whose *saved values* the host resolves into exact
    /// origins (e.g. a `token_url` field). The resolved set is shown to the
    /// admin at save time and frozen into each operation snapshot.
    #[serde(default)]
    pub field_origins: Vec<String>,
}

/// Independent data-format epochs. The host compares each field between the
/// installed and replacement descriptor; only the fields that changed force a
/// data-drop confirmation. A bump in one does not invalidate the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataCompatibility {
    /// Interpretation of saved non-secret config values.
    pub config_fields_format: u32,
    /// Private-state blob format.
    pub private_state_format: u32,
    /// Stored credential payload format.
    pub credentials_format: u32,
    /// Persisted discovered-model metadata format.
    pub model_metadata_format: u32,
}

impl Default for DataCompatibility {
    fn default() -> Self {
        Self {
            config_fields_format: 1,
            private_state_format: 1,
            credentials_format: 1,
            model_metadata_format: 1,
        }
    }
}

/// How a vendor package participates in provider resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorKind {
    /// The single built-in package used when no dedicated provider package owns
    /// the requested provider identity.
    Fallback,
    /// A package that owns exactly one provider identity in full.
    Dedicated,
}

/// Maximum SVG payload size, shared with the host's remote icon body limit.
pub const MAX_PROVIDER_ICON_BYTES: usize = 512 * 1024;

/// One provider profile implemented by a vendor package.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    /// Stable supplier profile identity. This is not a saved connection UUID.
    pub provider_id: String,
    /// Optional catalog identity used to group related provider profiles.
    pub catalog_id: Option<String>,
    /// Standalone SVG served as an image, never injected into the host DOM.
    /// Takes precedence over catalog logos and website favicons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_svg: Option<String>,
    pub display_name: String,
    pub description: Option<String>,
    /// Non-empty; each carries its own capability set.
    pub channels: Vec<ChannelDescriptor>,
    /// Union of all channel capabilities, used for coarse admission.
    pub capabilities: BTreeSet<Capability>,
    /// Maximum reference images per image editing request, keyed by exact model ID.
    /// Omitted model IDs fall back to [`Self::default_image_reference_limit`] and then
    /// [`DEFAULT_IMAGE_REFERENCE_LIMIT`]. This does not grant image input or output
    /// capability to any model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub image_reference_limits: BTreeMap<String, usize>,
    /// Provider-wide default reference image limit used when a model ID is absent
    /// from [`Self::image_reference_limits`]. `None` falls back to
    /// [`DEFAULT_IMAGE_REFERENCE_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_image_reference_limit: Option<usize>,
    /// Whether this provider's image generation backend honors transparent
    /// backgrounds (`MediaImageBackground::Transparent`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_transparent_image_background: bool,
    /// Named form sections referenced by config fields.
    #[serde(default)]
    pub config_groups: Vec<ConfigGroup>,
    /// Declared admin-configurable fields (options + secrets).
    #[serde(default)]
    pub config_fields: Vec<ConfigField>,
    #[serde(default)]
    pub network: NetworkDeclaration,
    #[serde(default)]
    pub data_compat: DataCompatibility,
    /// Official product site declared by the vendor. Host icon resolution may
    /// fetch `/favicon.ico` from this origin when the catalog has no logo;
    /// documentation URLs and guessed domains are not acceptable values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    /// Guest-declared implementation family (e.g. the catalog `npm` value a
    /// runtime-registered profile was derived from). The host echoes the
    /// whole profile back in `operation_metadata.vendor_profile` so the guest
    /// can dispatch dynamically registered profiles without catalog access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation: Option<String>,
}

/// The manifest a component returns from its `descriptor` export, serialized
/// as JSON. Validated by the host before the plugin is admitted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VendorDescriptor {
    /// Stable package identity. Independent of codec or SDK version.
    pub vendor_id: String,
    pub version: semver::Version,
    pub display_name: String,
    pub description: Option<String>,
    /// Optional inline SVG icon for the plugin package itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_svg: Option<String>,
    /// Self-reported; never displayed as a verified source.
    #[serde(default)]
    pub authors: Vec<String>,
    /// Canonical envelope schema the guest was built against. The host must
    /// support it; there is no assumption that internal evolution stays
    /// compatible forever.
    pub canonical_format_version: u32,
    pub kind: VendorKind,
    /// Provider profiles owned by this package. Profiles never merge at runtime.
    pub providers: Vec<ProviderDescriptor>,
    /// Can return a non-executable tool error through a host-negotiated feedback alias.
    /// Older guests omit this field; older hosts never offer the alias.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_tool_feedback: bool,
    /// Whether this vendor natively encodes and decodes `ToolArgumentsFormat::PlainText`
    /// custom tool calls without JSON `{"input": "..."}` flattening.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_custom_tool: bool,
    /// 在推理操作中，是否为所有可推理模型保留标准 Responses 生图工具和选择。
    /// false 表示编码器明确丢弃；旧插件未声明时不可推断其出口行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwards_responses_image_generation: Option<bool>,
    /// Transport shapes owned by this component, selected as `plugin:<name>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_shapes: Vec<crate::net::EgressShape>,
}

impl Default for VendorDescriptor {
    fn default() -> Self {
        Self {
            vendor_id: String::new(),
            version: semver::Version::new(0, 0, 0),
            display_name: String::new(),
            description: None,
            icon_svg: None,
            authors: Vec::new(),
            canonical_format_version: crate::CANONICAL_FORMAT_VERSION,
            kind: VendorKind::Dedicated,
            providers: Vec::new(),
            supports_tool_feedback: false,
            native_custom_tool: false,
            forwards_responses_image_generation: None,
            egress_shapes: Vec::new(),
        }
    }
}

/// Maximum number of transport shapes declared by one component.
pub const MAX_EGRESS_SHAPES: usize = 64;

/// Reference image limit when a media plugin does not declare a model limit.
pub const DEFAULT_IMAGE_REFERENCE_LIMIT: usize = 5;

/// Resolve an editing limit by known upstream selector, then configured model ID.
/// An omitted or unrecognized selector does not override a known model ID.
pub fn resolve_image_reference_limit(
    model_id: &str,
    selector: Option<&str>,
    lookup: impl Fn(&str) -> Option<usize>,
) -> usize {
    selector
        .map(str::trim)
        .filter(|selector| !selector.is_empty() && *selector != model_id)
        .and_then(&lookup)
        .or_else(|| lookup(model_id))
        .unwrap_or(DEFAULT_IMAGE_REFERENCE_LIMIT)
}

impl ProviderDescriptor {
    /// Resolve the maximum reference count for the configured model ID.
    pub fn max_image_references(&self, model_id: &str) -> usize {
        self.max_image_references_for(model_id, None)
    }

    /// Resolve the editing limit, preferring a recognized upstream selector,
    /// then configured model ID, then [`Self::default_image_reference_limit`],
    /// and finally [`DEFAULT_IMAGE_REFERENCE_LIMIT`].
    pub fn max_image_references_for(&self, model_id: &str, selector: Option<&str>) -> usize {
        let exact = selector
            .map(str::trim)
            .filter(|selector| !selector.is_empty() && *selector != model_id)
            .and_then(|id| self.image_reference_limits.get(id).copied())
            .or_else(|| self.image_reference_limits.get(model_id).copied());
        exact
            .or(self.default_image_reference_limit)
            .unwrap_or(DEFAULT_IMAGE_REFERENCE_LIMIT)
    }

    /// Resolve the effective catalog provider scope id for a channel, falling
    /// back from the selected channel's `catalog_id` to the provider-level
    /// `catalog_id`. Blank values are treated as unset.
    pub fn effective_catalog_id(&self, channel_id: Option<&str>) -> Option<&str> {
        let channel_catalog_id = channel_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| self.channels.iter().find(|declared| declared.id == id))
            .and_then(|declared| declared.catalog_id.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        channel_catalog_id.or_else(|| {
            self.catalog_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    }
}

impl VendorDescriptor {
    /// Find the complete profile owned for `provider_id`.
    pub fn provider(&self, provider_id: &str) -> Option<&ProviderDescriptor> {
        self.providers
            .iter()
            .find(|provider| provider.provider_id == provider_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_features_round_trip_without_loss() {
        let wire = serde_json::json!(["native_custom_tool", "tool_feedback", "Future-feature.1"]);
        let features: Vec<ChannelFeature> = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            features,
            [
                ChannelFeature::NativeCustomTool,
                ChannelFeature::ToolFeedback,
                ChannelFeature::Other("Future-feature.1".into())
            ]
        );
        assert_eq!(serde_json::to_value(features).unwrap(), wire);
    }

    #[test]
    fn legacy_capabilities_and_channel_overrides() {
        for (legacy, expected) in [
            (None, CapabilitySupport::Unknown),
            (Some(true), CapabilitySupport::Supported),
            (Some(false), CapabilitySupport::Unsupported),
        ] {
            let vendor = VendorDescriptor {
                providers: vec![provider("test")],
                native_custom_tool: true,
                supports_tool_feedback: true,
                forwards_responses_image_generation: legacy,
                ..Default::default()
            };
            let mut wire = serde_json::to_value(vendor).unwrap();
            wire["providers"][0]["channels"][0]
                .as_object_mut()
                .unwrap()
                .remove("inference_caps");
            let vendor: VendorDescriptor = serde_json::from_value(wire).unwrap();
            let mut channel = vendor.providers[0].channels[0].clone();
            assert_eq!(
                channel.responses_image_generation_support(&vendor),
                expected
            );
            assert!(channel.has_feature(&vendor, &ChannelFeature::NativeCustomTool));
            assert!(channel.has_feature(&vendor, &ChannelFeature::ToolFeedback));
            let feature = ChannelFeature::Other("future".into());
            assert!(!channel.has_feature(&vendor, &feature));
            channel.inference_caps = ChannelInferenceCaps::new(
                [feature.clone(), ChannelFeature::ToolFeedback],
                CapabilitySupport::Unsupported,
            );
            assert!(channel.has_feature(&vendor, &feature));
            assert!(
                channel.has_feature(&VendorDescriptor::default(), &ChannelFeature::ToolFeedback)
            );
            assert_eq!(
                channel.responses_image_generation_support(&vendor),
                CapabilitySupport::Unsupported
            );
        }
    }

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
    fn legacy_descriptor_without_tool_feedback_does_not_opt_in() {
        let mut descriptor = manifest("alpha", VendorKind::Dedicated, vec![provider("alpha")]);
        let legacy = serde_json::to_value(&descriptor).unwrap();
        assert!(legacy.get("supports_tool_feedback").is_none());
        assert!(
            !serde_json::from_value::<VendorDescriptor>(legacy)
                .unwrap()
                .supports_tool_feedback
        );
        descriptor.supports_tool_feedback = true;
        assert_eq!(
            serde_json::to_value(&descriptor).unwrap()["supports_tool_feedback"],
            true
        );
        assert!(
            serde_json::to_value(&descriptor)
                .unwrap()
                .get("native_custom_tool")
                .is_none()
        );
        assert!(
            !serde_json::from_value::<VendorDescriptor>(serde_json::to_value(&descriptor).unwrap())
                .unwrap()
                .native_custom_tool
        );
        descriptor.native_custom_tool = true;
        let encoded = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(encoded["native_custom_tool"], true);
        assert!(
            serde_json::from_value::<VendorDescriptor>(encoded)
                .unwrap()
                .native_custom_tool
        );
    }

    #[test]
    fn image_reference_limit_precedence_and_transparent_flag_default_compatibly() {
        let mut profile = provider("alpha");
        let serialized = serde_json::to_value(&profile).unwrap();
        assert!(serialized.get("default_image_reference_limit").is_none());
        assert!(
            serialized
                .get("supports_transparent_image_background")
                .is_none()
        );
        let decoded: ProviderDescriptor = serde_json::from_value(serialized).unwrap();
        assert_eq!(decoded.default_image_reference_limit, None);
        assert!(!decoded.supports_transparent_image_background);
        assert_eq!(
            decoded.max_image_references_for("any-model", None),
            DEFAULT_IMAGE_REFERENCE_LIMIT
        );

        profile.default_image_reference_limit = Some(3);
        profile.image_reference_limits.insert("special".into(), 8);
        profile.supports_transparent_image_background = true;
        assert_eq!(profile.max_image_references_for("unknown", None), 3);
        assert_eq!(profile.max_image_references_for("special", None), 8);
        assert_eq!(
            profile.max_image_references_for("alias", Some("special")),
            8
        );
        assert_eq!(
            profile.max_image_references_for("alias", Some("unknown-selector")),
            3
        );
        let roundtrip: ProviderDescriptor =
            serde_json::from_value(serde_json::to_value(&profile).unwrap()).unwrap();
        assert_eq!(roundtrip.default_image_reference_limit, Some(3));
        assert!(roundtrip.supports_transparent_image_background);
    }

    #[test]
    fn origin_host_rejects_wrong_ambiguous_and_unknown_shapes() {
        for host in [
            serde_json::Value::Null,
            serde_json::json!(42),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!([".*"]),
            serde_json::json!({}),
            serde_json::json!({"exact": "api.example.com"}),
            serde_json::json!({"regex": null}),
            serde_json::json!({"regex": 42}),
            serde_json::json!({"regex": ".*", "exact": "api.example.com"}),
            serde_json::json!({"regex": ".*", "unknown": true}),
        ] {
            let json = serde_json::json!({
                "scheme": "https",
                "host": host,
                "port": null
            });
            assert!(
                serde_json::from_value::<OriginDeclaration>(json.clone()).is_err(),
                "{json}"
            );
        }
        assert!(
            serde_json::from_str::<OriginDeclaration>(
                r#"{"scheme":"https","host":{"regex":"safe","regex":".*"},"port":null}"#
            )
            .is_err()
        );
    }

    #[test]
    fn provider_icon_is_optional_on_the_wire() {
        let profile = provider("alpha");
        let wire = serde_json::to_value(&profile).unwrap();
        assert!(wire.get("icon_svg").is_none());
        assert_eq!(
            serde_json::from_value::<ProviderDescriptor>(wire)
                .unwrap()
                .icon_svg,
            None
        );
        let mut embedded = profile;
        embedded.icon_svg = Some("<svg/>".into());
        let wire = serde_json::to_value(&embedded).unwrap();
        assert_eq!(wire["icon_svg"], "<svg/>");
        assert_eq!(
            serde_json::from_value::<ProviderDescriptor>(wire).unwrap(),
            embedded
        );
    }

    #[test]
    fn localized_text_accepts_only_nonblank_locale_maps_with_english() {
        let bilingual: LocalizedText = serde_json::from_value(serde_json::json!({
            "en-US": "Name", "zh-CN": "名称", "sr-Latn-RS": "Ime",
            "zh-cmn-Hans-CN": "名字", "de-1901-a-foo-x-private": "Name"
        }))
        .expect("valid locale map");
        assert_eq!(bilingual.english_text(), "Name");
        assert_eq!(serde_json::to_value(bilingual).unwrap()["zh-CN"], "名称");
        assert_eq!(
            serde_json::to_value(LocalizedText::english("Name")).unwrap(),
            serde_json::json!({ "en-US": "Name" })
        );
        assert_eq!(
            serde_json::to_value(LocalizedText::from_static(&[
                ("en-US", "Name"),
                ("zh-CN", "名称")
            ]))
            .unwrap(),
            serde_json::json!({ "en-US": "Name", "zh-CN": "名称" })
        );

        for invalid in [
            serde_json::json!("Legacy"),
            serde_json::json!({}),
            serde_json::json!({ "zh-CN": "名称" }),
            serde_json::json!({ "en-US": "  " }),
            serde_json::json!({ "en-US": "Name", "zh-CN": "\n" }),
            serde_json::json!({ "en-US": "Name", "zh_CN": "名称" }),
            serde_json::json!({ "en-US": "Name", "zh--CN": "名称" }),
            serde_json::json!({ "en-US": "Name", "e": "invalid" }),
            serde_json::json!({ "en-US": "Name", "de-1901-1901": "duplicate" }),
            serde_json::json!({ "en-US": "Name", "sl-rozaj-ROZAJ": "duplicate" }),
            serde_json::json!({ "en-US": "Name", "de-a": "unfinished extension" }),
            serde_json::json!({ "en-US": "Name", "de-x": "unfinished private use" }),
        ] {
            assert!(
                serde_json::from_value::<LocalizedText>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn descriptor_nested_texts_are_checked_during_deserialization() {
        let valid = serde_json::to_value(manifest(
            "base",
            VendorKind::Fallback,
            vec![provider("alpha")],
        ))
        .expect("descriptor JSON");
        for invalid in [
            serde_json::json!("Legacy"),
            serde_json::json!({"zh-CN": "名称"}),
            serde_json::json!({"en-US": "  "}),
            serde_json::json!({"en-US": "Name", "en_US": "Invalid"}),
        ] {
            let mut manifest = valid.clone();
            manifest["providers"][0]["channels"][0]["name"] = invalid;
            assert!(serde_json::from_value::<VendorDescriptor>(manifest).is_err());
        }
    }

    #[test]
    fn old_single_profile_manifest_shape_is_not_accepted() {
        let old = serde_json::json!({
            "vendor_id": "legacy",
            "version": "1.0.0",
            "display_name": "Legacy",
            "description": null,
            "authors": [],
            "channels": [],
            "capabilities": [],
            "config_fields": [],
            "network": {},
            "canonical_format_version": 1,
            "data_compat": {
                "config_fields_format": 1,
                "private_state_format": 1,
                "credentials_format": 1,
                "model_metadata_format": 1
            }
        });
        assert!(serde_json::from_value::<VendorDescriptor>(old).is_err());
    }

    #[test]
    fn effective_catalog_id_prefers_channel_over_provider_and_ignores_blanks() {
        let mut profile = provider("antigravity");
        profile.catalog_id = Some("provider-scope".into());
        let mut ultra = profile.channels[0].clone();
        ultra.id = "google-ai-ultra".into();
        ultra.catalog_id = Some("google".into());
        let mut blank = profile.channels[0].clone();
        blank.id = "blank".into();
        blank.catalog_id = Some("   ".into());
        profile.channels.push(ultra);
        profile.channels.push(blank);

        assert_eq!(
            profile.effective_catalog_id(Some("google-ai-ultra")),
            Some("google")
        );
        assert_eq!(
            profile.effective_catalog_id(Some("default")),
            Some("provider-scope")
        );
        assert_eq!(
            profile.effective_catalog_id(Some("blank")),
            Some("provider-scope")
        );
        assert_eq!(profile.effective_catalog_id(None), Some("provider-scope"));

        profile.catalog_id = None;
        assert_eq!(profile.effective_catalog_id(Some("default")), None);
        assert_eq!(
            profile.effective_catalog_id(Some("google-ai-ultra")),
            Some("google")
        );
    }
}
