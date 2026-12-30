//! 结构化输出的投影只作用于展示层，不影响确认、文件交付和错误回执。
use crate::{Error, Options, Result};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal},
    sync::OnceLock,
};

#[derive(Default)]
struct Format {
    fields: Vec<String>,
    quiet: bool,
    no_headers: bool,
    structured: bool,
}
static FORMAT: OnceLock<Format> = OnceLock::new();

pub fn configure(o: &Options) -> Result<bool> {
    let fields = o.fields.clone();
    if fields
        .iter()
        .any(|f| f.split('.').any(str::is_empty) || f.split('.').count() > 32)
    {
        return Err(Error::Usage("Expected --fields name,nested.field"));
    }
    let json = o.json || !fields.is_empty() || (!o.text && !io::stdout().is_terminal());
    FORMAT
        .set(Format {
            fields,
            quiet: o.quiet,
            no_headers: o.no_headers,
            structured: json,
        })
        .map_err(|_| Error::Failed("Output already configured."))?;
    Ok(json)
}
pub fn quiet() -> bool {
    FORMAT.get().is_some_and(|f| f.quiet)
}
pub fn no_headers() -> bool {
    FORMAT.get().is_some_and(|f| f.no_headers)
}
pub fn structured() -> bool {
    FORMAT
        .get()
        .map_or_else(|| !io::stdout().is_terminal(), |f| f.structured)
}
pub fn fields() -> Option<&'static [String]> {
    FORMAT
        .get()
        .filter(|f| !f.fields.is_empty())
        .map(|f| f.fields.as_slice())
}

pub fn project(v: &Value, paths: &[String]) -> Value {
    if let Some(rows) = v.as_array() {
        return Value::Array(rows.iter().map(|row| project(row, paths)).collect());
    }
    let mut out = json!({});
    for path in paths {
        let key = path.split('.').next().unwrap();
        if out.get(key).is_some() {
            continue;
        }
        if let Some(value) = v.get(key) {
            out[key] = if paths.iter().any(|p| p == key) {
                value.clone()
            } else {
                let nested = paths
                    .iter()
                    .filter_map(|p| p.strip_prefix(key)?.strip_prefix('.').map(str::to_owned))
                    .collect::<Vec<_>>();
                project(value, &nested)
            };
        }
    }
    out
}

pub fn clap_error(error: &clap::Error) -> Error {
    use clap::error::{ContextKind as K, ContextValue as V, ErrorKind};
    // 仅取 Clap 生成的参数名和候选项，不打印用户误粘贴的正文或凭据。
    let suggestion = [K::SuggestedSubcommand, K::SuggestedArg, K::SuggestedValue]
        .into_iter()
        .find_map(|k| match error.get(k) {
            Some(V::String(s)) => Some(s.clone()),
            Some(V::Strings(s)) => s.last().cloned(),
            _ => None,
        });
    let field = match error.get(K::InvalidArg) {
        Some(V::String(s)) if error.kind() != ErrorKind::UnknownArgument => Some(s.clone()),
        Some(V::Strings(s)) => Some(s.join(", ")),
        _ => None,
    };
    let message = match error.kind() {
        ErrorKind::InvalidSubcommand => "Unknown subcommand.",
        ErrorKind::UnknownArgument => "Unknown argument.",
        ErrorKind::MissingRequiredArgument => "Missing required argument.",
        ErrorKind::MissingSubcommand => "Expected a subcommand.",
        ErrorKind::ArgumentConflict => "Conflicting arguments.",
        _ => "Invalid command argument.",
    };
    Error::Remote(
        2,
        json!({"message":message,"field":field,"did_you_mean":suggestion,"choices":match error.get(K::ValidValue){Some(V::Strings(v))=>Some(v),_=>None}}),
    )
}

fn project_recovery(code: &str) -> Option<(&'static str, &'static str)> {
    match code {
        "project_required" => Some((
            "Specify --project ID or bind an existing project with OAuth.",
            "stravia init",
        )),
        "project_key_mismatch" => Some((
            "Check the active profile and use the key's own project.",
            "stravia status",
        )),
        "project_access_denied" => Some((
            "Check the profile and list visible projects with OAuth before retrying.",
            "stravia project list",
        )),
        _ => None,
    }
}

