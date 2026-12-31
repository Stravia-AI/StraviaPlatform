//! 模型声明只在输入边界解释旧标签；资格投影不使用展示模态或模型名。
use super::*;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelOperation {
    Infer,
    ImageGeneration,
    WebSearch,
    AudioSpeech,
    AudioTranscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclarationSource {
    User,
    Upstream,
    Catalog,
    Preset,
    Legacy,
    /// v1 显式操作列表排除了推理；后续编辑 output 也不能隐式开放推理。
    LegacyRestricted,
}

struct Rule {
    operation: ModelOperation,
    purpose: RoutePurpose,
    aliases: &'static [&'static str],
    legacy_output: Option<&'static str>,
    search_channel: bool,
}

#[cfg(test)]
mod tests;

use ModelOperation::*;
const RULES: [Rule; 5] = [
    Rule {
        operation: Infer,
        purpose: RoutePurpose::Inference,
        aliases: &["infer"],
        legacy_output: Some("text"),
        search_channel: false,
    },
    Rule {
        operation: ImageGeneration,
        purpose: RoutePurpose::ImageGeneration,
        aliases: &["media_image", "image_output"],
        legacy_output: Some("image"),
        search_channel: false,
    },
    Rule {
        operation: WebSearch,
        purpose: RoutePurpose::WebSearch,
        aliases: &["search"],
        legacy_output: None,
        search_channel: true,
    },
    Rule {
        operation: AudioSpeech,
        purpose: RoutePurpose::AudioSpeech,
        aliases: &["audio_speech"],
        legacy_output: None,
        search_channel: false,
    },
    Rule {
        operation: AudioTranscription,
        purpose: RoutePurpose::AudioTranscription,
        aliases: &["audio_transcription"],
        legacy_output: None,
        search_channel: false,
    },
];

impl ModelOperation {
    fn rule(self) -> &'static Rule {
        RULES
            .iter()
            .find(|rule| rule.operation == self)
            .expect("provider operation rule")
    }

    pub fn purpose(self) -> RoutePurpose {
        self.rule().purpose
    }

    pub(crate) fn vendor_capability(self) -> &'static str {
        self.rule().aliases[0]
    }
}

pub fn eligible_route_purposes(
    metadata: &ProviderModelMetadata,
    search_channel: bool,
) -> impl Iterator<Item = RoutePurpose> + '_ {
    let operations = metadata.effective_operations();
    RULES
        .iter()
        .filter(move |rule| {
            (!rule.search_channel || search_channel) && operations.contains(&rule.operation)
        })
        .map(|rule| rule.purpose)
}

fn legacy_tag(tag: &str) -> Option<ModelOperation> {
    RULES
        .iter()
        .find(|rule| rule.aliases.contains(&tag))
        .map(|rule| rule.operation)
}

fn explicit_operations(tags: &[Value]) -> Vec<ModelOperation> {
    tags.iter()
        .filter_map(Value::as_str)
        .filter_map(legacy_tag)
        .collect()
}

/// v1 的 media_image/image_output 只收窄 infer/search，并不替代 image 输出。
pub(super) fn legacy_operations(output: &[String], tags: &[Value]) -> Vec<ModelOperation> {
    legacy_declaration(output, tags).0
}

fn legacy_declaration(
    output: &[String],
    tags: &[Value],
) -> (Vec<ModelOperation>, DeclarationSource) {
    let mut explicit = explicit_operations(tags);
    if explicit.is_empty() {
        explicit.extend([Infer, WebSearch]);
    }
    let source = if explicit.contains(&Infer) {
        DeclarationSource::Legacy
    } else {
        DeclarationSource::LegacyRestricted
    };
    (resolve_legacy_output(output, source, &explicit), source)
}

fn resolve_legacy_output(
    output: &[String],
    source: DeclarationSource,
    operations: &[ModelOperation],
) -> Vec<ModelOperation> {
    RULES
        .iter()
        .filter(|rule| {
            let declared = match rule.operation {
                ImageGeneration => true,
                Infer => source == DeclarationSource::Legacy,
                op => operations.contains(&op),
            };
            declared
                && rule
                    .legacy_output
                    .is_none_or(|required| output.iter().any(|v| v == required))
        })
        .map(|rule| rule.operation)
        .collect()
}

