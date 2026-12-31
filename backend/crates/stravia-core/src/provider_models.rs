use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::LazyLock;

pub mod pinning_migration;

use crate::db::models::RoutePurpose;
use crate::pricing::{CustomCurrency, PeakPricing, PriceField};
use anyhow::Context;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelSourceKind {
    Discovered,
    Manual,
}

impl ProviderModelSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Manual => "manual",
        }
    }
}

impl FromStr for ProviderModelSourceKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "discovered" => Ok(Self::Discovered),
            "manual" => Ok(Self::Manual),
            _ => anyhow::bail!("invalid Provider Model source kind: {value}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceStamp {
    ProviderCatalog { provider_id: String },
    Canonical { model_id: String },
    Discovery,
}

/// 可逐字段固定的 Provider Model 规格字段；标识与编辑器控件一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ProviderModelField {
    #[serde(rename = "name")]
    Name,
    #[serde(rename = "description")]
    Description,
    #[serde(rename = "limit.context")]
    LimitContext,
    #[serde(rename = "limit.output")]
    LimitOutput,
    #[serde(rename = "modalities.input")]
    ModalitiesInput,
    #[serde(rename = "modalities.output")]
    ModalitiesOutput,
    #[serde(rename = "operations")]
    Operations,
    #[serde(rename = "reasoning_efforts")]
    ReasoningEfforts,
    #[serde(rename = "cost.input")]
    CostInput,
    #[serde(rename = "cost.output")]
    CostOutput,
    #[serde(rename = "cost.cache_read")]
    CostCacheRead,
    #[serde(rename = "cost.cache_write")]
    CostCacheWrite,
    #[serde(rename = "cost.tiers")]
    CostTiers,
}

impl ProviderModelField {
    pub const ALL: [Self; 13] = [
        Self::Name,
        Self::Description,
        Self::LimitContext,
        Self::LimitOutput,
        Self::ModalitiesInput,
        Self::ModalitiesOutput,
        Self::Operations,
        Self::ReasoningEfforts,
        Self::CostInput,
        Self::CostOutput,
        Self::CostCacheRead,
        Self::CostCacheWrite,
        Self::CostTiers,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Description => "description",
            Self::LimitContext => "limit.context",
            Self::LimitOutput => "limit.output",
            Self::ModalitiesInput => "modalities.input",
            Self::ModalitiesOutput => "modalities.output",
            Self::Operations => "operations",
            Self::ReasoningEfforts => "reasoning_efforts",
            Self::CostInput => "cost.input",
            Self::CostOutput => "cost.output",
            Self::CostCacheRead => "cost.cache_read",
            Self::CostCacheWrite => "cost.cache_write",
            Self::CostTiers => "cost.tiers",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|field| field.as_str() == value.trim())
    }

    fn cost_key(self) -> Option<&'static str> {
        match self {
            Self::CostInput => Some("input"),
            Self::CostOutput => Some("output"),
            Self::CostCacheRead => Some("cache_read"),
            Self::CostCacheWrite => Some("cache_write"),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProviderModelField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotState {
    /// 没有生效规格，也没有同步来源值。
    Unregistered,
    /// 跟随同步来源的规格；`pinned` 中的人工修改字段不再随同步变化。
    Imported {
        source: SourceStamp,
        pinned: BTreeSet<ProviderModelField>,
    },
    /// 没有同步来源的手动规格；JSON 沿用 `{"type":"edited","source":null}`。
    Local,
}

impl SnapshotState {
    pub fn source(&self) -> Option<&SourceStamp> {
        match self {
            Self::Unregistered | Self::Local => None,
            Self::Imported { source, .. } => Some(source),
        }
    }

    pub fn pinned(&self) -> &BTreeSet<ProviderModelField> {
        static EMPTY: LazyLock<BTreeSet<ProviderModelField>> = LazyLock::new(BTreeSet::new);
        match self {
            Self::Imported { pinned, .. } => pinned,
            Self::Unregistered | Self::Local => &EMPTY,
        }
    }

    pub fn pinned_fields(&self) -> Vec<ProviderModelField> {
        self.pinned().iter().copied().collect()
    }

    pub fn is_imported(&self) -> bool {
        matches!(self, Self::Imported { .. })
    }
}

impl Serialize for SnapshotState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Unregistered => map.serialize_entry("type", "unregistered")?,
            Self::Imported { source, pinned } => {
                map.serialize_entry("type", "imported")?;
                map.serialize_entry("source", source)?;
                map.serialize_entry("pinned", pinned)?;
            }
            Self::Local => {
                map.serialize_entry("type", "edited")?;
                map.serialize_entry("source", &Option::<SourceStamp>::None)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for SnapshotState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Raw {
            Unregistered,
            Imported {
                source: SourceStamp,
                #[serde(default)]
                pinned: BTreeSet<ProviderModelField>,
            },
            Edited {
                source: Option<SourceStamp>,
            },
        }
        match Raw::deserialize(deserializer)? {
            Raw::Unregistered => Ok(Self::Unregistered),
            Raw::Imported { source, pinned } => Ok(Self::Imported { source, pinned }),
            Raw::Edited { source: None } => Ok(Self::Local),
            Raw::Edited { source: Some(_) } => Err(serde::de::Error::custom(
                "Provider Model snapshot state 'edited' cannot carry a source; run the pinning migration",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelPresence {
    Present,
    Missing,
}

impl ProviderModelPresence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Missing => "missing",
        }
    }
}

impl FromStr for ProviderModelPresence {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "present" => Ok(Self::Present),
            "missing" => Ok(Self::Missing),
            _ => anyhow::bail!("invalid Provider Model presence: {value}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelSelectionPolicy {
    Auto,
    ForceEnabled,
    ForceDisabled,
}

impl ProviderModelSelectionPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ForceEnabled => "force_enabled",
            Self::ForceDisabled => "force_disabled",
        }
    }
}

impl FromStr for ProviderModelSelectionPolicy {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "force_enabled" => Ok(Self::ForceEnabled),
            "force_disabled" => Ok(Self::ForceDisabled),
            _ => anyhow::bail!("invalid Provider Model selection policy: {value}"),
        }
    }
}

mod declaration;
pub use declaration::{DeclarationSource, ModelOperation, eligible_route_purposes};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct ProviderModelMetadata {
    // 只有旧 JSON 缺版本号时才使用 0；新建的 Rust 对象默认使用 v2。
    #[serde(default)]
    pub schema_version: u32,
    pub operations: Vec<ModelOperation>,
    pub features: Vec<String>,
    pub provenance: BTreeMap<String, DeclarationSource>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub family: Option<String>,
    pub open_weights: Option<bool>,
    pub reasoning_efforts: Option<Vec<String>>,
    pub knowledge: Option<String>,
    pub release_date: Option<String>,
    pub last_updated: Option<String>,
    pub modalities: Option<ModelModalities>,
    pub limit: Option<ModelLimit>,
    pub cost: Option<ModelCost>,
    pub status: Option<String>,
    pub experimental: Option<Value>,
    pub provider: Option<Value>,
    #[serde(
        flatten,
        deserialize_with = "deserialize_metadata_extensions",
        serialize_with = "serialize_metadata_extensions"
    )]
    pub extensions: BTreeMap<String, Value>,
}

impl Default for ProviderModelMetadata {
    fn default() -> Self {
        Self {
            schema_version: 2,
            operations: Vec::new(),
            features: Vec::new(),
            provenance: BTreeMap::new(),
            id: None,
            name: None,
            description: None,
            family: None,
            open_weights: None,
            reasoning_efforts: None,
            knowledge: None,
            release_date: None,
            last_updated: None,
            modalities: None,
            limit: None,
            cost: None,
            status: None,
            experimental: None,
            provider: None,
            extensions: BTreeMap::new(),
        }
    }
}

fn legacy_metadata_key(key: &str) -> bool {
    matches!(
        key,
        "attachment"
            | "reasoning"
            | "tool_call"
            | "structured_output"
            | "temperature"
            | "interleaved"
            | "reasoning_options"
            | "reasoning_levels"
            | "thinking_toggle"
            | "reasoning_efforts_fallback"
    )
}

fn deserialize_metadata_extensions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Value>, D::Error> {
    let mut values = BTreeMap::<String, Value>::deserialize(deserializer)?;
    values.retain(|key, _| !legacy_metadata_key(key));
    Ok(values)
}

fn serialize_metadata_extensions<S: serde::Serializer>(
    values: &BTreeMap<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(None)?;
    for (key, value) in values {
        if !legacy_metadata_key(key) {
            map.serialize_entry(key, value)?;
        }
    }
    map.end()
}