pub fn envelope(error: &Error) -> (u8, Value) {
    let (exit, message) = match error {
        Error::Usage(s) => (2, *s),
        Error::LoginRequired => (
            3,
            "Not signed in or session expired. Run `stravia auth login`.",
        ),
        Error::Denied => (4, "Access denied."),
        Error::ProjectDenied => (4, "Project not found or access denied."),
        Error::ProjectRequired => (
            4,
            "A project API key requires --project ID or a local binding.",
        ),
        Error::ToolDisabled => (4, "Tool disabled locally. Check [tools] preferences."),
        Error::Management(code, s) => (*code, s.as_str()),
        Error::ToolFailed(s) => (1, s.as_str()),
        Error::Failed(s) => (1, *s),
        Error::Remote(code, v) => (*code, v["message"].as_str().unwrap_or("Request rejected.")),
    };
    let (code, hint, cmd) = match exit {
        2 => (
            "usage_error",
            "Check arguments with --help.",
            "stravia --help",
        ),
        3 => ("login_required", "Sign in again.", "stravia auth login"),
        4 => (
            "access_denied",
            "Check the active profile and project.",
            "stravia status",
        ),
        5..=7 => (
            "operation_incomplete",
            "Do not retry blindly. Check the resource first.",
            "stravia status",
        ),
        _ => (
            "command_failed",
            "Check the instance and command details.",
            "stravia status",
        ),
    };
    let mut value = json!({"code":code,"message":message,"params":{},"field":null,"hint":hint,"retryable":false,"suggested_cmd":cmd,"did_you_mean":null});
    if let Error::Remote(_, Value::Object(fields)) = error {
        for (key, v) in fields {
            if !v.is_null() {
                value[key] = v.clone();
            }
        }
    }
    if matches!(error, Error::ProjectRequired) {
        value["code"] = json!("project_required");
        value["commit_state"] = json!("none");
    }
    if matches!(error, Error::ProjectDenied) {
        value["code"] = json!("project_access_denied");
        value["commit_state"] = json!("none");
    }
    if exit == 4
        && let Some((hint, cmd)) = value["code"].as_str().and_then(project_recovery)
    {
        value["hint"] = json!(hint);
        value["suggested_cmd"] = json!(cmd);
    }
    if matches!(
        value["code"].as_str(),
        Some("invalid_stats_query" | "invalid_observation_window")
    ) && let Some(hint) = value["params"]["hint"].as_str()
    {
        value["hint"] = json!(hint);
    }
    if (5..=7).contains(&exit) {
        value["hint"] = json!(hint);
        value["retryable"] = json!(false);
    }
    (exit, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_projection() {
        assert_eq!(
            project(
                &json!({"a":1,"b":[{"c":2,"d":3}]}),
                &["a".into(), "b.c".into()]
            ),
            json!({"a":1,"b":[{"c":2}]})
        );
    }
    #[test]
    fn project_recovery_uses_only_local_commands() {
        use reqwest::StatusCode;
        for (status, code, cmd) in [
            (
                StatusCode::FORBIDDEN,
                "project_key_mismatch",
                "stravia status",
            ),
            (
                StatusCode::NOT_FOUND,
                "project_not_found",
                "stravia project list",
            ),
            (StatusCode::FORBIDDEN, "project_required", "stravia init"),
        ] {
            let error = crate::admin::http_error(
                status,
                json!({"code":code,"message":"private-id","params":{"project":"private-id"},"hint":"private-id","suggested_cmd":"private-id"}),
                false,
            );
            let (exit, body) = envelope(&error);
            assert_eq!(exit, 4);
            assert_eq!(body["suggested_cmd"], cmd);
            assert!(!body.to_string().contains("private-id"));
        }
        assert_eq!(
            envelope(&Error::ProjectRequired).1["suggested_cmd"],
            "stravia init"
        );
        assert_eq!(
            envelope(&Error::ProjectDenied).1["suggested_cmd"],
            "stravia project list"
        );
        assert_eq!(
            envelope(&crate::admin::http_error(
                StatusCode::NOT_FOUND,
                json!({"code":"not_found","message":"Other resource"}),
                false
            ))
            .0,
            1
        );
    }
    #[test]
    fn project_visibility_and_absence_are_indistinguishable() {
        const FORBIDDEN: reqwest::StatusCode = reqwest::StatusCode::FORBIDDEN;
        const NOT_FOUND: reqwest::StatusCode = reqwest::StatusCode::NOT_FOUND;
        let expected = envelope(&Error::ProjectDenied);
        for (status, body, scoped) in [
            (FORBIDDEN, json!({"error":"forbidden"}), true),
            (NOT_FOUND, json!({"code":"HTTP_404"}), true),
            (FORBIDDEN, json!({"code":"project_forbidden"}), false),
            (
                NOT_FOUND,
                json!({"code":"PROJECT_NOT_FOUND","params":{"project_id":"private"}}),
                false,
            ),
            (NOT_FOUND, json!({"code":"project_not_found"}), false),
        ] {
            let error = crate::admin::project_rejection(status, &body, scoped).unwrap();
            assert_eq!(envelope(&error), expected);
        }
        for state in ["committed", "unknown", "partial"] {
            assert!(
                crate::admin::project_rejection(FORBIDDEN, &json!({"commit_state":state}), true)
                    .is_none()
            );
        }
        assert!(
            crate::admin::project_rejection(
                NOT_FOUND,
                &json!({"code":"custom_credential_rule_not_found"}),
                false
            )
            .is_none()
        );
    }

    #[test]
    fn preserves_details() {
        let e = crate::admin::http_error(
            reqwest::StatusCode::CONFLICT,
            json!({"code":"stale","field":"revision","params":{"current_revision":3},"message":"Conflict","hint":"Refresh","retryable":true}),
            true,
        );
        let (_, v) = envelope(&e);
        assert_eq!(v["field"], "revision");
        assert_eq!(v["params"]["current_revision"], 3);
        assert_eq!(v["hint"], "Refresh");
        assert_eq!(v["retryable"], true);
    }
}