fn tags(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn legacy_features(tags: &[Value]) -> Vec<String> {
    tags.iter()
        .filter_map(Value::as_str)
        .filter(|tag| legacy_tag(tag).is_none())
        .map(str::to_owned)
        .collect()
}

const DIRECTIONS: [(&str, &str); 2] = [
    ("input", "modalities.input"),
    ("output", "modalities.output"),
];

// serde remote 使用同一份字段定义，包含存储层直接 from_str/to_string 的路径。
impl<'de> Deserialize<'de> for ProviderModelMetadata {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut raw = Value::deserialize(deserializer)?;
        // 旧快照可能将 operations 当作扩展键写入；与 SQL 投影一样只认数组。
        if let Some(object) = raw.as_object_mut()
            && object.get("operations").is_some_and(|v| !v.is_array())
        {
            object.remove("operations");
        }
        let mut model = Self::deserialize(&raw).map_err(serde::de::Error::custom)?;
        if model.schema_version > 2 {
            return Err(serde::de::Error::custom(
                "unsupported Provider Model schema_version",
            ));
        }
        let capabilities = model.extensions.remove("capabilities");
        let tags = tags(capabilities.as_ref());
        if raw.get("operations").is_none() && model.schema_version < 2 {
            let (operations, source) = legacy_declaration(model.output(), tags);
            model.operations = operations;
            model.provenance.insert("operations".into(), source);
        }
        for feature in legacy_features(tags) {
            if !model.features.contains(&feature) {
                model.features.push(feature);
            }
        }
        for (direction, key) in DIRECTIONS {
            if raw["modalities"].get(direction).is_some() {
                model
                    .provenance
                    .entry(key.into())
                    .or_insert(DeclarationSource::Legacy);
            } else {
                model.provenance.remove(key);
            }
        }
        for key in ["operations", "features"] {
            if (raw.get(key).is_some() && raw.get("provenance").is_none())
                || (key == "features" && !model.features.is_empty())
            {
                model
                    .provenance
                    .entry(key.into())
                    .or_insert(DeclarationSource::User);
            }
        }
        model.schema_version = 2;
        Ok(model)
    }
}

impl Serialize for ProviderModelMetadata {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut raw = Self::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        if self.schema_version < 2 {
            raw["operations"] = serde_json::json!(self.effective_operations());
            let mut features = self.features.clone();
            features.extend(legacy_features(tags(self.extensions.get("capabilities"))));
            raw["features"] = serde_json::json!(features);
        }
        raw["schema_version"] = Value::from(2);
        raw.as_object_mut()
            .expect("metadata object")
            .remove("capabilities");
        if let Some(modalities) = raw["modalities"].as_object_mut() {
            for (direction, key) in DIRECTIONS {
                if self.schema_version == 2
                    && !self.provenance.contains_key(key)
                    && modalities[direction] == serde_json::json!([])
                {
                    modalities.remove(direction);
                }
            }
        }
        raw.serialize(serializer)
    }
}

pub(super) fn mark_user(object: &mut Map<String, Value>, key: &str) {
    if matches!(key, "modalities.input" | "modalities.output" | "operations") {
        ensure_json_object(object, "provenance")
            .insert(key.into(), serde_json::json!(DeclarationSource::User));
    }
}

fn preset(id: &str) -> Option<&'static [ModelOperation]> {
    // 精确别名；不猜测未知版本、命名空间或后缀。
    let id = id.to_ascii_lowercase();
    let alias = match id.split_once('/') {
        Some(("openai" | "google" | "cohere" | "nvidia", name)) => name,
        _ => &id,
    };
    Some(match alias {
        "whisper"
        | "whisper-1"
        | "whisper-large-v3"
        | "whisper-large-v3-turbo"
        | "gpt-realtime-whisper"
        | "gpt-4o-transcribe"
        | "gpt-4o-mini-transcribe" => &[AudioTranscription],
        "tts"
        | "tts-1"
        | "tts-1-hd"
        | "gpt-4o-mini-tts"
        | "gemini-2.5-flash-tts"
        | "gemini-2.5-pro-tts"
        | "gemini-3.1-flash-tts-preview" => &[AudioSpeech],
        "dall-e-2" | "dall-e-3" | "gpt-image-1" | "gpt-image-1-mini" | "gpt-image-1.5"
        | "gpt-image-2" => &[ImageGeneration],
        "search" | "gpt-4o-search-preview" | "gpt-4o-mini-search-preview" => &[WebSearch],
        "embedding"
        | "rerank"
        | "gemini-embedding-001"
        | "gemini-embedding-2"
        | "llama-nemotron-embed-vl-1b-v2"
        | "llama-nemotron-rerank-vl-1b-v2"
        | "text-embedding-ada-002"
        | "text-embedding-3-small"
        | "text-embedding-3-large"
        | "rerank-v3.5"
        | "rerank-english-v3.0"
        | "rerank-multilingual-v3.0" => &[],
        _ => return None,
    })
}

