use super::{AiRequest, NativeTool, Value, ir};

// 宿主交给插件之前统一处理；兼容投影和原生字段共享副本，不改入站 IR 或复制会话历史。
// 非 Responses 出口展平后的成员也在 tools 中。
pub(super) fn outbound_tools(request: &AiRequest) -> (Option<Vec<ir::ToolSpec>>, Vec<NativeTool>) {
    let mut tools = request.tools.clone();
    for tool in tools.iter_mut().flatten() {
        strip_encryption(&mut tool.parameters);
    }
    let mut native = request.parameters.native_tools.clone();
    for tool in &mut native {
        match tool {
            NativeTool::Namespace(namespace) => {
                for member in &mut namespace.tools {
                    if let ir::NamespaceMember::Function(tool) = member {
                        strip_encryption(&mut tool.parameters);
                    }
                }
            }
            NativeTool::ToolSearch(search) => {
                if let Some(schema) = &mut search.parameters {
                    strip_encryption(schema);
                }
            }
            _ => {}
        }
    }
    (tools, native)
}

// 只沿 JSON Schema 的子模式位置下钻；属性名、枚举、默认值及示例都是用户数据。
// true 和 false 都是上游加密开关，不向任何通道发送；非布尔同名扩展保持原样。
fn strip_encryption(schema: &mut Value) {
    let mut pending = vec![schema];
    while let Some(schema) = pending.pop() {
        let Some(fields) = schema.as_object_mut() else {
            continue;
        };
        if fields.get("encrypted").is_some_and(Value::is_boolean) {
            fields.remove("encrypted");
        }
        for (keyword, child) in fields {
            match (keyword.as_str(), child) {
                (
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependentSchemas" | "dependencies",
                    Value::Object(entries),
                ) => pending.extend(entries.values_mut()),
                ("prefixItems" | "anyOf" | "oneOf" | "allOf" | "items", Value::Array(items)) => {
                    pending.extend(items.iter_mut());
                }
                (
                    "items"
                    | "additionalItems"
                    | "contains"
                    | "unevaluatedItems"
                    | "additionalProperties"
                    | "unevaluatedProperties"
                    | "propertyNames"
                    | "not"
                    | "if"
                    | "then"
                    | "else"
                    | "contentSchema",
                    schema,
                ) => pending.push(schema),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deeply_nested_items_do_not_recurse() {
        const DEPTH: usize = 16_384;
        let mut schema = json!({"type":"string", "encrypted":true});
        for _ in 0..DEPTH {
            let mut fields = serde_json::Map::new();
            fields.insert("items".into(), schema);
            schema = Value::Object(fields);
        }
        strip_encryption(&mut schema);
        // 逐层取出子节点，避免测试自身递归析构深层 Value。
        for _ in 0..DEPTH {
            schema = schema["items"].take();
        }
        assert_eq!(schema, json!({"type":"string"}));
    }

    #[test]
    fn only_boolean_schema_annotations_are_removed() {
        let data = json!({"encrypted":true});
        let mut schema = json!({
            "encrypted":false, "properties":{"encrypted":{"type":"boolean"}},
            "required":["encrypted"], "enum":["encrypted",data], "default":data,
            "examples":[data], "const":data, "x-extension":data,
            "$defs":{"encrypted":{"anyOf":[{"items":{"encrypted":true,"type":"string"}}]}},
            "allOf":[{"encrypted":"extension"}]
        });
        let mut expected = schema.clone();
        expected.as_object_mut().unwrap().remove("encrypted");
        expected["$defs"]["encrypted"]["anyOf"][0]["items"] = json!({"type":"string"});
        strip_encryption(&mut schema);
        assert_eq!(schema, expected);
    }
}