impl ProviderModelMetadata {
    pub fn from_value(model_id: &str, value: Value) -> anyhow::Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
        if let Some(id) = object.get("id").and_then(Value::as_str)
            && id != model_id
        {
            anyhow::bail!("Provider Model metadata id must match model ID");
        }
        let mut metadata: Self =
            serde_json::from_value(value).context("decode Provider Model metadata")?;
        metadata.id = Some(model_id.to_string());
        // 上游目录对纯生图、音频等非对话模型常用 `limit.context = 0` 占位，归并为空（未登记）。
        metadata.limit = metadata.registered_limit();
        metadata.validate()?;
        Ok(metadata)
    }
    /// 手动登记保留本地价格等管理字段；仅声明部分使用目录和预设缺省值。
    pub fn from_manual_value(
        model_id: &str,
        template: Option<Value>,
        mut value: Value,
    ) -> anyhow::Result<Self> {
        let object = value
            .as_object_mut()
            .context("Provider Model metadata must be an object")?;
        object.remove("provenance");
        // 旧客户端用显式输出模态表达用途；空白表单不属于 v1 快照。
        let legacy = !object.contains_key("schema_version")
            && !object.contains_key("operations")
            && object
                .get("modalities")
                .and_then(|m| m.get("output"))
                .is_some()
            && template
                .as_ref()
                .is_none_or(|t| t.get("operations").is_none());
        if legacy {
            return Self::from_value(model_id, value);
        }
        let mut declarations = Map::new();
        for key in ["operations", "features", "modalities", "capabilities"] {
            if let Some(field) = object.get(key) {
                declarations.insert(key.into(), field.clone());
            }
        }
        declarations.insert("schema_version".into(), Value::from(2));
        let mut resolved = Self::from_discovery(model_id, template, Value::Object(declarations))?;
        for source in resolved.provenance.values_mut() {
            if *source == DeclarationSource::Upstream {
                *source = DeclarationSource::User;
            }
        }
        object.entry("schema_version").or_insert(Value::from(2));
        let mut metadata = Self::from_value(model_id, value)?;
        metadata.operations = resolved.operations;
        metadata.features = resolved.features;
        metadata.modalities = resolved.modalities;
        metadata.provenance = resolved.provenance;
        Ok(metadata)
    }

    pub fn from_source_value(model_id: &str, value: Value) -> anyhow::Result<Self> {
        Self::from_discovery(model_id, None, value)
    }

    pub(crate) fn from_scoped_source_value(
        catalog_provider: Option<&str>,
        model_id: &str,
        mut value: Value,
    ) -> anyhow::Result<Self> {
        let object = value
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
        let efforts = crate::provider_catalog::scoped_reasoning_efforts(catalog_provider, object)?;
        if let Some(efforts) = efforts {
            object.insert("reasoning_efforts".into(), serde_json::to_value(efforts)?);
        }
        for field in [
            "name",
            "description",
            "family",
            "knowledge",
            "release_date",
            "last_updated",
        ] {
            if let Some(Value::String(text)) = object.get_mut(field) {
                let trimmed = text.trim();
                if trimmed.len() != text.len() {
                    *text = trimmed.to_string();
                }
            }
        }
        // 上游发现/目录中的 status 仅接受数据库约束允许的生命周期枚举，
        // 其余第三方状态值（如 active/ga/空串）归并为空以免中断库存同步。
        if let Some(Value::String(raw_status)) = object.get("status") {
            match normalize_lifecycle_status(Some(raw_status)) {
                Some(canonical) => {
                    object.insert("status".into(), Value::String(canonical.to_owned()));
                }
                None => {
                    object.remove("status");
                }
            }
        }
        let mut metadata = Self::from_value(model_id, value)?;
        // 目录导入与模型发现得到的价格一律去掉只来自管理写入的本地字段。
        crate::pricing::strip_source_local_cost_fields(&mut metadata.cost);
        Ok(metadata)
    }

    /// Unknown specifications remain unknown until an authoritative source supplies them.
    pub fn bare(model_id: &str) -> Self {
        Self {
            id: Some(model_id.to_string()),
            name: Some(model_id.to_string()),
            ..Self::default()
        }
    }

    /// 未登记模态按文本输入输出使用；不写回快照，避免默认值被视为上游规格。
    pub fn effective_modalities(&self) -> &ModelModalities {
        static TEXT_MODALITIES: LazyLock<ModelModalities> =
            LazyLock::new(ModelModalities::text_only);
        self.modalities.as_ref().unwrap_or(&TEXT_MODALITIES)
    }

    /// Use the persisted model declaration, never display defaults. Search also
    /// requires support on the selected Vendor channel.
    pub fn supports_route_purpose(&self, purpose: RoutePurpose) -> bool {
        self.effective_operations()
            .iter()
            .any(|op| op.purpose() == purpose)
    }

    pub fn registered_context(&self) -> Option<u64> {
        self.limit.as_ref().and_then(ModelLimit::registered_context)
    }

    pub fn registered_output(&self) -> Option<u32> {
        self.limit.as_ref()?.output.filter(|v| *v > 0)
    }

    /// 生效的最大输出上限：当同时登记上下文窗口时，不超过上下文窗口；不改写原始落库元数据。
    pub fn effective_output(&self) -> Option<u32> {
        stravia_runtime_contract::protocol::ir::clamp_max_output_tokens(
            self.registered_output(),
            self.registered_context(),
        )
    }

    /// 校验手动保存的上限约束：已知上下文窗口时，最大输出不能超过上下文窗口。
    pub fn validate_manual_limits(&self) -> anyhow::Result<()> {
        if let (Some(output), Some(context)) = (self.registered_output(), self.registered_context())
            && u64::from(output) > context
        {
            anyhow::bail!("Provider Model limit.output cannot exceed limit.context");
        }
        Ok(())
    }

    pub fn registered_limit(&self) -> Option<ModelLimit> {
        let context = self.registered_context();
        let output = self.registered_output();
        (context.is_some() || output.is_some()).then_some(ModelLimit { context, output })
    }

    pub fn has_specification(&self) -> bool {
        let declared_limit = self.registered_limit().is_some();
        let declared_modalities = self.modalities.is_some();
        declared_limit
            || declared_modalities
            || self.provenance.values().any(|source| {
                matches!(
                    source,
                    DeclarationSource::Upstream | DeclarationSource::Catalog
                )
            })
            || self.open_weights.is_some()
            || self.reasoning_efforts.is_some()
            || self.cost.is_some()
    }

    pub fn to_value(&self) -> anyhow::Result<Value> {
        serde_json::to_value(self).context("encode Provider Model metadata")
    }

    pub fn extension_value(&self) -> Value {
        Value::Object(Map::from_iter(
            self.extensions
                .iter()
                .filter(|(key, _)| !legacy_metadata_key(key))
                .map(|(key, value)| (key.clone(), value.clone())),
        ))
    }

    pub fn lifecycle_status(&self) -> Option<&str> {
        normalize_lifecycle_status(self.status.as_deref())
    }

    pub fn cost_rules(&self) -> Vec<ProviderModelCostRule> {
        let Some(cost) = &self.cost else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        if let Some(prices) = &cost.context_over_200k {
            rules.push(ProviderModelCostRule {
                rule_index: 0,
                kind: ProviderModelCostRuleKind::ContextOver200k,
                threshold_tokens: 200_000,
                prices: prices.clone(),
            });
        }
        let offset = rules.len();
        for (index, tier) in cost.tiers.iter().enumerate() {
            rules.push(ProviderModelCostRule {
                rule_index: (offset + index) as i64,
                kind: ProviderModelCostRuleKind::Tier,
                threshold_tokens: tier.tier.size,
                prices: tier.prices(),
            });
        }
        rules
    }

    fn validate(&self) -> anyhow::Result<()> {
        for (field, value) in [
            ("name", self.name.as_deref()),
            ("description", self.description.as_deref()),
            ("family", self.family.as_deref()),
            ("knowledge", self.knowledge.as_deref()),
            ("release_date", self.release_date.as_deref()),
            ("last_updated", self.last_updated.as_deref()),
        ] {
            if value.is_some_and(|value| value.len() > 4096 || value.chars().any(char::is_control))
            {
                anyhow::bail!("invalid Provider Model {field}");
            }
        }
        if let Some(modalities) = &self.modalities {
            validate_string_values("modalities.input", &modalities.input)?;
            validate_string_values("modalities.output", &modalities.output)?;
        }
        if let Some(efforts) = &self.reasoning_efforts {
            validate_string_values("reasoning_efforts", efforts)?;
            if efforts.iter().any(|value| {
                let value = value.trim();
                value.eq_ignore_ascii_case("default") || value.eq_ignore_ascii_case("null")
            }) {
                anyhow::bail!("reasoning_efforts cannot contain default or null");
            }
        }
        if let Some(cost) = &self.cost {
            cost.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelModalities {
    pub input: Vec<String>,
    pub output: Vec<String>,
}

impl ModelModalities {
    pub fn text_only() -> Self {
        Self {
            input: vec!["text".to_owned()],
            output: vec!["text".to_owned()],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelLimit {
    pub context: Option<u64>,
    #[serde(
        deserialize_with = "deserialize_output",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<u32>,
}

fn deserialize_output<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    let value = Option::<i64>::deserialize(deserializer)?;
    value
        .filter(|n| *n > 0)
        .map(u32::try_from)
        .transpose()
        .map_err(serde::de::Error::custom)
}

impl ModelLimit {
    /// 上游目录常以 `0` 占位表示非对话模型无上下文窗口，业务层按未登记处理。
    pub fn registered_context(&self) -> Option<u64> {
        self.context.filter(|context| *context > 0)
    }
}

/// 价格以十进制字符串对外序列化；读取仍接受来源目录中的 JSON 数字。
mod decimal_string_option {
    use std::str::FromStr;

    use rust_decimal::Decimal;
    use serde::de::{self, Visitor};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Decimal>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_str(&value.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Decimal>, D::Error> {
        struct OptionalDecimalVisitor;

        impl<'de> Visitor<'de> for OptionalDecimalVisitor {
            type Value = Option<Decimal>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an optional decimal number or decimal string")
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
            ) -> Result<Self::Value, D2::Error> {
                <Decimal as Deserialize>::deserialize(deserializer).map(Some)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Decimal::from_str(value).map(Some).map_err(E::custom)
            }
        }

        deserializer.deserialize_option(OptionalDecimalVisitor)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PriceComponents {
    #[serde(
        with = "decimal_string_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<Decimal>,
    #[serde(
        with = "decimal_string_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<Decimal>,
    #[serde(
        with = "decimal_string_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read: Option<Decimal>,
    #[serde(
        with = "decimal_string_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_write: Option<Decimal>,
}

impl PriceComponents {
    fn validate(&self) -> anyhow::Result<()> {
        for value in [self.input, self.output, self.cache_read, self.cache_write] {
            if value.is_some_and(|value| value.is_sign_negative()) {
                anyhow::bail!("Provider Model costs must be non-negative");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCost {
    #[serde(flatten)]
    pub prices: PriceComponents,
    pub context_over_200k: Option<PriceComponents>,
    pub tiers: Vec<ModelCostTier>,
    /// 以自定义币种填写的价格字段；只来自管理写入，目录来源恒为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_currency_fields: Vec<PriceField>,
    /// 至多一条峰谷规则；只来自管理写入，目录来源恒为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<PeakPricing>,
}

impl ModelCost {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        self.prices.validate()?;
        if let Some(prices) = &self.context_over_200k {
            prices.validate()?;
        }
        let mut thresholds = std::collections::BTreeSet::new();
        for tier in &self.tiers {
            if tier.tier.kind != "context" {
                anyhow::bail!("unsupported Provider Model cost tier type");
            }
            if !thresholds.insert(tier.tier.size) {
                anyhow::bail!("duplicate Provider Model cost tier threshold");
            }
            tier.prices.validate()?;
        }
        let mut custom_fields = std::collections::BTreeSet::new();
        for field in &self.custom_currency_fields {
            if !custom_fields.insert(*field) {
                anyhow::bail!("duplicate custom currency price field");
            }
        }
        if let Some(peak) = &self.peak {
            peak.validate()?;
        }
        Ok(())
    }

    /// 自定义币种价格字段只在实例已设定自定义币种时合法。
    pub fn validate_currency(&self, currency: Option<&CustomCurrency>) -> anyhow::Result<()> {
        if currency.is_none() && !self.custom_currency_fields.is_empty() {
            anyhow::bail!("custom currency price fields require a configured custom currency");
        }
        Ok(())
    }

    /// 基础价格换算成美元；自定义币种价格在未设定币种时不可用。
    pub fn base_price_in_usd(
        &self,
        field: PriceField,
        currency: Option<&CustomCurrency>,
    ) -> Option<Decimal> {
        let value = match field {
            PriceField::Input => self.prices.input,
            PriceField::Output => self.prices.output,
            PriceField::CacheRead => self.prices.cache_read,
            PriceField::CacheWrite => self.prices.cache_write,
            PriceField::Tiers => return None,
        };
        crate::pricing::usd_price(
            value?,
            self.custom_currency_fields.contains(&field),
            currency,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCostTier {
    pub tier: ModelCostTierThreshold,
    #[serde(flatten)]
    pub prices: PriceComponents,
}

impl ModelCostTier {
    fn prices(&self) -> PriceComponents {
        self.prices.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCostTierThreshold {
    #[serde(rename = "type")]
    pub kind: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelCostRuleKind {
    ContextOver200k,
    Tier,
}

impl ProviderModelCostRuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContextOver200k => "context_over_200k",
            Self::Tier => "tier",
        }
    }
}

impl FromStr for ProviderModelCostRuleKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "context_over_200k" => Ok(Self::ContextOver200k),
            "tier" => Ok(Self::Tier),
            _ => anyhow::bail!("invalid Provider Model cost rule kind: {value}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelCostRule {
    pub rule_index: i64,
    pub kind: ProviderModelCostRuleKind,
    pub threshold_tokens: u64,
    pub prices: PriceComponents,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelRecord {
    pub provider_id: String,
    pub model_id: String,
    pub source_kind: ProviderModelSourceKind,
    pub snapshot_state: SnapshotState,
    /// 最近一次成功同步得到的来源规格；不参与生效规格的读取合并。
    pub source_metadata: Option<ProviderModelMetadata>,
    pub metadata_source_provider_id: Option<String>,
    pub presence: ProviderModelPresence,
    pub selection_policy: ProviderModelSelectionPolicy,
    pub metadata: ProviderModelMetadata,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub cost_rules: Vec<ProviderModelCostRule>,
}

impl ProviderModelRecord {
    /// 仅在解码发现记录时补齐旧规格，只有可信的 Anthropic 来源可使用 max_tokens。
    pub(crate) fn with_legacy_discovered_output(mut self, vendor: Option<&str>) -> Self {
        let trusted = matches!(vendor, Some("claude-code" | "anthropic"));
        let fill = |metadata: &mut ProviderModelMetadata| {
            if metadata.registered_output().is_none()
                && let Some(output) =
                    stravia_vendor_sdk::legacy_discovered_output(&metadata.extensions, trusted)
            {
                metadata.limit.get_or_insert_default().output = Some(output);
            }
        };
        if self.source_kind == ProviderModelSourceKind::Discovered {
            if let Some(source) = &mut self.source_metadata {
                fill(source);
            }
            if !self
                .snapshot_state
                .pinned()
                .contains(&ProviderModelField::LimitOutput)
            {
                fill(&mut self.metadata);
            }
        }
        self
    }

    pub fn route_purposes(&self, search_channel: bool) -> Vec<RoutePurpose> {
        if !self.effective_available() {
            return Vec::new();
        }
        eligible_route_purposes(&self.metadata, search_channel).collect()
    }

    pub fn effective_available(&self) -> bool {
        effective_availability(
            self.selection_policy,
            self.source_kind,
            self.presence,
            self.metadata.lifecycle_status(),
        )
    }
}

/// Provider Model 可用性规则的唯一实现。记录读取与按投影列聚合共用它，避免两处判定漂移。
pub fn effective_availability(
    selection_policy: ProviderModelSelectionPolicy,
    source_kind: ProviderModelSourceKind,
    presence: ProviderModelPresence,
    lifecycle_status: Option<&str>,
) -> bool {
    match selection_policy {
        ProviderModelSelectionPolicy::ForceEnabled => true,
        ProviderModelSelectionPolicy::ForceDisabled => false,
        ProviderModelSelectionPolicy::Auto => {
            (source_kind == ProviderModelSourceKind::Manual
                || presence == ProviderModelPresence::Present)
                && lifecycle_status != Some("deprecated")
        }
    }
}

/// 一个 Provider 的 Provider Model 总数、可用数与可用模型声明的路由用途。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderModelCounts {
    pub total: usize,
    pub available: usize,
    pub supports_inference: bool,
    pub supports_image_generation: bool,
    pub supports_web_search_model: bool,
    pub supports_audio_speech: bool,
    pub supports_audio_transcription: bool,
}

impl ProviderModelCounts {
    pub fn record_available_purposes(&mut self, metadata: &ProviderModelMetadata) {
        self.supports_inference |= metadata.supports_route_purpose(RoutePurpose::Inference);
        self.supports_image_generation |=
            metadata.supports_route_purpose(RoutePurpose::ImageGeneration);
        self.supports_web_search_model |= metadata.supports_route_purpose(RoutePurpose::WebSearch);
        self.supports_audio_speech |= metadata.supports_route_purpose(RoutePurpose::AudioSpeech);
        self.supports_audio_transcription |=
            metadata.supports_route_purpose(RoutePurpose::AudioTranscription);
    }

    pub fn route_purposes(self, search_channel: bool) -> Vec<RoutePurpose> {
        let mut purposes = Vec::with_capacity(RoutePurpose::ALL.len());
        if self.supports_inference {
            purposes.push(RoutePurpose::Inference);
        }
        if self.supports_image_generation {
            purposes.push(RoutePurpose::ImageGeneration);
        }
        if search_channel && self.supports_web_search_model {
            purposes.push(RoutePurpose::WebSearch);
        }
        if self.supports_audio_speech {
            purposes.push(RoutePurpose::AudioSpeech);
        }
        if self.supports_audio_transcription {
            purposes.push(RoutePurpose::AudioTranscription);
        }
        purposes
    }
}

/// 存储层按 `(provider, 来源, presence, 生命周期, 选择策略, 输出模态, 操作能力)` 分组后的行数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModelStateGroup {
    pub provider_id: String,
    pub source_kind: String,
    pub presence: String,
    pub lifecycle_status: Option<String>,
    pub selection_policy: String,
    /// `metadata_json.modalities.output` 的 JSON 数组文本；缺失或非数组时为 `None`。
    pub output_modalities: Option<String>,
    /// `metadata_json.capabilities` 的 JSON 数组文本；缺失或非数组时为 `None`。
    pub capabilities: Option<String>,
    pub operations: Option<String>,
    pub count: i64,
}

/// 把分组行折叠成每个 Provider 的计数与路由用途支持；列值非法或计数为负时报错，不跳过。
pub fn count_provider_models(
    groups: impl IntoIterator<Item = ProviderModelStateGroup>,
) -> anyhow::Result<std::collections::HashMap<String, ProviderModelCounts>> {
    let mut counts = std::collections::HashMap::<String, ProviderModelCounts>::new();
    for group in groups {
        let count = usize::try_from(group.count)
            .with_context(|| format!("invalid Provider Model count {}", group.count))?;
        let available = effective_availability(
            ProviderModelSelectionPolicy::from_str(&group.selection_policy)?,
            ProviderModelSourceKind::from_str(&group.source_kind)?,
            ProviderModelPresence::from_str(&group.presence)?,
            group.lifecycle_status.as_deref(),
        );
        let entry = counts.entry(group.provider_id).or_default();
        entry.total += count;
        if available && count > 0 {
            entry.available += count;
            let output_modalities: Option<Vec<String>> = group
                .output_modalities
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .context("decode Provider Model output modalities")?;
            let capabilities: Option<Vec<Value>> = group
                .capabilities
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .context("decode Provider Model capabilities")?;
            // SQL 将 v2 未声明投影为 []；只有旧行缺失或非数组时才回退。
            let operations = match group
                .operations
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()
                .context("decode Provider Model operations")?
            {
                Some(value @ Value::Array(_)) => {
                    serde_json::from_value(value).context("decode Provider Model operations")?
                }
                _ => declaration::legacy_operations(
                    output_modalities.as_deref().unwrap_or_default(),
                    capabilities.as_deref().unwrap_or_default(),
                ),
            };
            entry.record_available_purposes(&ProviderModelMetadata {
                schema_version: 2,
                operations,
                ..Default::default()
            });
        }
    }
    Ok(counts)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderModelMutation {
    Applied(Box<ProviderModelRecord>),
    NotFound,
    Conflict,
}

fn ensure_json_object<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    if !object.get(key).is_some_and(Value::is_object) {
        object.insert(key.to_owned(), Value::Object(Map::new()));
    }
    object
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .expect("object inserted above")
}

fn prune_empty_object(object: &mut Map<String, Value>, key: &str) {
    if object
        .get(key)
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        object.remove(key);
    }
}

fn copy_json_key(target: &mut Map<String, Value>, source: &Map<String, Value>, key: &str) {
    match source.get(key) {
        Some(value) => {
            target.insert(key.to_owned(), value.clone());
        }
        None => {
            target.remove(key);
        }
    }
}

fn copy_nested_key(
    target: &mut Map<String, Value>,
    source: &Map<String, Value>,
    parent: &str,
    key: &str,
) {
    let value = source
        .get(parent)
        .and_then(Value::as_object)
        .and_then(|object| object.get(key))
        .cloned();
    match value {
        Some(value) => {
            ensure_json_object(target, parent).insert(key.to_owned(), value);
        }
        None => {
            if let Some(object) = target.get_mut(parent).and_then(Value::as_object_mut) {
                object.remove(key);
            }
            prune_empty_object(target, parent);
        }
    }
}

fn custom_currency_marker(cost: Option<&Map<String, Value>>, field: &str) -> bool {
    cost.and_then(|cost| cost.get("custom_currency_fields"))
        .and_then(Value::as_array)
        .is_some_and(|fields| fields.iter().any(|value| value.as_str() == Some(field)))
}

fn set_custom_currency_marker(cost: &mut Map<String, Value>, field: &str, custom: bool) {
    let mut markers = cost
        .get("custom_currency_fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    if custom {
        markers.insert(field.to_owned());
    } else {
        markers.remove(field);
    }
    if markers.is_empty() {
        cost.remove("custom_currency_fields");
    } else {
        cost.insert(
            "custom_currency_fields".to_owned(),
            Value::Array(markers.into_iter().map(Value::String).collect()),
        );
    }
}

fn cost_is_empty(cost: &Map<String, Value>) -> bool {
    let prices_empty = ["input", "output", "cache_read", "cache_write"]
        .iter()
        .all(|key| cost.get(*key).is_none_or(Value::is_null));
    let tiers_empty = cost.get("context_over_200k").is_none_or(Value::is_null)
        && cost
            .get("tiers")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
    let peak_empty = cost.get("peak").is_none_or(Value::is_null);
    let markers_empty = cost
        .get("custom_currency_fields")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    prices_empty && tiers_empty && peak_empty && markers_empty
}

fn prune_cost(object: &mut Map<String, Value>) {
    if object
        .get("cost")
        .and_then(Value::as_object)
        .is_some_and(cost_is_empty)
    {
        object.remove("cost");
    }
}

fn copy_pinned_field(
    effective: &mut Map<String, Value>,
    current: &Map<String, Value>,
    field: ProviderModelField,
) {
    match field {
        ProviderModelField::Operations => copy_json_key(effective, current, "operations"),
        ProviderModelField::Name => copy_json_key(effective, current, "name"),
        ProviderModelField::Description => copy_json_key(effective, current, "description"),
        ProviderModelField::LimitOutput => copy_nested_key(effective, current, "limit", "output"),
        ProviderModelField::LimitContext => copy_nested_key(effective, current, "limit", "context"),
        ProviderModelField::ModalitiesInput => {
            copy_nested_key(effective, current, "modalities", "input")
        }
        ProviderModelField::ModalitiesOutput => {
            copy_nested_key(effective, current, "modalities", "output")
        }
        ProviderModelField::ReasoningEfforts => {
            copy_json_key(effective, current, "reasoning_efforts")
        }
        ProviderModelField::CostInput
        | ProviderModelField::CostOutput
        | ProviderModelField::CostCacheRead
        | ProviderModelField::CostCacheWrite => {
            copy_nested_key(
                effective,
                current,
                "cost",
                field.cost_key().expect("cost price field"),
            );
        }
        ProviderModelField::CostTiers => {
            for key in ["context_over_200k", "tiers"] {
                copy_nested_key(effective, current, "cost", key);
            }
        }
    }
}

fn local_cost_marker(
    effective: &mut Map<String, Value>,
    current: &Map<String, Value>,
    field: ProviderModelField,
) {
    let current_cost = current.get("cost").and_then(Value::as_object);
    let marker = field.cost_key().unwrap_or("tiers");
    if custom_currency_marker(current_cost, marker) {
        set_custom_currency_marker(ensure_json_object(effective, "cost"), marker, true);
    }
}

/// 同步合并：来源规格决定未固定字段，已固定字段沿用生效规格。
///
/// 峰谷定价与币种标记是纯本地设置，来源永远不携带；峰谷始终保留，币种标记
/// 只随仍被固定的价格字段保留。来源缺少已固定字段时该字段变为未登记。
pub fn merge_source_specification(
    current: &ProviderModelMetadata,
    source: &ProviderModelMetadata,
    pinned: &BTreeSet<ProviderModelField>,
) -> anyhow::Result<ProviderModelMetadata> {
    let current_value = current.to_value()?;
    let source_value = source.to_value()?;
    let current_object = current_value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
    let source_object = source_value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
    let mut effective = source_object.clone();
    if let Some(peak) = current_object
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|cost| cost.get("peak"))
        .filter(|peak| !peak.is_null())
    {
        ensure_json_object(&mut effective, "cost").insert("peak".to_owned(), peak.clone());
    }
    for field in pinned {
        copy_pinned_field(&mut effective, current_object, *field);
        declaration::mark_user(&mut effective, field.as_str());
        if matches!(
            field,
            ProviderModelField::CostInput
                | ProviderModelField::CostOutput
                | ProviderModelField::CostCacheRead
                | ProviderModelField::CostCacheWrite
                | ProviderModelField::CostTiers
        ) {
            local_cost_marker(&mut effective, current_object, *field);
        }
    }
    if let Some(cost) = effective.get_mut("cost").and_then(Value::as_object_mut) {
        // Rebuild the marker set from pinned fields only; unpinned prices follow
        // the always-USD source.
        let markers = pinned
            .iter()
            .filter_map(|field| match field {
                ProviderModelField::CostInput
                | ProviderModelField::CostOutput
                | ProviderModelField::CostCacheRead
                | ProviderModelField::CostCacheWrite => field.cost_key(),
                ProviderModelField::CostTiers => Some("tiers"),
                _ => None,
            })
            .filter(|marker| {
                custom_currency_marker(
                    current_object.get("cost").and_then(Value::as_object),
                    marker,
                )
            })
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        if markers.is_empty() {
            cost.remove("custom_currency_fields");
        } else {
            cost.insert(
                "custom_currency_fields".to_owned(),
                Value::Array(markers.into_iter().map(Value::String).collect()),
            );
        }
    }
    prune_cost(&mut effective);
    let model_id = source
        .id
        .as_deref()
        .or(current.id.as_deref())
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata is missing id"))?;
    ProviderModelMetadata::from_value(model_id, Value::Object(effective))
        .map(ProviderModelMetadata::resolve_edit)
}

/// 恢复同步：把来源值写回指定字段并取消固定；来源缺少该字段时恢复为未登记。
pub fn restore_source_fields(
    current: &ProviderModelMetadata,
    source: &ProviderModelMetadata,
    fields: &[ProviderModelField],
) -> anyhow::Result<ProviderModelMetadata> {
    let current_value = current.to_value()?;
    let source_value = source.to_value()?;
    let source_object = source_value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
    let mut effective = current_value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
    for field in fields {
        copy_pinned_field(&mut effective, source_object, *field);
        if let Some(provenance) = source_object.get("provenance").and_then(Value::as_object) {
            copy_json_key(
                ensure_json_object(&mut effective, "provenance"),
                provenance,
                field.as_str(),
            );
        }
        let marker = match field {
            ProviderModelField::CostInput
            | ProviderModelField::CostOutput
            | ProviderModelField::CostCacheRead
            | ProviderModelField::CostCacheWrite => field.cost_key(),
            ProviderModelField::CostTiers => Some("tiers"),
            _ => None,
        };
        if let Some(marker) = marker
            && let Some(cost) = effective.get_mut("cost").and_then(Value::as_object_mut)
        {
            // Source prices are always USD.
            set_custom_currency_marker(cost, marker, false);
        }
    }
    prune_cost(&mut effective);
    let model_id = current
        .id
        .as_deref()
        .or(source.id.as_deref())
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata is missing id"))?;
    ProviderModelMetadata::from_value(model_id, Value::Object(effective))
        .map(ProviderModelMetadata::resolve_edit)
}

/// 解析变更集键为可固定字段；`cost.peak` 是纯本地字段，不参与固定。
pub fn change_fields(
    changes: &BTreeMap<String, Value>,
) -> anyhow::Result<BTreeSet<ProviderModelField>> {
    let mut fields = BTreeSet::new();
    for key in changes.keys() {
        if key == "cost.peak" {
            continue;
        }
        let field = ProviderModelField::parse(key)
            .ok_or_else(|| anyhow::anyhow!("unsupported Provider Model field: {key}"))?;
        fields.insert(field);
    }
    Ok(fields)
}

fn decimal_from_json(value: &Value, field: &str) -> anyhow::Result<Decimal> {
    let text = match value {
        Value::String(text) => text.trim(),
        _ => anyhow::bail!("Provider Model {field} must be a decimal string"),
    };
    let decimal =
        Decimal::from_str(text).with_context(|| format!("invalid Provider Model {field}"))?;
    anyhow::ensure!(
        !decimal.is_sign_negative(),
        "Provider Model {field} must be non-negative"
    );
    Ok(decimal)
}

fn price_currency(value: &Value, field: &str) -> anyhow::Result<bool> {
    match value.as_object().and_then(|object| object.get("currency")) {
        Some(Value::String(currency)) if currency == "usd" => Ok(false),
        Some(Value::String(currency)) if currency == "custom" => Ok(true),
        Some(Value::String(_)) => {
            anyhow::bail!("Provider Model {field} currency must be usd or custom")
        }
        _ => anyhow::bail!("Provider Model {field} currency is required"),
    }
}

fn price_amount(value: &Value, field: &str) -> anyhow::Result<Decimal> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model {field} must be an object"))?;
    for key in object.keys() {
        anyhow::ensure!(
            key == "amount" || key == "currency",
            "unsupported Provider Model {field} property: {key}"
        );
    }
    let amount = object
        .get("amount")
        .ok_or_else(|| anyhow::anyhow!("Provider Model {field} amount is required"))?;
    decimal_from_json(amount, &format!("{field} amount"))
}

fn parse_price_components(value: &Value, field: &str) -> anyhow::Result<Map<String, Value>> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model {field} must be an object"))?;
    let mut prices = Map::new();
    for (key, item) in object {
        anyhow::ensure!(
            matches!(
                key.as_str(),
                "input" | "output" | "cache_read" | "cache_write"
            ),
            "unsupported Provider Model {field} property: {key}"
        );
        if item.is_null() {
            continue;
        }
        let decimal = decimal_from_json(item, &format!("{field}.{key}"))?;
        prices.insert(key.clone(), Value::String(decimal.to_string()));
    }
    Ok(prices)
}

fn apply_tiers_change(effective: &mut Map<String, Value>, value: &Value) -> anyhow::Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Provider Model cost.tiers must be an object"))?;
    for key in object.keys() {
        anyhow::ensure!(
            matches!(key.as_str(), "currency" | "context_over_200k" | "tiers"),
            "unsupported Provider Model cost.tiers property: {key}"
        );
    }
    let custom = price_currency(value, "cost.tiers")?;
    let mut replacement = Map::new();
    if let Some(extended) = object
        .get("context_over_200k")
        .filter(|value| !value.is_null())
    {
        let prices = parse_price_components(extended, "cost.tiers.context_over_200k")?;
        if !prices.is_empty() {
            replacement.insert("context_over_200k".to_owned(), Value::Object(prices));
        }
    }
    if let Some(tiers) = object.get("tiers").filter(|value| !value.is_null()) {
        let tiers = tiers
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Provider Model cost.tiers.tiers must be an array"))?;
        let mut parsed = Vec::new();
        for tier in tiers {
            let tier = tier
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("Provider Model cost tier must be an object"))?;
            for key in tier.keys() {
                anyhow::ensure!(
                    key == "threshold" || key == "prices",
                    "unsupported Provider Model cost tier property: {key}"
                );
            }
            let threshold = tier
                .get("threshold")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("Provider Model cost tier threshold is required"))?;
            let prices = parse_price_components(
                tier.get("prices").ok_or_else(|| {
                    anyhow::anyhow!("Provider Model cost tier prices are required")
                })?,
                "cost tier prices",
            )?;
            let mut entry = Map::new();
            entry.insert(
                "tier".to_owned(),
                serde_json::json!({ "type": "context", "size": threshold }),
            );
            entry.extend(prices);
            parsed.push(Value::Object(entry));
        }
        if !parsed.is_empty() {
            replacement.insert("tiers".to_owned(), Value::Array(parsed));
        }
    }
    let cost = ensure_json_object(effective, "cost");
    cost.remove("context_over_200k");
    cost.remove("tiers");
    cost.extend(replacement);
    set_custom_currency_marker(cost, "tiers", custom);
    Ok(())
}

/// 把管理写入的字段变更集应用到现有生效规格；出现的字段即被固定。
pub fn apply_provider_model_changes(
    current: &ProviderModelMetadata,
    changes: &BTreeMap<String, Value>,
) -> anyhow::Result<ProviderModelMetadata> {
    let current_value = current.to_value()?;
    let mut effective = current_value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata must be an object"))?;
    for (key, value) in changes {
        declaration::mark_user(&mut effective, key);
        match key.as_str() {
            "operations" => {
                let operations = serde_json::from_value::<Vec<ModelOperation>>(value.clone())
                    .context("invalid Provider Model operations")?;
                let mut unique = Vec::new();
                for operation in operations {
                    if !unique.contains(&operation) {
                        unique.push(operation);
                    }
                }
                effective.insert(key.clone(), serde_json::to_value(unique)?);
            }
            "name" | "description" => {
                if value.is_null() {
                    effective.remove(key);
                } else if let Some(text) = value.as_str() {
                    effective.insert(key.clone(), Value::String(text.to_owned()));
                } else {
                    anyhow::bail!("Provider Model {key} must be a string or null");
                }
            }
            "limit.output" => {
                if let Some(output) = deserialize_output(value.clone())? {
                    ensure_json_object(&mut effective, "limit")
                        .insert("output".into(), Value::from(output));
                } else {
                    if let Some(limit) = effective.get_mut("limit").and_then(Value::as_object_mut) {
                        limit.remove("output");
                    }
                    prune_empty_object(&mut effective, "limit");
                }
            }
            "limit.context" => {
                if value.is_null() {
                    if let Some(limit) = effective.get_mut("limit").and_then(Value::as_object_mut) {
                        limit.remove("context");
                    }
                    prune_empty_object(&mut effective, "limit");
                } else {
                    let context = value.as_u64().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Provider Model limit.context must be a non-negative integer"
                        )
                    })?;
                    ensure_json_object(&mut effective, "limit")
                        .insert("context".to_owned(), Value::from(context));
                }
            }
            "modalities.input" | "modalities.output" => {
                let direction = key.rsplit('.').next().expect("modality direction");
                if value.is_null() {
                    if let Some(modalities) = effective
                        .get_mut("modalities")
                        .and_then(Value::as_object_mut)
                    {
                        modalities.remove(direction);
                    }
                    prune_empty_object(&mut effective, "modalities");
                } else {
                    let values = value.as_array().ok_or_else(|| {
                        anyhow::anyhow!("Provider Model {key} must be an array or null")
                    })?;
                    for item in values {
                        anyhow::ensure!(
                            item.is_string(),
                            "Provider Model {key} values must be strings"
                        );
                    }
                    ensure_json_object(&mut effective, "modalities")
                        .insert(direction.to_owned(), value.clone());
                }
            }
            "reasoning_efforts" => {
                if value.is_null() {
                    effective.remove("reasoning_efforts");
                } else {
                    let values = value.as_array().ok_or_else(|| {
                        anyhow::anyhow!("Provider Model reasoning_efforts must be an array or null")
                    })?;
                    for item in values {
                        anyhow::ensure!(
                            item.is_string(),
                            "Provider Model reasoning_efforts values must be strings"
                        );
                    }
                    effective.insert("reasoning_efforts".to_owned(), value.clone());
                }
            }
            "cost.input" | "cost.output" | "cost.cache_read" | "cost.cache_write" => {
                let price_key = key.rsplit('.').next().expect("price field");
                if value.is_null() {
                    if let Some(cost) = effective.get_mut("cost").and_then(Value::as_object_mut) {
                        cost.remove(price_key);
                        set_custom_currency_marker(cost, price_key, false);
                    }
                } else {
                    let amount = price_amount(value, key)?;
                    let custom = price_currency(value, key)?;
                    let cost = ensure_json_object(&mut effective, "cost");
                    cost.insert(price_key.to_owned(), Value::String(amount.to_string()));
                    set_custom_currency_marker(cost, price_key, custom);
                }
            }
            "cost.tiers" => {
                if value.is_null() {
                    if let Some(cost) = effective.get_mut("cost").and_then(Value::as_object_mut) {
                        cost.remove("context_over_200k");
                        cost.remove("tiers");
                        set_custom_currency_marker(cost, "tiers", false);
                    }
                } else {
                    apply_tiers_change(&mut effective, value)?;
                }
            }
            "cost.peak" => {
                if value.is_null() {
                    if let Some(cost) = effective.get_mut("cost").and_then(Value::as_object_mut) {
                        cost.remove("peak");
                    }
                } else {
                    ensure_json_object(&mut effective, "cost")
                        .insert("peak".to_owned(), value.clone());
                }
            }
            other => anyhow::bail!("unsupported Provider Model field: {other}"),
        }
    }
    prune_cost(&mut effective);
    let model_id = current
        .id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Provider Model metadata is missing id"))?;
    let updated =
        ProviderModelMetadata::from_value(model_id, Value::Object(effective))?.resolve_edit();
    if changes.contains_key("limit.output") || changes.contains_key("limit.context") {
        updated.validate_manual_limits()?;
    }
    Ok(updated)
}

#[derive(Debug, Clone)]
pub struct RestoreProviderModel {
    pub metadata: ProviderModelMetadata,
    pub snapshot_state: SnapshotState,
    pub expected_revision: i64,
    pub generated_thinking_level_map: Option<Vec<crate::thinking::ThinkingLevelMapping>>,
}

/// 在原子写入内，依据新规格校验最新 Target 的合并结果；失败则整笔回滚。
pub type ProviderModelThinkingMapValidator<'a> = dyn Fn(&str, &ProviderModelMetadata, &[crate::thinking::ThinkingLevelMapping]) -> anyhow::Result<()>
    + Send
    + Sync
    + 'a;

#[derive(Debug, Clone)]
pub enum ProviderModelRestore {
    Applied {
        model: Box<ProviderModelRecord>,
        active_routes: Vec<crate::db::models::RouteConfig>,
    },
    NotFound,
    Conflict,
}

#[derive(Debug, Clone)]
pub struct NewProviderModelRecord {
    pub provider_id: String,
    pub model_id: String,
    pub source_kind: ProviderModelSourceKind,
    pub snapshot_state: SnapshotState,
    pub source_metadata: Option<ProviderModelMetadata>,
    pub metadata_source_provider_id: Option<String>,
    pub presence: ProviderModelPresence,
    pub selection_policy: ProviderModelSelectionPolicy,
    pub metadata: ProviderModelMetadata,
}

impl NewProviderModelRecord {
    pub fn into_record(self, now: String) -> ProviderModelRecord {
        let cost_rules = self.metadata.cost_rules();
        ProviderModelRecord {
            provider_id: self.provider_id,
            model_id: self.model_id,
            source_kind: self.source_kind,
            snapshot_state: self.snapshot_state,
            source_metadata: self.source_metadata,
            metadata_source_provider_id: self.metadata_source_provider_id,
            presence: self.presence,
            selection_policy: self.selection_policy,
            metadata: self.metadata,
            revision: 1,
            created_at: now.clone(),
            updated_at: now,
            cost_rules,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderModelPresenceUpdate {
    pub model_id: String,
    pub expected_revision: i64,
    pub snapshot_state: Option<SnapshotState>,
    pub metadata_source_provider_id: Option<String>,
    pub presence: ProviderModelPresence,
    pub lifecycle_status: Option<String>,
    pub metadata: Option<ProviderModelMetadata>,
    /// 本次同步得到的来源规格；`None` 表示保留现有来源值。
    pub source_metadata: Option<ProviderModelMetadata>,
    /// 推理强度列表变化时在同一事务内重算关联 Target 的 Generated Mapping。
    pub generated_thinking_level_map: Option<Vec<crate::thinking::ThinkingLevelMapping>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderModelReconciliation {
    pub inserts: Vec<NewProviderModelRecord>,
    pub updates: Vec<ProviderModelPresenceUpdate>,
    pub sync_summary: Option<ProviderModelSyncSummary>,
    pub change_record: Option<ModelChangeRecord>,
    pub expected_provider: Option<crate::db::models::Provider>,
    pub expected_revisions: Vec<(String, i64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelSyncSummary {
    pub added: usize,
    pub missing: usize,
    pub restored: usize,
    pub deprecated: usize,
    pub checked_at: String,
    pub source: ModelChangeSource,
    pub record_id: Option<String>,
    pub deprecation_cleared: usize,
    pub specification_updated: usize,
    pub outcome: ModelChangeOutcome,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChangeSource {
    AutomaticSync,
    ManualSync,
    ManualChange,
}

impl ModelChangeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutomaticSync => "automatic_sync",
            Self::ManualSync => "manual_sync",
            Self::ManualChange => "manual_change",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChangeType {
    Added,
    Missing,
    Restored,
    Deprecated,
    DeprecationCleared,
    SpecificationUpdated,
    ManualAdded,
    SelectionPolicyChanged,
    SyncFailed,
}

impl ModelChangeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Missing => "missing",
            Self::Restored => "restored",
            Self::Deprecated => "deprecated",
            Self::DeprecationCleared => "deprecation_cleared",
            Self::SpecificationUpdated => "specification_updated",
            Self::ManualAdded => "manual_added",
            Self::SelectionPolicyChanged => "selection_policy_changed",
            Self::SyncFailed => "sync_failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelChangeOutcome {
    Success,
    PartialSuccess,
    Failure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpecificationDiff {
    pub field: String,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChangeItem {
    pub model_id: String,
    pub name: String,
    pub types: Vec<ModelChangeType>,
    pub specification: Vec<ModelSpecificationDiff>,
    pub before_presence: Option<ProviderModelPresence>,
    pub after_presence: Option<ProviderModelPresence>,
    pub before_deprecated: Option<bool>,
    pub after_deprecated: Option<bool>,
    pub before_policy: Option<ProviderModelSelectionPolicy>,
    pub after_policy: Option<ProviderModelSelectionPolicy>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChangeRecord {
    pub id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub provider_deleted: bool,
    pub source: ModelChangeSource,
    pub checked_at: String,
    pub outcome: ModelChangeOutcome,
    pub initial_sync: bool,
    pub changes: Vec<ModelChangeItem>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChangeQuery {
    pub provider_id: Option<String>,
    #[serde(rename = "type")]
    pub change_type: Option<ModelChangeType>,
    pub source: Option<ModelChangeSource>,
    pub q: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelChangePage {
    pub records: Vec<ModelChangeRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModelSyncState {
    pub automatic_sync: bool,
    pub in_progress: bool,
    pub pause_reason: Option<String>,
    pub last_check: Option<ProviderModelSyncSummary>,
    pub has_successful_sync: bool,
}

/// 供应商列表行内的上游模型清单概况；`last_check` 为 `None` 表示从未检查过。
#[derive(Debug, Clone, Serialize)]
pub struct ProviderModelInventory {
    pub total: usize,
    pub available: usize,
    pub route_purposes: Vec<RoutePurpose>,
    pub in_progress: bool,
    pub last_check: Option<ProviderModelLastCheck>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderModelLastCheck {
    pub checked_at: String,
    pub outcome: ModelChangeOutcome,
}

impl Default for ProviderModelSyncState {
    fn default() -> Self {
        Self {
            automatic_sync: true,
            in_progress: false,
            pause_reason: None,
            last_check: None,
            has_successful_sync: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateProviderModelSyncState {
    pub automatic_sync: bool,
}

#[derive(Debug, Clone)]
pub struct ProviderModelSyncFailure {
    pub summary: ProviderModelSyncSummary,
    /// 合并并发发现请求后仍须保留 CAS 冲突分类，不依赖错误文案。
    pub conflict: bool,
}

impl std::fmt::Display for ProviderModelSyncFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.summary
                .error
                .as_deref()
                .unwrap_or("Model synchronization failed"),
        )
    }
}
impl std::error::Error for ProviderModelSyncFailure {}

pub fn same_discovery_provider(
    left: &crate::db::models::Provider,
    right: &crate::db::models::Provider,
) -> bool {
    left.id == right.id
        && left.vendor == right.vendor
        && left.protocol == right.protocol
        && left.base_url == right.base_url
        && left.preset_key == right.preset_key
        && left.channel == right.channel
        && left.models_source == right.models_source
        && left.static_models == right.static_models
        && left.api_key == right.api_key
        && left.adapter_credentials == right.adapter_credentials
        && left.vendor_options == right.vendor_options
        && left.auth_mode == right.auth_mode
        && left.proxy_mode == right.proxy_mode
        && left.is_enabled == right.is_enabled
        && left.updated_at == right.updated_at
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelSummary {
    pub id: String,
    pub name: String,
    pub available: bool,
    pub route_purposes: Vec<RoutePurpose>,
    pub source_kind: ProviderModelSourceKind,
    pub snapshot_state: SnapshotState,
    pub selection_policy: ProviderModelSelectionPolicy,
    pub specification: ModelSpecification,
    pub revision: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelSpecification {
    pub schema_version: u32,
    pub operations: Vec<ModelOperation>,
    pub features: Vec<String>,
    pub reasoning_efforts: Option<Vec<String>>,
    pub limit: Option<ModelLimit>,
    pub modalities: Option<DeclaredModalities>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeclaredModalities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<String>>,
}

impl ProviderModelMetadata {
    pub fn declared_modalities(&self) -> Option<DeclaredModalities> {
        self.modalities.as_ref().map(|m| {
            let direction = |key: &str, values: &[String]| {
                (self.schema_version < 2 || self.provenance.contains_key(key) || !values.is_empty())
                    .then(|| values.to_vec())
            };
            DeclaredModalities {
                input: direction("modalities.input", &m.input),
                output: direction("modalities.output", &m.output),
            }
        })
    }
}

impl ProviderModelSummary {
    pub fn from_record(record: &ProviderModelRecord, search_channel: bool) -> Self {
        Self {
            id: record.model_id.clone(),
            name: record
                .metadata
                .name
                .clone()
                .unwrap_or_else(|| record.model_id.clone()),
            available: record.effective_available(),
            route_purposes: record.route_purposes(search_channel),
            source_kind: record.source_kind,
            snapshot_state: record.snapshot_state.clone(),
            selection_policy: record.selection_policy,
            specification: ModelSpecification {
                schema_version: 2,
                operations: record.metadata.effective_operations().into_owned(),
                features: record.metadata.features.clone(),
                reasoning_efforts: record.metadata.reasoning_efforts.clone(),
                limit: record.metadata.registered_limit(),
                modalities: record.metadata.declared_modalities(),
            },
            revision: record.revision,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelDetail {
    pub id: String,
    pub available: bool,
    pub route_purposes: Vec<RoutePurpose>,
    pub source_kind: ProviderModelSourceKind,
    pub snapshot_state: SnapshotState,
    pub pinned_fields: Vec<ProviderModelField>,
    pub restorable_fields: Vec<ProviderModelField>,
    pub selection_policy: ProviderModelSelectionPolicy,
    pub metadata: ProviderModelMetadata,
    pub thinking_level_map: Vec<crate::thinking::ThinkingLevelMapping>,
    pub extensions: Value,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl ProviderModelDetail {
    pub fn from_record(mut record: ProviderModelRecord, search_channel: bool) -> Self {
        let extensions = record.metadata.extension_value();
        let available = record.effective_available();
        let route_purposes = record.route_purposes(search_channel);
        let thinking_level_map = crate::thinking::generate_thinking_level_map(&record.metadata);
        let pinned_fields = record.snapshot_state.pinned_fields();
        let restorable_fields =
            if record.snapshot_state.is_imported() && record.source_metadata.is_some() {
                pinned_fields.clone()
            } else {
                Vec::new()
            };
        record.metadata.limit = record.metadata.registered_limit();
        Self {
            id: record.model_id,
            available,
            route_purposes,
            source_kind: record.source_kind,
            snapshot_state: record.snapshot_state,
            pinned_fields,
            restorable_fields,
            selection_policy: record.selection_policy,
            metadata: record.metadata,
            thinking_level_map,
            extensions,
            revision: record.revision,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateManualProviderModel {
    pub metadata: Value,
    #[serde(default)]
    pub template_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProviderModel {
    pub revision: i64,
    #[serde(default)]
    pub changes: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RestoreProviderModelSync {
    pub revision: i64,
    #[serde(default)]
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProviderModelSelection {
    pub policy: ProviderModelSelectionPolicy,
    pub revision: i64,
}

pub(crate) fn normalize_lifecycle_status(status: Option<&str>) -> Option<&'static str> {
    match status?.trim().to_ascii_lowercase().as_str() {
        "alpha" => Some("alpha"),
        "beta" => Some("beta"),
        "deprecated" => Some("deprecated"),
        _ => None,
    }
}

pub fn normalize_model_id(model_id: &str) -> anyhow::Result<String> {
    let model_id = model_id.trim();
    if model_id.is_empty() {
        anyhow::bail!("model ID cannot be empty");
    }
    if model_id.len() > 512 || model_id.chars().any(char::is_control) {
        anyhow::bail!("model ID is invalid");
    }
    Ok(model_id.to_string())
}

/// 读取侧匹配 `/v1/models` 清单 ID 使用的键：取 `/` 分隔的最右段并忽略大小写。
///
/// 清单 ID 可能带命名空间前缀或大小写差异（`zhipuai/glm-4.6` vs `glm-4.6`、
/// `GLM-4.6`），而路由 Target 的 model 保留用户输入，因此用归一化键比较提高命中率。
pub fn model_id_match_key(model_id: &str) -> String {
    model_id
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn validate_string_values(field: &str, values: &[String]) -> anyhow::Result<()> {
    if values.len() > 128 {
        anyhow::bail!("too many Provider Model {field} values");
    }
    for value in values {
        if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
            anyhow::bail!("invalid Provider Model {field} value");
        }
    }
    Ok(())
}

pub use crate::runtime_config::ModelIndex;

/// 短名允许唯一尾段匹配；两个限定名只能在大小写上有差异。
pub fn model_alias_allowed(left: &str, right: &str) -> bool {
    !left.contains('/') || !right.contains('/') || left.trim().eq_ignore_ascii_case(right.trim())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use crate::provider_models::{ProviderModelField, SnapshotState, SourceStamp};

    use super::{ProviderModelMetadata, model_id_match_key};

    #[test]
    fn match_key_takes_rightmost_segment_case_insensitively() {
        assert_eq!(model_id_match_key("glm-4.6"), "glm-4.6");
        assert_eq!(model_id_match_key("zhipuai/glm-4.6"), "glm-4.6");
        assert_eq!(model_id_match_key("GLM-4.6"), "glm-4.6");
        assert_eq!(model_id_match_key("Zhipu/GLM-4.6"), "glm-4.6");
        assert_eq!(model_id_match_key("  glm-4.6  "), "glm-4.6");
        assert_eq!(model_id_match_key(""), "");
    }

    #[test]
    fn bare_and_default_are_undeclared_but_old_json_retains_search() -> anyhow::Result<()> {
        use crate::db::models::RoutePurpose;
        for metadata in [
            ProviderModelMetadata::bare("x"),
            ProviderModelMetadata::default(),
        ] {
            assert_eq!(metadata.schema_version, 2);
            assert!(metadata.effective_operations().is_empty());
            assert!(!metadata.supports_route_purpose(RoutePurpose::WebSearch));
        }
        let legacy: ProviderModelMetadata = serde_json::from_value(json!({}))?;
        assert!(legacy.supports_route_purpose(RoutePurpose::WebSearch));
        Ok(())
    }

    #[test]
    fn discovery_inherits_null_direction_but_respects_empty_array() -> anyhow::Result<()> {
        let merged = ProviderModelMetadata::from_discovery(
            "x",
            Some(json!({"modalities":{"input":["text"],"output":["text"]}})),
            json!({"modalities":{"input":null,"output":[]}}),
        )?;
        assert_eq!(
            merged.to_value()?["modalities"],
            json!({"input":["text"],"output":[]})
        );
        assert_eq!(
            merged.provenance["modalities.input"],
            super::DeclarationSource::Catalog
        );
        Ok(())
    }

    #[test]
    fn changes_keep_first_operation_order() -> anyhow::Result<()> {
        let updated = super::apply_provider_model_changes(
            &ProviderModelMetadata::bare("x"),
            &[(
                "operations".into(),
                json!(["web_search", "infer", "web_search", "infer"]),
            )]
            .into(),
        )?;
        assert_eq!(
            updated.to_value()?["operations"],
            json!(["web_search", "infer"])
        );
        Ok(())
    }

    #[test]
    fn manual_declarations_use_template_unless_replaced() -> anyhow::Result<()> {
        use super::{DeclarationSource, ModelOperation};
        let template = json!({"id":"lab/model", "operations":["infer"], "features":["tool-use"], "modalities":{"output":["text"]}});
        let inherited = ProviderModelMetadata::from_manual_value(
            "model",
            Some(template.clone()),
            json!({"name":"custom"}),
        )?;
        assert_eq!(inherited.operations, [ModelOperation::Infer]);
        assert_eq!(
            inherited.provenance["operations"],
            DeclarationSource::Catalog
        );
        let cleared = ProviderModelMetadata::from_manual_value(
            "model",
            Some(template),
            json!({
                "operations":[],"modalities":{"input":[]},"provenance":{"operations":"legacy"}
            }),
        )?;
        assert!(cleared.operations.is_empty());
        assert_eq!(cleared.provenance["operations"], DeclarationSource::User);
        assert_eq!(cleared.features, ["tool-use"]);
        assert_eq!(
            cleared.to_value()?["modalities"],
            json!({"input":[],"output":["text"]})
        );
        let bare = ProviderModelMetadata::from_manual_value("whisper-1-zy", None, json!({}))?;
        assert!(bare.operations.is_empty());
        assert!(bare.modalities.is_none());
        let legacy = ProviderModelMetadata::from_manual_value(
            "model",
            None,
            json!({"capabilities":["media_image", "future-tag"]}),
        )?;
        assert_eq!(legacy.operations, [ModelOperation::ImageGeneration]);
        assert_eq!(legacy.features, ["future-tag"]);
        assert!(legacy.to_value()?.get("capabilities").is_none());
        Ok(())
    }

    #[test]
    fn unknown_snapshot_does_not_invent_specifications() {
        let bare = ProviderModelMetadata::bare("glm-5.1");
        assert_eq!(bare.id.as_deref(), Some("glm-5.1"));
        assert!(!bare.has_specification());
        assert!(bare.limit.is_none());
        assert!(bare.modalities.is_none());
        assert!(bare.reasoning_efforts.is_none());

        assert!(matches!(
            serde_json::from_value::<SnapshotState>(json!({"type":"edited","source":null}))
                .unwrap(),
            SnapshotState::Local
        ));
        assert!(
            serde_json::from_value::<SnapshotState>(json!({
                "type":"edited",
                "source":{"type":"canonical","model_id":"template/model"}
            }))
            .is_err()
        );
        let imported = SnapshotState::Imported {
            source: SourceStamp::Canonical {
                model_id: "template/model".into(),
            },
            pinned: BTreeSet::from([ProviderModelField::Name]),
        };
        assert_eq!(
            serde_json::to_value(&imported).unwrap(),
            json!({
                "type":"imported",
                "source":{"type":"canonical","model_id":"template/model"},
                "pinned":["name"]
            })
        );
    }

    #[test]
    fn legacy_keys_never_escape_metadata_extensions() {
        let metadata: ProviderModelMetadata = serde_json::from_value(json!({
            "reasoning": true, "tool_call": true, "interleaved": true,
            "reasoning_options": [{"type":"effort", "values":["low"]}],
            "limit": {"context": 8192, "input": 4096, "output": 1024},
            "native_protocol_fact": {"enabled":true}
        }))
        .unwrap();
        let encoded = metadata.to_value().unwrap();
        for key in ["reasoning", "tool_call", "interleaved", "reasoning_options"] {
            assert!(encoded.get(key).is_none());
            assert!(metadata.extension_value().get(key).is_none());
        }
        assert_eq!(encoded["limit"], json!({"context":8192, "output":1024}));
        assert_eq!(encoded["native_protocol_fact"], json!({"enabled":true}));
        let source = ProviderModelMetadata::from_source_value("model", json!({"reasoning_options":[{"type":"toggle"}, {"type":"effort","values":[null,"default","low","custom"]}]})).unwrap();
        assert_eq!(source.reasoning_efforts.unwrap(), ["low", "custom"]);
    }

    #[test]
    fn nullable_effort_spec_is_unknown_but_null_effort_is_invalid() {
        let metadata = ProviderModelMetadata::from_source_value(
            "model",
            json!({"limit":{"context":8192}, "reasoning_efforts":null}),
        )
        .unwrap();
        assert_eq!(metadata.limit.unwrap().context, Some(8192));
        assert!(metadata.reasoning_efforts.is_none());
        assert!(
            ProviderModelMetadata::from_source_value("model", json!({"reasoning_efforts":[null]}),)
                .is_err()
        );
    }

    #[test]
    fn efforts_reject_default_null_and_empty_strings() {
        for effort in ["default", "null", "", "  "] {
            assert!(
                ProviderModelMetadata::from_value(
                    "test-model",
                    json!({"reasoning_efforts": [effort]})
                )
                .is_err()
            );
        }
        let metadata = ProviderModelMetadata::from_value(
            "test-model",
            json!({"reasoning_efforts": ["custom", "none", "max"]}),
        )
        .unwrap();
        assert_eq!(
            metadata.reasoning_efforts.unwrap(),
            ["custom", "none", "max"]
        );
    }

    #[test]
    fn feature_tags_in_capabilities_do_not_mask_inference_or_search_purposes() {
        use super::RoutePurpose;

        let trait_only = ProviderModelMetadata::from_value(
            "claude-sonnet-5-5",
            json!({
                "capabilities": ["image_input", "structured_output", "reasoning"],
                "modalities": {"input": ["text", "image"], "output": ["text"]}
            }),
        )
        .unwrap();
        assert!(trait_only.supports_route_purpose(RoutePurpose::Inference));
        assert!(trait_only.supports_route_purpose(RoutePurpose::WebSearch));
        assert!(!trait_only.supports_route_purpose(RoutePurpose::ImageGeneration));

        let upstream_endpoints = ProviderModelMetadata::from_value(
            "gpt-compat",
            json!({
                "capabilities": ["/v1/chat/completions", "/v1/responses"],
                "modalities": {"input": ["text"], "output": ["text"]}
            }),
        )
        .unwrap();
        assert!(upstream_endpoints.supports_route_purpose(RoutePurpose::Inference));

        let image_only = ProviderModelMetadata::from_value(
            "image-gen",
            json!({
                "capabilities": ["media_image"],
                "modalities": {"input": ["text"], "output": ["text", "image"]}
            }),
        )
        .unwrap();
        assert!(!image_only.supports_route_purpose(RoutePurpose::Inference));
        assert!(!image_only.supports_route_purpose(RoutePurpose::WebSearch));
        assert!(image_only.supports_route_purpose(RoutePurpose::ImageGeneration));

        let search_only = ProviderModelMetadata::from_value(
            "search-only",
            json!({
                "capabilities": ["search"],
                "modalities": {"input": ["text"], "output": ["text"]}
            }),
        )
        .unwrap();
        assert!(!search_only.supports_route_purpose(RoutePurpose::Inference));
        assert!(search_only.supports_route_purpose(RoutePurpose::WebSearch));
    }

    #[test]
    fn source_status_normalizes_known_lifecycle_values_and_drops_unknown_strings() {
        for (raw, expected) in [
            ("alpha", Some("alpha")),
            (" BETA ", Some("beta")),
            ("Deprecated", Some("deprecated")),
            ("active", None),
            ("ga", None),
            ("", None),
            ("   ", None),
        ] {
            let metadata =
                ProviderModelMetadata::from_source_value("model", json!({ "status": raw }))
                    .unwrap();
            assert_eq!(metadata.status.as_deref(), expected, "raw={raw:?}");
            assert_eq!(metadata.lifecycle_status(), expected, "raw={raw:?}");
        }
    }

    #[test]
    fn output_limit_requires_positive_u32_and_never_invents_a_default() {
        for (raw, expected) in [
            (0, None),
            (-1, None),
            (128000, Some(128000)),
            (i64::from(u32::MAX), Some(u32::MAX)),
        ] {
            let model = ProviderModelMetadata::from_value("model", json!({"limit":{"output":raw}}))
                .unwrap();
            assert_eq!(model.registered_output(), expected);
            assert_eq!(
                model.to_value().unwrap().pointer("/limit/output").cloned(),
                expected.map(serde_json::Value::from)
            );
        }
        for raw in [json!(1.1), json!(4294967296_u64), json!("42")] {
            assert!(
                ProviderModelMetadata::from_value("model", json!({"limit":{"output":raw}}))
                    .is_err()
            );
        }
    }

    #[test]
    fn zero_context_limit_is_normalized_to_unregistered() {
        let imported = ProviderModelMetadata::from_source_value(
            "gpt-image-2",
            json!({
                "limit": { "context": 0 },
                "modalities": { "input": ["text", "image"], "output": ["image"] }
            }),
        )
        .unwrap();
        assert_eq!(imported.limit, None);
        assert_eq!(imported.registered_context(), None);
        assert!(imported.has_specification());

        let zero_only =
            ProviderModelMetadata::from_value("gpt-image-2", json!({ "limit": { "context": 0 } }))
                .unwrap();
        assert_eq!(zero_only.limit, None);
        assert!(!zero_only.has_specification());

        let positive = ProviderModelMetadata::from_source_value(
            "gpt-5",
            json!({ "limit": { "context": 272_000 } }),
        )
        .unwrap();
        assert_eq!(positive.registered_context(), Some(272_000));
        assert_eq!(
            positive.limit,
            Some(super::ModelLimit {
                context: Some(272_000),
                output: None
            })
        );

        // 历史库中已持久化的 limit.context = 0 在列表与详情读取时均投影为未登记，
        // 同时保留原始反序列化值以便下次同步识别差异并清理落库字段。
        let legacy: ProviderModelMetadata = serde_json::from_value(json!({
            "id": "gpt-image-2",
            "name": "GPT Image 2",
            "limit": { "context": 0 },
            "modalities": { "input": ["text", "image"], "output": ["image"] }
        }))
        .unwrap();
        assert_eq!(
            legacy.limit.as_ref().and_then(|limit| limit.context),
            Some(0)
        );
        assert_eq!(legacy.registered_context(), None);

        let record = super::ProviderModelRecord {
            provider_id: "p1".into(),
            model_id: "gpt-image-2".into(),
            source_kind: super::ProviderModelSourceKind::Discovered,
            snapshot_state: SnapshotState::Local,
            source_metadata: None,
            metadata_source_provider_id: Some("openai".into()),
            presence: super::ProviderModelPresence::Present,
            selection_policy: super::ProviderModelSelectionPolicy::Auto,
            metadata: legacy,
            cost_rules: Vec::new(),
            revision: 1,
            created_at: "2026-12-10T00:00:00Z".into(),
            updated_at: "2026-12-10T00:00:00Z".into(),
        };
        let summary = super::ProviderModelSummary::from_record(&record, false);
        assert_eq!(summary.specification.limit, None);

        let detail = super::ProviderModelDetail::from_record(record, false);
        assert_eq!(detail.metadata.limit, None);
    }

    #[test]
    fn effective_output_clamps_to_context_without_mutating_source_metadata() {
        let imported = ProviderModelMetadata::from_source_value(
            "kimi-k2.7-code",
            json!({
                "limit": { "context": 262_000, "output": 262_144 },
                "modalities": { "input": ["text"], "output": ["text"] }
            }),
        )
        .unwrap();
        // 原始上游登记值保持无损，不篡改 source_metadata_json
        assert_eq!(imported.registered_output(), Some(262_144));
        assert_eq!(imported.registered_context(), Some(262_000));
        assert_eq!(
            imported.to_value().unwrap().pointer("/limit/output"),
            Some(&json!(262_144))
        );
        // 生效输出上限严格不超过上下文窗口
        assert_eq!(imported.effective_output(), Some(262_000));

        // 缺 context 时不强行钳制
        let no_ctx = ProviderModelMetadata::from_source_value(
            "no-ctx",
            json!({ "limit": { "output": 128_000 } }),
        )
        .unwrap();
        assert_eq!(no_ctx.effective_output(), Some(128_000));
    }

    #[test]
    fn manual_changes_reject_output_exceeding_context_without_blocking_unrelated_edits() {
        let upstream_dirty = ProviderModelMetadata::from_source_value(
            "kimi-k2.7-code",
            json!({
                "name": "Kimi",
                "limit": { "context": 262_000, "output": 262_144 }
            }),
        )
        .unwrap();

        // 编辑无关字段时不受存量上游脏数据拦截
        let renamed = super::apply_provider_model_changes(
            &upstream_dirty,
            &std::collections::BTreeMap::from([("name".into(), json!("Kimi Code"))]),
        )
        .unwrap();
        assert_eq!(renamed.name.as_deref(), Some("Kimi Code"));
        assert_eq!(renamed.registered_output(), Some(262_144));
        assert_eq!(renamed.effective_output(), Some(262_000));

        // 显式编辑 limit.output > limit.context 被拒绝
        let err = super::apply_provider_model_changes(
            &upstream_dirty,
            &std::collections::BTreeMap::from([("limit.output".into(), json!(300_000))]),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("limit.output cannot exceed limit.context")
        );

        // 显式调小 limit.context 导致当前 limit.output 超出也被拒绝
        let err = super::apply_provider_model_changes(
            &upstream_dirty,
            &std::collections::BTreeMap::from([("limit.context".into(), json!(128_000))]),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("limit.output cannot exceed limit.context")
        );

        // 同时合法调整 limit.context 与 limit.output 放行
        let fixed = super::apply_provider_model_changes(
            &upstream_dirty,
            &std::collections::BTreeMap::from([
                ("limit.context".into(), json!(128_000)),
                ("limit.output".into(), json!(128_000)),
            ]),
        )
        .unwrap();
        assert_eq!(fixed.registered_context(), Some(128_000));
        assert_eq!(fixed.registered_output(), Some(128_000));
        assert_eq!(fixed.effective_output(), Some(128_000));

        // 清空 limit.output 或 limit.context 放行
        let cleared = super::apply_provider_model_changes(
            &upstream_dirty,
            &std::collections::BTreeMap::from([("limit.output".into(), json!(null))]),
        )
        .unwrap();
        assert_eq!(cleared.registered_output(), None);
    }
}
