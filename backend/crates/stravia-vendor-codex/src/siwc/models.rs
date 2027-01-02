use super::*;
use serde::Deserialize;
use stravia_vendor_sdk::net::Request;

// 只接受对象；直接转交字段流，让派生的 Deserialize 检出重复的已知字段。
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(Visitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Object<Model>>,
}

#[derive(Deserialize)]
struct Model {
    slug: String,
    visibility: String,
    supported_in_api: Option<bool>,
    display_name: Option<String>,
    context_window: Option<u64>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
    input_modalities: Option<Vec<String>>,
    supported_reasoning_levels: Option<Vec<Object<Level>>>,
}

#[derive(Deserialize)]
struct Level {
    effort: String,
}

fn infer_only(model: &mut DiscoveredModel, input: Option<Vec<String>>) {
    model.metadata.insert("schema_version".into(), 2.into());
    model
        .metadata
        .insert("operations".into(), serde_json::json!(["infer"]));
    model.capabilities.push(Capability::Infer.as_str().into());
    if let Some(mut input) = input {
        input.retain(|kind| !kind.trim().is_empty() && !kind.contains(char::is_control));
        model
            .metadata
            .insert("modalities".into(), serde_json::json!({"input":input}));
    }
}

pub(super) fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: DiscoverRequest,
) -> Result<DiscoverResponse, PluginError> {
    if let Some(response) = explicit_discovery(provider, |_| {})? {
        if response.models.is_empty() {
            return Err(invalid("Empty static model list"));
        }
        return Ok(response);
    }
    if request.cursor.is_some() {
        return Err(unsupported(
            "SIWC model discovery does not support pagination",
        ));
    }
    require_codex_protocol(provider)?;
    let response = host.http_start(
        Request {
            method: "GET".into(),
            url: format!("{RESOURCE}/models"),
            headers: authorization(provider)?,
            body: Vec::new(),
        },
        &options()?,
    )?;
    responses::check_status(&response)?;
    let bytes = stravia_vendor_sdk::read_http_body(&response, MAX_MODELS_BODY)?;
    let Object(catalog): Object<Catalog> =
        serde_json::from_slice(&bytes).map_err(|_| retryable("Invalid SIWC model list"))?;
    let mut models = Vec::new();
    for Object(row) in catalog.models {
        if row.visibility != "list" || row.supported_in_api != Some(true) {
            continue;
        }
        let id = row.slug.trim();
        if id.is_empty() {
            return Err(retryable("Missing SIWC model slug"));
        }
        // 只投影 SIWC 声明的规格，不从 Codex 型号推断托管工具或生图能力。
        let mut metadata = BTreeMap::new();
        if let Some(output) = stravia_vendor_sdk::discovered_output(&row.extra) {
            metadata.insert("limit".into(), serde_json::json!({"output":output}));
        }
        if let Some(window) = row.context_window.filter(|n| *n > 0) {
            metadata.insert("context_window".into(), window.into());
        }
        if let Some(levels) = row.supported_reasoning_levels {
            let efforts = levels
                .iter()
                .map(|Object(level)| level.effort.trim())
                .filter(|effort| {
                    !effort.is_empty()
                        && !effort.eq_ignore_ascii_case("default")
                        && !effort.eq_ignore_ascii_case("null")
                })
                .map(Value::from)
                .collect();
            // 空数组明确表示无可选等级，不能让宿主用目录默认值补齐。
            metadata.insert("reasoning_efforts".into(), Value::Array(efforts));
        }
        let mut model = DiscoveredModel {
            id: id.into(),
            display_name: row
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .into(),
            family: None,
            selector: None,
            capabilities: Vec::new(),
            metadata,
        };
        infer_only(&mut model, row.input_modalities);
        models.push(model);
    }
    if models.is_empty() {
        return Err(retryable("No available SIWC models"));
    }
    models.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if models.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err(retryable("Duplicate SIWC model slug"));
    }
    Ok(DiscoverResponse {
        models,
        next_cursor: None,
    })
}
