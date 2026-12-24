use serde_json::{Map as JsonMap, Value as JsonValue, json};

use super::ConnectClientModel;
use super::support::{input_modalities, insert_optional_context};

// omp 默认只保留最近 5 张，删改已发送的图片会破坏 Responses 历史续接。
const OMP_IMAGE_COUNT_BUDGET: u64 = 20;

/// 将已授权的对话路由投影为 `/omp/models` 目录。压缩偏好由扩展在本地叠加。
pub fn omp_catalog(
    models: &[ConnectClientModel],
    transparent_image_input_enabled: bool,
) -> JsonValue {
    let models = models
        .iter()
        .filter(|model| !super::excluded_from_client_config(model))
        .map(|model| {
            let levels = model
                .supported_thinking_levels
                .iter()
                .filter(|level| level.as_str() != "off")
                .collect::<Vec<_>>();
            let modalities = input_modalities(model, transparent_image_input_enabled);
            let mut value = JsonMap::from_iter([
                ("id".to_owned(), json!(model.model_id)),
                ("name".to_owned(), json!(model.display_name)),
                ("reasoning".to_owned(), json!(!levels.is_empty())),
                ("input".to_owned(), json!(modalities)),
                ("preferWebsockets".to_owned(), json!(true)),
            ]);
            if modalities.contains(&"image") {
                value.insert("imageCountBudget".to_owned(), json!(OMP_IMAGE_COUNT_BUDGET));
            }
            if model.supports_remote_compaction {
                value.insert(
                    "remoteCompaction".to_owned(),
                    json!({"enabled": true, "v2StreamingEnabled": true}),
                );
            }
            if !levels.is_empty() {
                let mut thinking = json!({"mode": "effort", "efforts": levels});
                if let Some(default) = model
                    .default_thinking_level
                    .as_deref()
                    .filter(|level| *level != "off")
                {
                    thinking["defaultLevel"] = json!(default);
                }
                value.insert("thinking".to_owned(), thinking);
            }
            value.insert("maxTokens".into(), json!(model.output_limit()));
            // 兼容窗内保留旧目录格式及静态 models.yml 迁移比对，新插件读取 /v1/models。
            if let Some(output) = model.max_output_tokens.filter(|n| *n > 0) {
                value.insert("maxOutputTokens".into(), json!(output));
            }
            insert_optional_context(&mut value, model, "contextWindow");
            JsonValue::Object(value)
        })
        .collect();
    JsonValue::Object(JsonMap::from_iter([(
        "models".into(),
        JsonValue::Array(models),
    )]))
}
