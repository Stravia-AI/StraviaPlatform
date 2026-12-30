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
            Some(V::Strings(s)) => s.first().cloned(),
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

pub fn envelope(error: &Error) -> (u8, Value) {
    let (exit, message) = match error {
        Error::Usage(s) => (2, *s),
        Error::LoginRequired => (
            3,
            "Not signed in or session expired. Run `stravia auth login`.",
        ),
        Error::Denied => (4, "Access denied."),
        Error::ProjectDenied => (4, "Project not found or access denied."),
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
