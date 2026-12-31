use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::Path};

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
    let dir = std::env::args_os()
        .nth(1)
        .context("expected an output directory")?;
    export(Path::new(&dir))
}

fn export(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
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

    // OAI 官方快照（Apache-2.0），来源和版本见各文件的 $id。schema-base 还校验内嵌 Schema Object。
    fn openapi_validator() -> Result<jsonschema::Validator> {
        let mut resources = jsonschema::Registry::new();
        for source in [
            include_str!("../tests/openapi/schema.json"),
            include_str!("../tests/openapi/dialect.json"),
            include_str!("../tests/openapi/meta.json"),
        ] {
            let schema: Value = serde_json::from_str(source)?;
            let id = schema["$id"]
                .as_str()
                .context("missing schema id")?
                .to_owned();
            resources = resources.add(id, schema)?;
        }
        let base = serde_json::from_str(include_str!("../tests/openapi/schema-base.json"))?;
        Ok(jsonschema::options()
            .offline()
            .with_registry(&resources.prepare()?)
            .build(&base)?)
    }

    #[test]
    fn exported_documents_follow_openapi_31_offline() -> Result<()> {
        let validator = openapi_validator()?;
        let dir = tempfile::tempdir()?;
        export(dir.path())?;
        for surface in ["Admin", "User", "Public"] {
            let file = format!("openapi.{}.json", surface.to_ascii_lowercase());
            let mut doc: Value = serde_json::from_slice(&fs::read(dir.path().join(&file))?)?;
            if let Err(error) = validator.validate(&doc) {
                anyhow::bail!("{file} at {}: {error}", error.instance_path());
            }
            assert_eq!(doc["info"]["title"], format!("Stravia {surface}"));
            if surface == "Admin" {
                for name in ["NewProvider", "ProviderPatch", "ManagedProvider"] {
                    let model = &doc["components"]["schemas"][name];
                    let field = &model["properties"]["rpm_limit"];
                    assert_eq!(field["minimum"], 1);
                    assert_eq!(field["format"], "int32");
                    assert_eq!(field["type"], serde_json::json!(["integer", "null"]));
                    assert!(
                        !model["required"]
                            .as_array()
                            .is_some_and(|keys| keys.iter().any(|key| key == "rpm_limit"))
                    );
                }
                let operation = &mut doc["paths"]["/projects"]["get"];
                assert_eq!(operation["operationId"], "project_list");
                let responses = &mut operation["responses"];
                assert!(responses["default"]["content"]["application/json"]["schema"].is_object());
                let schema = &mut responses["200"]["content"]["application/json"]["schema"];
                assert!(schema.is_object());
                // 验证方言确实生效，而不只是允许任意对象作为 schema。
                schema["type"] = "invalid".into();
                assert!(!validator.is_valid(&doc));
            }
        }
        Ok(())
    }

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
