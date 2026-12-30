//! 只保留目标操作可达的 schema，兼容返回完整目录的旧实例。
use serde_json::{Value, json};
use std::collections::BTreeSet;
fn references(value: &Value, todo: &mut BTreeSet<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|v| references(v, todo)),
        Value::Object(fields) => {
            if let Some(name) = value["$ref"]
                .as_str()
                .and_then(|s| s.strip_prefix("#/components/schemas/"))
            {
                todo.insert(
                    name.split('/')
                        .next()
                        .unwrap_or_default()
                        .replace("~1", "/")
                        .replace("~0", "~"),
                );
            }
            fields.values().for_each(|v| references(v, todo));
        }
        _ => (),
    }
}
pub fn attach(op: &mut Value, mut components: Value) {
    let mut todo = BTreeSet::new();
    references(op, &mut todo);
    let mut schemas = serde_json::Map::new();
    if let Some(all) = components.get_mut("schemas").and_then(Value::as_object_mut) {
        while let Some(name) = todo.pop_first() {
            if let Some(value) = all.remove(&name) {
                references(&value, &mut todo);
                schemas.insert(name, value);
            }
        }
    }
    op["components"] = json!({"schemas":schemas});
}
fn resolve<'a>(op: &'a Value, schema: &'a Value) -> &'a Value {
    schema["$ref"]
        .as_str()
        .and_then(|s| s.strip_prefix('#'))
        .and_then(|s| op.pointer(s))
        .unwrap_or(schema)
}
fn brief(op: &Value, schema: &Value) -> Value {
    let schema = resolve(op, schema);
    let mut out = json!({});
    for k in ["type", "enum", "default"] {
        if let Some(v) = schema.get(k) {
            out[k] = v.clone();
        }
    }
    if let Some(s) = schema["description"].as_str() {
        out["description"] = json!(s.chars().take(96).collect::<String>());
    }
    if out.get("type").is_none() {
        out["type"] = if schema["enum"].is_array() {
            json!("string")
        } else if schema["properties"].is_object() {
            json!("object")
        } else {
            json!("json")
        };
    }
    out
}
pub fn skeleton(op: &Value) -> Value {
    let mut params = Vec::new();
    for p in op["params"].as_array().into_iter().flatten() {
        let mut v = brief(op, p.get("schema").unwrap_or(p));
        for k in ["name", "in", "required"] {
            v[k] = p[k].clone();
        }
        if let Some(s) = p["description"].as_str() {
            v["description"] = json!(s.chars().take(160).collect::<String>());
        }
        params.push(v);
    }
    let body = resolve(op, &op["request_schema"]);
    for (k, schema) in body["properties"].as_object().into_iter().flatten() {
        let mut v = brief(op, schema);
        v["name"] = json!(k);
        v["in"] = json!("body");
        v["required"] = json!(
            body["required"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s == k))
        );
        params.push(v);
    }
    let mut result = json!({"params":params});
    for key in [
        "operation_id",
        "command_path",
        "method",
        "path_template",
        "summary",
        "request_body_required",
        "guard",
        "secret_output",
        "cli_auth_supported",
        "timeout_hint_secs",
        "response_mode",
    ] {
        if let Some(v) = op.get(key) {
            result[key] = v.clone();
        }
    }
    result
}

/// 只从已授权操作的闭包选取命名类型，禁止凭名称探测无关类型。
pub fn section(mut op: Value, section: &str, name: Option<&str>) -> Option<Value> {
    if section == "skeleton" {
        return Some(skeleton(&op));
    }
    let mut components = op.as_object_mut()?.remove("components").unwrap_or_default();
    let fields = op.as_object_mut()?;
    if section == "request" {
        fields.remove("response_schema");
    }
    if section == "response" {
        for key in [
            "params",
            "request_schema",
            "request_body_required",
            "candidate_sources",
        ] {
            fields.remove(key);
        }
    }
    attach(&mut op, components.take());
    if let Some(name) = name {
        let schema = op["components"]["schemas"].get(name)?.clone();
        let mut selected =
            json!({"operation_id":op["operation_id"],"schema_name":name,"schema":schema});
        attach(&mut selected, op["components"].take());
        return Some(selected);
    }
    Some(op)
}
pub type Groups = std::collections::BTreeMap<String, Group>;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Group {
    pub count: usize,
    pub summary: String,
}

/// 用可见子命令举例，避免向低权限用户提示不可见操作。
pub fn add_group(groups: &mut Groups, root: &str, action: &str) {
    let group = groups.entry(root.to_owned()).or_default();
    group.count += 1;
    if group.summary.len() < 24
        && !action.is_empty()
        && !group.summary.split(", ").any(|s| s == action)
    {
        if !group.summary.is_empty() {
            group.summary.push_str(", ");
        }
        group.summary.extend(action.chars().take(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cyclic_closure_and_skeleton() {
        let mut op = json!({"request_schema":{"$ref":"#/components/schemas/A"}});
        let components = json!({"schemas":{"A":{"properties":{"mode":{"$ref":"#/components/schemas/B"}},"required":["mode"]},"B":{"enum":["one"],"another":{"$ref":"#/components/schemas/A"}},"unused":"x".repeat(20000)}});
        attach(&mut op, components);
        assert_eq!(op["components"]["schemas"].as_object().unwrap().len(), 2);
        assert!(op.to_string().len() < 15000);
        let v = skeleton(&op);
        assert_eq!(v["params"][0]["required"], true);
        assert_eq!(v["params"][0]["enum"][0], "one");
        assert!(v.to_string().len() < op.to_string().len());
    }
}