impl ProviderModelMetadata {
    /// 仅在编辑或合并旧声明时重新解析 output。显式 v2 操作不随模态变化。
    pub(super) fn resolve_edit(mut self) -> Self {
        if let Some(source @ (DeclarationSource::Legacy | DeclarationSource::LegacyRestricted)) =
            self.provenance.get("operations").copied()
        {
            self.operations = resolve_legacy_output(self.output(), source, &self.operations);
        }
        self
    }

    fn output(&self) -> &[String] {
        self.modalities
            .as_ref()
            .map(|m| m.output.as_slice())
            .unwrap_or_default()
    }

    pub(crate) fn effective_operations(&self) -> Cow<'_, [ModelOperation]> {
        if self.schema_version < 2 && self.operations.is_empty() {
            Cow::Owned(legacy_operations(
                self.output(),
                tags(self.extensions.get("capabilities")),
            ))
        } else {
            Cow::Borrowed(&self.operations)
        }
    }

    pub fn from_catalog_value(model_id: &str, value: Value) -> anyhow::Result<Self> {
        Self::resolve_source(None, model_id, Some(value), serde_json::json!({}))
    }

    pub fn from_discovery(
        model_id: &str,
        template: Option<Value>,
        upstream: Value,
    ) -> anyhow::Result<Self> {
        Self::resolve_source(None, model_id, template, upstream)
    }

    pub(crate) fn resolve_source(
        provider: Option<&str>,
        model_id: &str,
        template: Option<Value>,
        upstream: Value,
    ) -> anyhow::Result<Self> {
        let mut merged = Map::new();
        let mut provenance = BTreeMap::<String, DeclarationSource>::new();
        if let Some(ops) = preset(model_id) {
            merged.insert("operations".into(), serde_json::to_value(ops)?);
            provenance.insert("operations".into(), DeclarationSource::Preset);
        }
        for (source, raw) in [
            (DeclarationSource::Catalog, template),
            (DeclarationSource::Upstream, Some(upstream)),
        ] {
            let Some(Value::Object(mut layer)) = raw else {
                anyhow::ensure!(raw.is_none(), "Provider Model metadata must be an object");
                continue;
            };
            // 不接受外部自报的来源。每个方向独立覆盖，空数组也是声明。
            layer.remove("provenance");
            if source == DeclarationSource::Catalog {
                // 规范模板可能按唯一短名命中，不能把模板 ID 写到上游快照。
                layer.insert("id".into(), Value::String(model_id.into()));
            }
            if let Some(modalities) = layer.remove("modalities").filter(|v| !v.is_null()) {
                anyhow::ensure!(modalities.is_object(), "invalid Provider Model modalities");
                for (direction, key) in DIRECTIONS {
                    if let Some(value) = modalities.get(direction).filter(|v| !v.is_null()) {
                        ensure_json_object(&mut merged, "modalities")
                            .insert(direction.into(), value.clone());
                        provenance.insert(key.into(), source);
                    }
                }
            }
            let capabilities = layer.remove("capabilities");
            let tags = tags(capabilities.as_ref());
            let explicit = explicit_operations(tags);
            if !explicit.is_empty() && !layer.contains_key("operations") {
                layer.insert("operations".into(), serde_json::to_value(explicit)?);
            }
            let features = legacy_features(tags);
            if !features.is_empty() && !layer.contains_key("features") {
                layer.insert("features".into(), serde_json::to_value(features)?);
            }
            for key in ["operations", "features"] {
                if layer.contains_key(key) {
                    provenance.insert(key.into(), source);
                }
            }
            if let Some(ops) = layer.get("operations") {
                serde_json::from_value::<Vec<ModelOperation>>(ops.clone())
                    .context("invalid source operations")?;
            }
            if let Some(Value::Object(limits)) = layer.get("limit") {
                ensure_json_object(&mut merged, "limit").extend(limits.clone());
                layer.remove("limit");
            }
            merged.extend(layer);
        }
        merged.insert("provenance".into(), serde_json::to_value(provenance)?);
        Self::from_scoped_source_value(provider, model_id, Value::Object(merged))
    }
}
