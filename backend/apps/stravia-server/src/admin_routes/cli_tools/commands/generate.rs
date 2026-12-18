//! 只投影当前项目公开的生成类型、模型和参数，不从路由配置重建工具契约。
use super::{ResolvedTool, Value, call, json, parameter};

/// 单类型直接声明在根对象，双类型的模型和输入约束分别在 oneOf 分支中。
pub(super) fn append(
    entries: &mut Vec<Value>,
    tool: &ResolvedTool,
    wait: Option<&Value>,
    output: Option<&Value>,
) {
    let schema = &tool.input_schema;
    let branches = schema["oneOf"]
        .as_array()
        .map_or(std::slice::from_ref(schema), Vec::as_slice);
    for branch in branches {
        let properties = &branch["properties"];
        let fields = &properties["input"]["properties"];
        let models = &properties["model"]["enum"];
        let kind = &properties["type"]["enum"][0];
        let (path, about, name, field, text_help) = match kind.as_str() {
            Some("image") => (
                "generate image",
                "Generate one image or edit ordered reference images.",
                "prompt",
                "prompt",
                "Describe the image or the changes to make.",
            ),
            Some("speech") => (
                "generate speech",
                "Synthesize speech.",
                "message",
                "text",
                if fields.get("speed").is_some() {
                    "Text to speak. To specify numeric input.speed, use tools call StraviaGenerate --args."
                } else {
                    "Text to speak."
                },
            ),
            _ => continue,
        };
        if fields.get(field).is_none() || models.as_array().is_none_or(Vec::is_empty) {
            continue;
        }
        // Route ID 和比例可以含有不属于目录 choices 标识符的字符，原样交给工具复验。
        let mut help = format!("Exact project Route ID: {models}.");
        if help.len() > 16384 {
            help = "Exact project Route ID from tools describe StraviaGenerate.".into();
        }
        let mut text = parameter(name, "positional", text_help, true);
        text["field"] = json!(format!("input.{field}"));
        let mut args = vec![parameter("model", "option", &help, true), text];
        for key in [
            "aspect_ratio",
            "resolution",
            "background",
            "voice",
            "instructions",
            "format",
        ] {
            if let Some(schema) = fields.get(key) {
                let help = match key {
                    "voice" => "Voice ID. Omit for the model's default voice.".into(),
                    "instructions" => "Speaking style instructions.".into(),
                    _ => format!("Supported values: {}.", schema["enum"]),
                };
                let mut option = parameter(&key.replace('_', "-"), "option", &help, false);
                option["field"] = json!(format!("input.{key}"));
                args.push(option);
            }
        }
        if fields.get("reference_images").is_some() {
            let mut file = parameter(
                "file",
                "attachments",
                "Edit using a local JPEG, PNG or WebP image. Repeat in reference order.",
                false,
            );
            file["field"] = json!("input.reference_images");
            args.push(file);
        }
        args.extend(wait.cloned());
        if let Some(mut output) = output.cloned() {
            output["field"] = json!("path");
            args.push(output);
        }
        let mut command = call(path, about, Some(&tool.exposed_name), args);
        command["action"]["fixed"] = json!({"type":kind});
        entries.push(command);
    }
}
