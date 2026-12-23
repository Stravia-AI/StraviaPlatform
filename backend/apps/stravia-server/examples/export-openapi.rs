use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::PathBuf};

fn required_text(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

// 校验实际序列化的文档，而不是 derive 输入；拒绝缺字段、默认库信息和悬空引用。
fn validate(surface: &str, doc: &Value) -> Result<()> {
    ensure!(doc["openapi"] == "3.1.0", "expected OpenAPI 3.1.0");
    let info = &doc["info"];
    ensure!(
        info["title"]
            .as_str()
            .is_some_and(|t| t.starts_with("Stravia "))
            && info["version"] == env!("CARGO_PKG_VERSION")
            && required_text(&info["description"])
            && info["license"]["name"] == env!("CARGO_PKG_LICENSE")
            && info["license"]["identifier"] == env!("CARGO_PKG_LICENSE")
            && !info.to_string().to_lowercase().contains("utoipa"),
        "invalid Stravia info: {surface}"
    );
    let paths = doc["paths"].as_object().context("missing paths")?;
    ensure!(surface != "admin" || !paths.is_empty(), "no admin paths");
    for (path, item) in paths {
        ensure!(path.starts_with('/'), "invalid path {path}");
        for (method, operation) in item.as_object().context("invalid path item")? {
            if matches!(
                method.as_str(),
                "summary" | "description" | "servers" | "parameters"
            ) || method.starts_with("x-")
            {
                continue;
            }
            ensure!(
                matches!(
                    method.as_str(),
                    "get" | "put" | "post" | "delete" | "patch" | "head" | "options" | "trace"
                ),
                "invalid method {method}"
            );
            ensure!(
                required_text(&operation["operationId"]),
                "missing operationId: {method} {path}"
            );
            let responses = operation["responses"]
                .as_object()
                .context("missing responses")?;
            ensure!(!responses.is_empty(), "empty responses for {method} {path}");
            for (status, response) in responses {
                ensure!(
                    required_text(&response["description"]),
                    "missing response description: {method} {path} {status}"
                );
            }
            for param in operation["parameters"].as_array().into_iter().flatten() {
                ensure!(
                    required_text(&param["name"]) && required_text(&param["in"]),
                    "invalid parameter: {method} {path}"
                );
                if param["in"] == "path" {
                    ensure!(
                        param["required"] == true
                            && path.contains(&format!("{{{}}}", param["name"].as_str().unwrap())),
                        "invalid path parameter: {method} {path}"
                    );
                }
            }
            if let Some(body) = operation.get("requestBody") {
                ensure!(
                    body["content"].is_object(),
                    "missing request content: {method} {path}"
                );
            }
            if surface == "admin" {
                let schemes = &doc["components"]["securitySchemes"];
                let security = operation["security"]
                    .as_array()
                    .context("missing admin security")?;
                let browser = if method == "get" {
                    serde_json::json!({"adminCookie":[]})
                } else {
                    serde_json::json!({"adminCookie":[],"csrf":[]})
                };
                let expected = match (method.as_str(), path.as_str()) {
                    ("get", "/cli/v2/catalog" | "/cli/v2/approvals/{id}/status")
                    | ("post", "/cli/v2/approvals") => serde_json::json!([{"cliOAuth":[]}]),
                    ("post", "/api-keys/{api_key_id}/reveal") => {
                        serde_json::json!([browser,{"desktopBearer":[]},{"cliOAuth":[],"stepUpApproval":[]}])
                    }
                    _ if matches!(
                        operation["x-stravia-guard"].as_str(),
                        Some("direct" | "confirm")
                    ) =>
                    {
                        serde_json::json!([browser,{"desktopBearer":[]},{"cliOAuth":[]}])
                    }
                    _ => serde_json::json!([browser,{"desktopBearer":[]}]),
                };
                ensure!(
                    security == expected.as_array().unwrap()
                        && schemes["cliOAuth"]["scheme"] == "bearer"
                        && schemes["stepUpApproval"]["name"] == "x-stravia-approval"
                        && schemes["stepUpApproval"]["in"] == "header"
                        && schemes["adminCookie"]["in"] == "cookie"
                        && schemes["csrf"]["in"] == "header"
                        && schemes["desktopBearer"]["scheme"] == "bearer",
                    "invalid admin authentication: {method} {path}"
                );
            }
        }
    }
    validate_refs(doc, doc)
}

fn validate_refs(doc: &Value, node: &Value) -> Result<()> {
    match node {
        Value::Object(fields) => {
            if let Some(reference) = fields.get("$ref") {
                ensure!(
                    reference
                        .as_str()
                        .and_then(|r| r.strip_prefix('#'))
                        .and_then(|r| doc.pointer(r))
                        .is_some(),
                    "unresolved reference {reference}"
                );
            }
            for value in fields.values() {
                validate_refs(doc, value)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                validate_refs(doc, value)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn main() -> Result<()> {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("expected an output directory")?,
    );
    fs::create_dir_all(&dir)?;
    for (surface, doc) in stravia_server::operations::documents(None)? {
        let mut value = serde_json::to_value(doc)?;
        validate(surface, &value)?;
        value.sort_all_objects();
        let mut bytes = serde_json::to_vec_pretty(&value)?;
        bytes.push(b'\n');
        fs::write(dir.join(format!("openapi.{surface}.json")), bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_missing_response_description_default_info_and_unprotected_writes() -> Result<()> {
        for (surface, doc) in stravia_server::operations::documents(None)? {
            let doc = serde_json::to_value(doc)?;
            validate(surface, &doc)?;
            if surface != "admin" {
                continue;
            }
            for pointer in [
                "/paths/~1projects/get/responses/200/description",
                "/paths/~1projects/post/responses/default/description",
                "/paths/~1projects/post/security",
                "/info/version",
            ] {
                let mut broken = doc.clone();
                broken.pointer_mut(pointer).context("missing field")?.take();
                assert!(validate(surface, &broken).is_err(), "accepted {pointer}");
            }
            let mut broken = doc;
            broken["info"]["description"] = "utoipa-axum".into();
            assert!(validate(surface, &broken).is_err());
        }
        Ok(())
    }
}
