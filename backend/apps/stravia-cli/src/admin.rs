//! 将 v2 元数据归一成单个同源请求。确认和审批后只能发送这个请求。
mod account;
use crate::{
    Error, Result,
    api::Api,
    catalog::{INVALID, Kind, Parameter, segment},
    credentials::Credentials,
    print_json,
};
use clap::{Arg, ArgAction, ArgMatches, Command};
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use stravia_api_contract::receipt::{MediaReceipt, SystemReceipt};
use stravia_api_contract::{
    credential_text, observation_output,
    operation::{Profile, Scope, plugin_upload},
    plugin_output, rule_identity, web_output, worker_redaction,
};
use tokio_util::io::{StreamReader, SyncIoBridge};

#[derive(PartialEq, Eq)]
enum Guard {
    Direct,
    Confirm,
    Approval,
}

#[derive(Deserialize)]
pub(super) struct CommandMeta<'a> {
    pub operation_id: &'a str,
    #[serde(borrow)]
    pub command_path: Vec<&'a str>,
    pub guard: &'a str,
    pub cli_auth_supported: bool,
    method: &'a str,
    path_template: &'a str,
    secret_output: bool,
    permissions: Vec<Permission<'a>>,
    params: Vec<Param<'a>>,
    idempotency: Option<&'a str>,
    request_schema: Option<serde::de::IgnoredAny>,
    response_mode: Option<&'a str>,
    timeout_hint_secs: Option<u64>,
    #[serde(default)]
    request_body_required: bool,
}

#[derive(Deserialize)]
struct Permission<'a> {
    action: &'a str,
    resource: Option<&'a str>,
}

#[derive(Deserialize)]
struct Param<'a> {
    name: &'a str,
    #[serde(rename = "in")]
    location: &'a str,
    #[serde(default)]
    required: bool,
    description: Option<&'a str>,
    schema: Option<Value>,
}

pub(super) struct Operation {
    method: Method,
    route: String,
    profile: Profile,
    scope: Scope,
    guard: Guard,
    secret: bool,
    request_key: bool,
    binary: bool,
    timeout_hint_secs: Option<u64>,
    write: bool,
}

pub(super) struct Context<'a> {
    pub api: &'a Api,
    pub credentials: &'a Credentials,
    pub project: Option<&'a str>,
    pub json: bool,
    pub global: bool,
    pub read_only: bool,
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().ok_or(INVALID)
}

impl Operation {
    pub(super) fn parse(meta: &CommandMeta<'_>) -> Result<(Self, Vec<Parameter>)> {
        if !meta.cli_auth_supported {
            return Err(INVALID);
        }
        let method = meta.method.parse::<Method>().map_err(|_| INVALID)?;
        let route = meta
            .path_template
            .strip_prefix('/')
            .ok_or(INVALID)?
            .to_owned();
        if matches!(route.split('/').next(), Some("cli" | "auth")) {
            return Err(INVALID);
        }
        let profile = Profile::resolve(method.as_str(), &route, meta.operation_id);
        let guard = match meta.guard {
            "direct" => Guard::Direct,
            "confirm" => Guard::Confirm,
            "step_up_approval" => Guard::Approval,
            _ => return Err(INVALID),
        };
        // 精确匹配的内置签发操作即使目录降级也不得将票据打印到终端。
        let ticket = profile == Profile::Diagnostic && method == Method::POST;
        let secret = meta.secret_output || ticket;
        let permissions = &meta.permissions;
        if permissions.is_empty() {
            return Err(INVALID);
        }
        let read = permissions.iter().all(|p| p.action == "read");
        let write = ticket
            || !read
            || !matches!(
                method,
                Method::GET | Method::HEAD | Method::OPTIONS | Method::POST
            );
        if route == "catalog/providers/{provider_id}/logo" {
            return Err(INVALID);
        }
        if let Profile::System(id, _) = profile {
            if meta.operation_id != id {
                return Err(INVALID);
            }
            let writes = method == Method::PUT || route == "updates/check";
            if write != writes
                || secret
                || guard
                    != if writes {
                        Guard::Confirm
                    } else {
                        Guard::Direct
                    }
            {
                return Err(INVALID);
            }
        }
        if (route.ends_with("/reveal") || guard == Guard::Approval) && !secret {
            return Err(INVALID);
        }
        let explicit_project = permissions
            .iter()
            .any(|p| p.resource == Some("project") && p.action != "read");
        let implicit_project =
            !explicit_project && meta.params.iter().any(|p| p.name == "project_id");
        let op = Self {
            profile,
            scope: profile.scope(&route, implicit_project),
            method,
            route,
            guard,
            secret,
            request_key: write
                && meta.idempotency == Some("request_key")
                && meta.request_schema.is_some(),
            binary: meta.response_mode == Some("binary"),
            timeout_hint_secs: meta.timeout_hint_secs,
            write,
        };
        let mut args = Vec::new();
        for p in &meta.params {
            let field = p.name;
            let kind = match p.location {
                "path" => Kind::Positional,
                "query"
                    if op.profile == Profile::Observation
                        && field == "ids"
                        && op.route == "observations/contents" =>
                {
                    Kind::Positional
                }
                "header"
                    if op.profile == Profile::Observation
                        && field.eq_ignore_ascii_case("if-none-match")
                        && op.route == "observations/contents" =>
                {
                    continue;
                }
                "query" => Kind::Option,
                "header" if field == "x-stravia-approval" => continue,
                _ => return Err(INVALID),
            };
            if field == "project_id" && !explicit_project {
                continue;
            }
            let mut param =
                Parameter::management(field, kind, kind == Kind::Positional || p.required);
            if kind == Kind::Option
                && let Some(schema) = &p.schema
            {
                if schema["type"] == "boolean" {
                    param.choices = vec!["true".into(), "false".into()];
                } else if let Some(values) = schema["enum"].as_array()
                    && values.iter().all(|v| v.as_str().is_some_and(segment))
                {
                    param.choices = values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                }
            }
            if let Some(description) = p.description.filter(|s| !s.trim().is_empty()) {
                param.help = description.into();
            }
            if matches!(profile, Profile::System(_, SystemReceipt::Notes)) && field == "version" {
                param.name = "target-version".into();
            }
            args.push(param);
        }
        if profile.stats() {
            let option = |name: &str| {
                args.iter()
                    .position(|p| p.kind == Kind::Option && p.name == name)
            };
            if let (Some(start), Some(end)) = (option("start-at"), option("end-at")) {
                args[start].requires = Some("end-at".into());
                args[end].requires = Some("start-at".into());
            }
        }
        if meta.request_schema.is_some() {
            args.push(Parameter::management(
                "input",
                Kind::Input,
                meta.request_body_required,
            ));
        }
        if plugin_upload(&op.route) {
            let input = args
                .iter_mut()
                .find(|arg| arg.kind == Kind::Input)
                .ok_or(INVALID)?;
            input.help = "Wasm or Zstd file, or - for stdin (64 MiB maximum).".into();
        }
        Ok((op, args))
    }
    pub(super) fn valid(&self, args: &[Parameter]) -> bool {
        self.route.split('/').all(|s| {
            segment(s)
                || placeholder(s).is_some_and(|k| {
                    (k == "project_id" && self.scope == Scope::Project)
                        || args.iter().any(|a| {
                            a.kind == Kind::Positional && a.field.as_deref().unwrap_or(&a.name) == k
                        })
                })
        }) && args
            .iter()
            .all(|a| matches!(a.kind, Kind::Positional | Kind::Option | Kind::Input))
    }
    pub(super) fn supports_global(&self) -> bool {
        self.profile.system() || self.report()
    }
    pub(super) fn report(&self) -> bool {
        matches!(self.scope, Scope::Report | Scope::GlobalReport)
    }
    pub(super) fn project(&self, global: bool) -> bool {
        self.scope == Scope::Project || self.report() && !global
    }
    pub(super) fn decorate(&self, cmd: Command) -> Command {
        let cmd = cmd
            .arg(
                Arg::new("dry-run")
                    .long("dry-run")
                    .action(ArgAction::SetTrue)
                    .help("Preview locally without sending the operation."),
            )
            .arg(
                Arg::new("yes")
                    .long("yes")
                    .action(ArgAction::SetTrue)
                    .help("Confirm the change without a prompt."),
            )
            .arg(
                Arg::new("wait")
                    .long("wait")
                    .num_args(0..=1)
                    .default_missing_value("120")
                    .value_parser(clap::value_parser!(u32).range(1..=900))
                    .help("Wait for a server event stream (seconds)."),
            );
        let cmd =
            if !plugin_upload(&self.route) && cmd.get_arguments().any(|a| a.get_id() == "input") {
                cmd.mut_arg("input", |a| {
                    if a.is_required_set() {
                        a.required(false).required_unless_present("body")
                    } else {
                        a
                    }
                })
                .arg(
                    Arg::new("body")
                        .long("body")
                        .conflicts_with("input")
                        .help("Inline JSON (use --input - for sensitive data)."),
                )
            } else {
                cmd
            };
        let cmd =
            if self.request_key {
                cmd.arg(Arg::new("idempotency-key").long("idempotency-key").value_name("UUID")
                .help("Set request_id in the JSON body. Use a fresh UUID v4 for a new operation."))
            } else {
                cmd
            };
        let help =
            if self.profile == Profile::Diagnostic && self.method == Method::POST && !self.binary {
                "Redeem the one-time ticket and save the ZIP to a new private file."
            } else if matches!(
                self.route.as_str(),
                "performance/snapshot" | "performance/timeline" | "performance/export"
            ) {
                "Save the diagnostic to a new private file."
            } else {
                "Save a binary response to a new private file."
            };
        let cmd = cmd.arg(
            Arg::new("output")
                .long("output")
                .value_parser(clap::value_parser!(PathBuf))
                .help(help),
        );
        if self.secret && !self.binary {
            cmd.arg(
                Arg::new("to-file")
                    .conflicts_with("output")
                    .long("to-file")
                    .value_parser(clap::value_parser!(PathBuf))
                    .help("Save secret JSON to a new private file."),
            )
        } else {
            cmd
        }
    }

    fn apply_timeout(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match crate::timeout(self.timeout_hint_secs) {
            Some(duration) => request.timeout(duration),
            None => request,
        }
    }

    pub(super) async fn execute(
        &self,
        ctx: Context<'_>,
        args: &[Parameter],
        matches: &ArgMatches,
        mut stdout: impl Write,
    ) -> Result<()> {
        let dry = matches.get_flag("dry-run");
        let yes = matches.get_flag("yes");
        let wait = matches.get_one::<u32>("wait").copied();
        let output = matches.try_get_one::<PathBuf>("to-file").ok().flatten();
        if !dry && ctx.read_only && (self.write || self.guard != Guard::Direct) {
            return Err(Error::Failed("Write blocked by --read-only."));
        }
        if self.scope == Scope::GlobalReport && !ctx.global {
            return Err(Error::Usage("This view requires --global."));
        }
        // 扩展统计读取沿用脱敏和错误边界；仅内置路径约束业务数据形状。
        let report = !self.write && (self.profile.stats() || self.profile == Profile::Status);
        let observation = self.profile == Profile::Observation;
        let diagnostic = self.profile == Profile::Diagnostic;
        let binary_path = matches.get_one::<PathBuf>("output");
        if binary_path.is_some() && !self.binary && !diagnostic && self.secret {
            return Err(Error::Usage(
                "Use --to-file PATH instead of --output for secret JSON.",
            ));
        }
        let changes = observation && self.route == "observations/interactions/changes";
        let mut path = Vec::new();
        let mut target = None;
        for part in self.route.split('/') {
            if let Some(field) = placeholder(part) {
                if field == "project_id"
                    && let Some(id) = ctx.project
                {
                    path.push(id);
                    continue;
                }
                let param = args
                    .iter()
                    .find(|a| a.field.as_deref().unwrap_or(&a.name) == field)
                    .ok_or(INVALID)?;
                let value = matches
                    .get_one::<String>(&param.name)
                    .or_else(|| param.choices.first())
                    .ok_or(INVALID)?;
                if field == "api_key_id" {
                    target = Some(value.as_str());
                }
                path.push(value);
            } else {
                path.push(part);
            }
        }
        let mut query = Vec::new();
        if let Some(project) = ctx.project
            && !changes
            && !self.route.contains("{project_id}")
        {
            query.push(("project_id", project));
        }
        for arg in args {
            let field = arg.field.as_deref().unwrap_or(&arg.name);
            if arg.kind != Kind::Input
                && !self.route.split('/').any(|p| placeholder(p) == Some(field))
                && let Some(value) = matches.get_one::<String>(&arg.name)
            {
                query.push((field, value.as_str()));
            }
        }
        let redaction = self.profile == Profile::Redaction;
        let plugin = self.profile == Profile::Plugin;
        if plugin && path.iter().any(|v| !plugin_output::valid_id(v)) {
            return Err(Error::Usage(
                "Use plugin identifiers, not URLs or credentials.",
            ));
        }
        let system_key = if self.profile.system() && self.route == "settings/{key}" {
            let key = path.last().copied().ok_or(INVALID)?;
            if !stravia_api_contract::public_setting_key(key) {
                return Err(INVALID);
            }
            Some(key)
        } else {
            None
        };
        let media = matches!(self.profile, Profile::Media(_));
        if media
            && (path.iter().skip(1).any(|part| !segment(part))
                || (self.route == "media-understanding/{kind}"
                    && !path.last().is_some_and(|v| matches!(*v, "image" | "audio")))
                || query.iter().any(|(_, v)| !matches!(*v, "image" | "speech")))
        {
            return Err(INVALID);
        }
        let web = self.profile == Profile::Web;
        if web
            && path.iter().any(|v| {
                unsafe_worker_target(v) || url::Url::parse(v).is_ok() || v.contains(['/', '\\'])
            })
        {
            return Err(Error::Usage(
                "Use a web provider identifier, not a URL or credential.",
            ));
        }
        if (observation || diagnostic)
            && (ctx.project.is_some_and(observation_output::sensitive)
                || path.iter().any(|v| observation_output::sensitive(v))
                || query.iter().any(|(_, v)| observation_output::sensitive(v)))
        {
            return Err(Error::Usage(
                "Use observation identifiers, not credentials.",
            ));
        }
        let hub_credentials = self.route == "workers/hub-credentials";
        let gc = self.route == "workers/{worker_id}/storage/gc";
        let worker_model = gc || self.route.starts_with("workers/{worker_id}/model");
        let worker_response = worker_model
            || matches!(
                self.route.as_str(),
                "workers/{worker_id}/tasks" | "workers/events"
            );
        if worker_response
            && (path.iter().any(|v| unsafe_worker_target(v))
                || query.iter().any(|(_, v)| unsafe_worker_target(v)))
        {
            return Err(Error::Usage(
                "Use worker and model identifiers, not URLs or credentials.",
            ));
        }
        let (mut request, url) =
            ctx.api
                .admin_request(self.method.clone(), &path, query.iter().copied())?;
        request = self.apply_timeout(request);
        let mut may_write = self.write;
        let mut body = None;
        let input = matches.try_get_one::<PathBuf>("input").ok().flatten();
        let inline = matches.try_get_one::<String>("body").ok().flatten();
        if plugin_upload(&self.route) {
            let bytes = Input {
                input: input.ok_or(INVALID)?,
            }
            .bytes(64 * 1024 * 1024)?;
            let mime = if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                "application/zstd"
            } else {
                "application/wasm"
            };
            body = Some(json!({"size":bytes.len(),"content_type":mime}));
            request = request
                .header(reqwest::header::CONTENT_TYPE, mime)
                .body(bytes);
        } else if input.is_some() || inline.is_some() {
            let mut value = if let Some(raw) = inline {
                if raw.len() > 2 * 1024 * 1024 {
                    return Err(Error::Usage("Management input exceeds 2 MiB."));
                }
                serde_json::from_str(raw).map_err(|_| Error::Usage("Expected JSON in --body."))?
            } else {
                let source = Input {
                    input: input.ok_or(INVALID)?,
                };
                if self.method == Method::PUT && self.route == "account/preferences" {
                    serde_json::from_slice(&source.bytes(account::IMAGE_LIMIT as u64)?)
                        .map_err(|_| Error::Usage("Expected JSON in --input."))?
                } else {
                    source.read()?
                }
            };
            if self.request_key
                && let Some(key) = matches.get_one::<String>("idempotency-key")
            {
                set_request_key(&mut value, key)?;
            }
            if changes {
                let filters = value
                    .get_mut("filters")
                    .and_then(Value::as_object_mut)
                    .ok_or(Error::Usage("Expected filters in the JSON input."))?;
                if filters.contains_key("project")
                    || filters
                        .get("project_id")
                        .is_some_and(|v| !v.is_null() && v.as_str() != ctx.project)
                {
                    return Err(Error::Usage(
                        "Use --project or --global to select the observation scope.",
                    ));
                }
                if let Some(project) = ctx.project {
                    filters.insert("project_id".into(), json!(project));
                }
            }
            if gc && value["dry_run"] == true {
                may_write = false;
            }
            request = request.json(&value);
            if self.secret {
                value = secret_preview(&self.method, &self.route, &value);
            } else if self.profile.account() {
                account::preview(&self.route, &mut value);
            } else if plugin {
                // 正文未经服务端校验，只打印布尔开关，保留数据丢弃等确认语义。
                if let Some(fields) = value.as_object_mut() {
                    fields.retain(|key, v| {
                        matches!(
                            key.as_str(),
                            "allow_data_discard" | "enabled" | "include_prerelease" | "auto_update"
                        ) && v.is_boolean()
                    });
                } else {
                    value = json!("[redacted]");
                }
            } else if self.profile.system()
                || web
                || redaction
                || observation
                || media
                || diagnostic
                || hub_credentials
                || worker_model
                || self.route.starts_with("oauth/")
                || self.route.ends_with("/redaction/test")
            {
                value = Value::String("[redacted]".into());
            } else {
                if self.route.ends_with("/components/{component_id}/install")
                    && let Some(source) = value.get_mut("source")
                {
                    *source = json!("[redacted]");
                }
                redact(&mut value);
            }
            body = Some(value);
        }
        let scope = ctx.project.unwrap_or(if self.scope == Scope::CurrentUser {
            "current_user"
        } else {
            "global"
        });
        // 脱敏操作的自由路径和游标也可能是误粘贴的秘密；请求已经构造，预览仅显示模板。
        let template = redaction || diagnostic || self.profile.system();
        if template && (dry || self.guard == Guard::Confirm) {
            query.clear();
        }
        if dry {
            if report {
                for (_, value) in &mut query {
                    *value = "[redacted]";
                }
            }
            let path = if template {
                format!("/api/v1/{}", self.route)
            } else {
                url.path().to_owned()
            };
            return print_json(
                &json!({"instance":ctx.credentials.instance,"scope":scope,"method":self.method.as_str(),"path":path,"query":query,"body":body}),
            );
        }
        if self.guard == Guard::Confirm {
            confirm(
                &ctx.credentials.instance,
                scope,
                &self.method,
                &request_target(&url, template.then_some(&self.route)),
                body.as_ref(),
                yes,
            )?;
        }
        let bundle = diagnostic && self.method == Method::POST && binary_path.is_some();
        let output = if bundle { binary_path } else { output };
        let binary_file = if !diagnostic || self.binary {
            binary_path
                .map(|path| Destination::prepare(path))
                .transpose()
                .map_err(|_| {
                    Error::Failed("Choose a new writable --output path without symlinks.")
                })?
        } else {
            None
        };
        if diagnostic && self.secret && output.is_none() {
            return Err(Error::Usage(
                "Save the one-time ticket with --to-file PATH or download the ZIP with --output PATH.",
            ));
        }
        // 两个只读入口默认返回安全摘要；显式 --to-file 仍使用原有私有文件交付。
        let summary_only = self.secret
            && output.is_none()
            && matches!(
                self.route.as_str(),
                "oauth/sessions/{session_id}/status" | "connect-clients/preview"
            );
        let file = destination(
            self.secret && !summary_only && !self.binary,
            output.map(PathBuf::as_path),
            !media && io::stdout().is_terminal(),
        )?;
        if let Some(seconds) = wait {
            request = request.timeout(Duration::from_secs(seconds.into())).header(
                reqwest::header::ACCEPT,
                "text/event-stream, application/json",
            );
        }
        let mut approve = self.guard == Guard::Approval;
        let mut data = loop {
            let mut attempt = request.try_clone().ok_or(INVALID)?;
            let approval = if approve {
                if self.route != "api-keys/{api_key_id}/reveal"
                    || self.method != Method::POST
                    || body.is_some()
                {
                    return Err(Error::Denied);
                }
                Some(
                    approval(
                        &request_target(&url, None),
                        ctx.api,
                        ctx.credentials,
                        target.ok_or(INVALID)?,
                        ctx.project,
                    )
                    .await?,
                )
            } else {
                None
            };
            if let Some(value) = &approval {
                let mut header =
                    reqwest::header::HeaderValue::from_str(value).map_err(|_| INVALID)?;
                header.set_sensitive(true);
                attempt = attempt.header("x-stravia-approval", header);
            }
            attempt = if self.write || approve {
                attempt.bearer_auth(
                    ctx.credentials
                        .confirmed_token(ctx.api, approve || !yes)
                        .await?,
                )
            } else {
                attempt.bearer_auth(&ctx.credentials.access_token)
            };
            let response = attempt.send().await.map_err(|_| unknown(may_write))?;
            if response.status().is_success()
                && (self.binary || (!diagnostic && binary_content(&response)))
            {
                let summary = binary_response(response, binary_file, may_write).await?;
                if crate::output::quiet() {
                    return Ok(());
                }
                if ctx.json {
                    return print_json(&summary);
                }
                return writeln!(stdout, "{summary:#}")
                    .map_err(|_| Error::Failed("Cannot write command output."));
            }
            if diagnostic {
                let output = matches
                    .try_get_one::<PathBuf>("output")
                    .ok()
                    .flatten()
                    .filter(|_| !bundle);
                break diagnostic_response(
                    response,
                    &self.route,
                    may_write,
                    wait.is_some(),
                    output.map(PathBuf::as_path),
                )
                .await?;
            }
            let status = response.status();
            if status.is_success() {
                if binary_file.is_some() {
                    return Err(delivery_error(
                        may_write,
                        "Expected a binary response for --output. No file was saved.",
                    ));
                }
                if let Profile::System(_, receipt) = self.profile {
                    if event_stream(&response) {
                        return receipt_stream(
                            response,
                            may_write,
                            Events {
                                system: true,
                                ..Default::default()
                            },
                        )
                        .await;
                    }
                    let payload = Api::decode(response)
                        .await
                        .map_err(|_| system_error(&Value::Null, may_write, 1))?;
                    break system_receipt(payload, may_write, receipt, system_key)?;
                }
                if let Profile::Media(receipt) = self.profile {
                    // 静态媒体操作只交付 JSON，事件流不是可提交的结果。
                    if event_stream(&response) {
                        return receipt_stream(
                            response,
                            may_write,
                            Events {
                                media: true,
                                ..Default::default()
                            },
                        )
                        .await;
                    }
                    let mut value = Api::decode::<Value>(response)
                        .await
                        .map_err(|_| unknown(may_write))?;
                    break media_result(&mut value, may_write, receipt)?;
                }
                if self.profile.account() {
                    let max = if self.route == "account/preferences/background" {
                        account::IMAGE_LIMIT
                    } else {
                        4 * 1024 * 1024
                    };
                    let result = Api::decode_bounded(response, max)
                        .await
                        .map_err(|_| unknown(may_write))?;
                    break account::receipt(&self.route, may_write, result)?;
                }
                if redaction {
                    let value = Api::decode::<Value>(response)
                        .await
                        .map_err(|_| unknown(may_write))?;
                    break redaction_result(value, may_write, self.method == Method::DELETE)?;
                }
                // Web 只有 data 或删除的 204，不接受通用解码器的裸对象和携带恢复 ID 的 partial 结果。
                if web {
                    if self.method == Method::DELETE && status == StatusCode::NO_CONTENT {
                        break Value::Null;
                    }
                    let mut payload = Api::decode::<Value>(response)
                        .await
                        .map_err(|_| unknown(may_write))?;
                    if self.method == Method::DELETE
                        || !payload["error"].is_null()
                        || payload["data"].is_null()
                        || !payload["data"]["commit_state"].is_null()
                    {
                        return Err(unknown(may_write));
                    }
                    break payload["data"].take();
                }
                if report && status != StatusCode::OK {
                    return Err(unknown(false));
                }
                if observation
                    && matches!(
                        self.route.as_str(),
                        "observations/events" | "observations/interactions/{id}/live"
                    )
                {
                    break observation_stream(response, &self.route, wait.is_some()).await?;
                }
                if observation {
                    let envelope = Api::decode(response).await.map_err(|_| unknown(false))?;
                    break observation_data(envelope)?;
                }
                let result = decode(
                    response,
                    wait.is_some(),
                    may_write,
                    self.route == "workers/events",
                    plugin,
                )
                .await?;
                break if report {
                    report_data(result, &self.route)?
                } else {
                    result_data(result, may_write)?
                };
            }
            if report && !status.is_client_error() {
                return Err(failure(status, Value::Null, false));
            }
            if observation && !status.is_client_error() {
                return Err(match status {
                    StatusCode::UNAUTHORIZED => Error::LoginRequired,
                    StatusCode::FORBIDDEN => Error::Denied,
                    _ => unknown(false),
                });
            }
            let mut error = Api::decode::<Value>(response).await.unwrap_or_default();
            if !approve
                && status == StatusCode::FORBIDDEN
                && error["code"] == "STEP_UP_REQUIRED"
                && error["commit_state"] == "none"
                && self.secret
                && self.route == "api-keys/{api_key_id}/reveal"
            {
                approve = true;
                continue;
            }
            // 项目子资源（例如规则）自身也可能不存在；只有项目是唯一目标时才把无业务码的 404 归为项目拒绝。
            if let Some(tail) = self.route.strip_prefix("projects/{project_id}")
                && let Some(rejection) = project_rejection(
                    status,
                    &error,
                    status == StatusCode::FORBIDDEN || !tail.contains('{'),
                )
            {
                return Err(rejection);
            }
            // 审批和秘密响应的错误详情可能回显一次性凭据或上游明文；只保留状态与错误标识。
            if plugin {
                sanitize_plugin_failure(&mut error);
            }
            if self.profile.system() {
                return Err(system_error(&error, may_write, rejection_exit(status)));
            }
            if media {
                return Err(media_http_failure(status, &error, may_write));
            }
            if web && let Some(fields) = error.as_object_mut() {
                retain_error_status(fields);
                fields.insert(
                    "message".into(),
                    json!(if fields.get("code").and_then(Value::as_str)
                        == Some("upstream_unavailable")
                    {
                        "Web service is unavailable."
                    } else {
                        "Web operation failed."
                    }),
                );
                if let Some(code) = fields.get_mut("code")
                    && !code
                        .as_str()
                        .is_some_and(stravia_api_contract::public_errors::web::public)
                {
                    *code = json!("WEB_OPERATION_FAILED")
                }
            }
            if redaction {
                let code = error["code"]
                    .as_str()
                    .filter(|code| stravia_api_contract::public_errors::redaction::public(code))
                    .unwrap_or("REDACTION_FAILED");
                error = json!({"code":code,"message":"Redaction operation failed.","commit_state":if may_write{error["commit_state"].as_str().unwrap_or("unknown")}else{"none"},"retryable":error["retryable"].as_bool().unwrap_or(false)});
            }
            if self.profile.account()
                && let Some(fields) = error.as_object_mut()
            {
                fields.retain(|key, _| matches!(key.as_str(), "retryable" | "commit_state"));
                fields.insert("message".into(), json!("Account operation failed."));
                fields.insert("code".into(), json!(format!("HTTP_{}", status.as_u16())));
            }
            if (self.secret || hub_credentials || worker_response)
                && let Some(fields) = error.as_object_mut()
            {
                retain_error_status(fields);
                if let Some(message) = fields.get_mut("message") {
                    *message = if worker_response {
                        json!("Worker operation failed.")
                    } else {
                        json!("Secret operation failed.")
                    };
                }
                if let Some(code) = fields.get_mut("code")
                    && !code.as_str().is_some_and(|v| {
                        segment(v) && (!worker_response || !unsafe_worker_target(v))
                    })
                {
                    *code = json!("SECRET_OPERATION_FAILED");
                }
            }
            return Err(http_error(status, error, may_write));
        };
        if plugin {
            if data.is_null() && self.method != Method::DELETE {
                return Err(unknown(may_write));
            }
            let source_summary = self.method == Method::PATCH
                || self.route == "plugin-sources"
                || self.route.ends_with("/trust-confirm");
            check_plugin_result(&mut data, may_write, source_summary)?;
        }
        if web && self.method != Method::DELETE {
            if self.route.ends_with("/test")
                && data["success"] == false
                && data["latency_ms"].is_u64()
            {
                return Err(Error::Management(
                    6,
                    "Web provider connectivity test failed. commit_state=committed".into(),
                ));
            }
            if !data["error"].is_null()
                || (self.route.ends_with("/test") && data["success"] != true)
            {
                return Err(unknown(may_write));
            }
        }
        if summary_only {
            scrub_status(&mut data);
        }
        if web {
            web_output::scrub(&mut data, |_| "//[redacted]".into());
        }
        if media && !self.secret {
            web_output::scrub_public(&mut data);
        }
        if worker_response {
            check_worker_result(&mut data, may_write)?;
        }
        // 规则回执已按字段白名单净化；通用敏感词过滤会再次抹掉内置规则身份。
        if !self.secret && !report && !redaction && !self.profile.system() {
            if observation {
                check_observation_result(&self.route, &mut data)?;
            } else if !(plugin || web || media || worker_response) {
                redact_result(&mut data, self.profile == Profile::Worker);
            }
        }
        #[derive(serde::Serialize)]
        struct Output<'a> {
            instance: &'a str,
            project_id: Option<&'a str>,
            data: &'a Value,
        }
        let output = Output {
            instance: &ctx.credentials.instance,
            project_id: ctx.project,
            data: &data,
        };
        if let Some(file) = file {
            if bundle {
                return download_bundle(ctx.api, &data, file).await;
            }
            return file.publish(&output, self.write || approve);
        }
        if crate::output::quiet() {
            return Ok(());
        }
        if ctx.json {
            return print_json(&output);
        }
        if crate::output::no_headers() {
            return writeln!(stdout, "{data:#}")
                .map_err(|_| Error::Failed("Cannot write command output."));
        }
        writeln!(
            stdout,
            "Instance: {}\nScope: {}\n{:#}",
            ctx.credentials.instance.escape_debug(),
            scope.escape_debug(),
            data
        )
        .map_err(|_| Error::Failed("Cannot write command output."))
    }
}
// RequestKey 操作的服务端去重依据是 JSON request_id，而非 HTTP 头。
fn set_request_key(body: &mut Value, key: &str) -> Result<()> {
    let fields = body.as_object_mut().ok_or(Error::Usage(
        "Expected a JSON object for --idempotency-key.",
    ))?;
    if key.trim().is_empty() || fields.get("request_id").is_some_and(|v| v != key) {
        return Err(Error::Usage(
            "Provide a non-empty --idempotency-key matching request_id.",
        ));
    }
    fields.insert("request_id".into(), json!(key));
    Ok(())
}

fn placeholder(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
}

struct Input<'a> {
    input: &'a Path,
}

impl Input<'_> {
    /// 有界读取JSON；不回显解析错误、路径或原文。stdin 不能兼作确认输入。
    pub(crate) fn read(&self) -> Result<Value> {
        serde_json::from_slice::<Value>(&self.bytes(2 * 1024 * 1024)?)
            .map_err(|_| Error::Usage("Expected JSON in --input."))
    }
    fn bytes(&self, max: u64) -> Result<Vec<u8>> {
        let failed = |_| Error::Failed("Cannot read management input.");
        let mut bytes = Vec::new();
        if self.input.as_os_str() == "-" {
            io::stdin().lock().take(max + 1).read_to_end(&mut bytes)
        } else {
            crate::open_regular_file(self.input)
                .map_err(failed)?
                .0
                .take(max + 1)
                .read_to_end(&mut bytes)
        }
        .map_err(failed)?;
        if bytes.len() as u64 > max {
            return Err(Error::Usage(if max == 2 * 1024 * 1024 {
                "Management input exceeds 2 MiB."
            } else {
                if max == account::IMAGE_LIMIT as u64 {
                    "Preferences input exceeds the upload limit."
                } else {
                    "Plugin input exceeds 64 MiB."
                }
            }));
        }
        Ok(bytes)
    }
}

// 预检只打开父目录，审批和远端执行期间不产生任何文件。
pub(super) struct Destination<'a> {
    #[cfg(unix)]
    dir: std::os::fd::OwnedFd,
    path: &'a Path,
}

fn destination(secret: bool, path: Option<&Path>, tty: bool) -> Result<Option<Destination<'_>>> {
    if !secret {
        return Ok(None);
    }
    let Some(path) = path else {
        return if tty {
            Ok(None)
        } else {
            Err(Error::Usage(
                "Secret output requires a TTY or --to-file PATH. You can also copy it in Desktop.",
            ))
        };
    };
    Destination::prepare(path).map(Some).map_err(|_| {
        Error::Failed(
            "Cannot create private --to-file destination. Use a new file without symlinks.",
        )
    })
}

impl<'a> Destination<'a> {
    pub(super) fn publish_file(self, mut file: std::fs::File) -> io::Result<()> {
        use std::io::Seek;
        self.write(|out| {
            file.rewind()?;
            io::copy(&mut file, out)?;
            out.sync_all()
        })
    }

    #[cfg(unix)]
    pub(super) fn prepare(path: &'a Path) -> io::Result<Self> {
        use rustix::fs::{AtFlags, CWD, Mode, OFlags, openat, statat};
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = openat(CWD, ".", flags, Mode::empty())?;
        for part in path
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .components()
        {
            dir = openat(&dir, part.as_os_str(), flags, Mode::empty())?;
        }
        let path = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        match statat(&dir, path, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(rustix::io::Errno::NOENT) => Ok(Self { dir, path }),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(windows)]
    pub(super) fn prepare(path: &'a Path) -> io::Result<Self> {
        use std::os::windows::fs::MetadataExt;
        for parent in path
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
        {
            if std::fs::symlink_metadata(parent)?.file_attributes() & 0x400 != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self { path }),
            Err(e) => Err(e),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }

    fn publish(self, output: &impl serde::Serialize, committed: bool) -> Result<()> {
        self.write(|file| {
            serde_json::to_writer(&mut *file, output)?;
            file.sync_all()
        }).map_err(|_| {
            if committed {
                Error::Management(6, "commit_state=committed. Secret delivery failed. Do not retry blindly. Check the resource in Stravia first.".into())
            } else {
                Error::Failed("Cannot save secret output to --to-file. Choose a new file in a writable directory.")
            }
        })
    }

    #[cfg(unix)]
    fn write(self, write: impl FnOnce(&mut std::fs::File) -> io::Result<()>) -> io::Result<()> {
        use rustix::fs::{AtFlags, Mode, OFlags, linkat, openat, unlinkat};
        let name = format!(".stravia-{:032x}.tmp", rand::random::<u128>());
        let mut file = std::fs::File::from(openat(
            &self.dir,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        // 始终相对预检时锁定的目录发布。linkat 原子拒绝占位文件、符号链接及竞态创建。
        let result = write(&mut file).and_then(|()| {
            Ok(linkat(
                &self.dir,
                &name,
                &self.dir,
                self.path,
                AtFlags::empty(),
            )?)
        });
        unlinkat(&self.dir, &name, AtFlags::empty())?;
        result
    }

    #[cfg(windows)]
    fn write(self, write: impl FnOnce(&mut std::fs::File) -> io::Result<()>) -> io::Result<()> {
        Self::prepare(self.path)?;
        let mut temp = tempfile::NamedTempFile::new_in(
            self.path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        crate::credentials::restrict(None, temp.path())
            .map_err(|_| io::ErrorKind::PermissionDenied)?;
        write(temp.as_file_mut())?;
        temp.persist_noclobber(self.path).map_err(|e| e.error)?;
        Ok(())
    }
}

async fn approval(
    request_target: &str,
    api: &Api,
    credentials: &Credentials,
    target: &str,
    project: Option<&str>,
) -> Result<String> {
    let (request, _) = api.admin_request(
        Method::POST,
        &["cli", "v2", "approvals"],
        std::iter::empty(),
    )?;
    let request = request
        .json(&json!({"operation_id":"api_key_reveal","target_key":target,"project_id":project}));
    let issued: Value = api.control(request, &credentials.access_token).await?;
    let id = string(&issued, "id")?;
    let uri = string(&issued, "verification_uri")?;
    if !segment(id) || uri != format!("/cli/authorize?approval={id}") {
        return Err(INVALID);
    }
    let credential = string(&issued, "credential")?;
    if credential.is_empty() || uri.contains(credential) {
        return Err(INVALID);
    }
    let expires = issued["expires_at"].as_u64().ok_or(INVALID)?;
    eprintln!(
        "Approve POST {} in Stravia Desktop or open {}{}",
        request_target.escape_debug(),
        credentials.instance.escape_debug(),
        uri
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    loop {
        if tokio::time::Instant::now() >= deadline
            || std::time::UNIX_EPOCH
                .elapsed()
                .map_err(|_| Error::Failed("Invalid clock."))?
                .as_secs()
                >= expires
        {
            return Err(Error::Failed("Approval expired."));
        }
        let (request, _) = api.admin_request(
            Method::GET,
            &["cli", "v2", "approvals", id, "status"],
            std::iter::empty(),
        )?;
        let state: Value = api.control(request, &credentials.access_token).await?;
        match string(&state, "status")? {
            "approved" => return Ok(credential.to_owned()),
            "pending" => tokio::time::sleep(Duration::from_secs(1)).await,
            "denied" | "consumed" => return Err(Error::Denied),
            _ => return Err(INVALID),
        }
    }
}

// 只在回执边界识别失败。业务行中的历史错误与错误计数不是任务失败。
fn report_data(mut result: Value, route: &str) -> Result<Value> {
    fn failed(value: &Value) -> bool {
        ["error", "TaskError", "task_error"]
            .iter()
            .any(|&name| !value[name].is_null())
            || (value["code"].is_string()
                && value["message"].is_string()
                && value["commit_state"].is_string()
                && value["retryable"].is_boolean())
    }
    if failed(&result) {
        return Err(unknown(false));
    }
    let wrapped = result.get("data").is_some();
    let mut data = if route.starts_with("stats/") && wrapped {
        result["data"].take()
    } else {
        result
    };
    let rows = |valid: fn(&Value) -> bool| {
        wrapped && data.as_array().is_some_and(|items| items.iter().all(valid))
    };
    let valid = match route {
        "status" => data["status"].is_string() && data["version"].is_string(),
        "capabilities" => {
            matches!(data["edition"].as_str(), Some("ce" | "commercial"))
                && data["auth_mode"].is_string()
                && data["capabilities"]
                    .as_array()
                    .is_some_and(|v| v.iter().all(Value::is_string))
                && ["license_status", "license_tier", "degraded_reason"]
                    .iter()
                    .all(|&k| data.get(k).is_some_and(|v| v.is_null() || v.is_string()))
        }
        "instance-window" => {
            ["version", "window_seconds", "total"]
                .iter()
                .all(|&k| data[k].is_u64())
                && ["available", "limit", "earliest_release_at_ms"]
                    .iter()
                    .all(|&k| data.get(k).is_some_and(|v| v.is_null() || v.is_u64()))
        }
        "stats/runtime-resources" => {
            wrapped
                && (data.is_null()
                    || data["info"].is_object()
                        && data["current"].is_object()
                        && data["points"].is_array()
                        && data["sampled_at"].is_i64()
                        && data["interval_ms"].is_u64()
                        && data["version"].is_string())
        }
        "stats/overview" => {
            wrapped
                && data["total_requests"].is_u64()
                && data["upstream_error_count"].is_u64()
                && data["billing"].is_object()
                && data["actual_cost"].is_object()
                && data["currency"].is_object()
        }
        "stats/series" => rows(|row| {
            row["bucket_start"].is_i64()
                && row["bucket_ms"].is_u64()
                && row["request_count"].is_u64()
        }),
        "stats/models" => rows(|row| row["model"].is_string() && row["request_count"].is_u64()),
        "stats/providers" => {
            rows(|row| row["provider"].is_string() && row["upstream_request_count"].is_u64())
        }
        "stats/workers" => {
            rows(|row| row["worker_name"].is_string() && row["upstream_request_count"].is_u64())
        }
        "stats/api-keys" => {
            rows(|row| row["api_key_id"].is_string() && row["request_count"].is_u64())
        }
        "stats/projects" => {
            rows(|row| row["project_id"].is_string() && row["request_count"].is_u64())
        }
        "stats/sources" => {
            rows(|row| row["usage_source"].is_string() && row["request_count"].is_u64())
        }
        _ => !data.as_object().is_some_and(|fields| fields.is_empty()),
    };
    if !valid || failed(&data) {
        return Err(unknown(false));
    }
    // 空集合的总和为零；存在请求时，缺失计量不等于零。
    if route == "stats/overview"
        && data["total_requests"] == 0
        && data["total_input_tokens"].is_null()
        && data["total_output_tokens"].is_null()
    {
        data["total_tokens"] = json!(0);
    }
    // 权限标签使用 resource:action 格式，形似凭据赋值。只保留契约定义的完整列表；
    // 非标准内容和其他字段仍走通用报表脱敏。
    let permissions = data
        .get_mut("permissions")
        .filter(|value| {
            route == "capabilities"
                && value.as_array().is_some_and(|items| {
                    items.iter().all(|item| {
                        item.as_str()
                            .is_some_and(stravia_api_contract::session_permission::is_public)
                    })
                })
        })
        .map(Value::take);
    redact_metadata(
        &mut data,
        plugin_output::scrub_report,
        plugin_output::report_secret,
    );
    if let Some(permissions) = permissions {
        data["permissions"] = permissions;
    }
    Ok(data)
}

fn retain_error_status(fields: &mut serde_json::Map<String, Value>) {
    fields.retain(|k, _| {
        matches!(
            k.as_str(),
            "code" | "message" | "retryable" | "commit_state"
        )
    });
}

fn sanitize_plugin_failure(error: &mut Value) {
    if let Some(fields) = error.as_object_mut() {
        retain_error_status(fields);
        fields.insert("message".into(), json!("Plugin operation failed."));
        if let Some(code) = fields.get_mut("code")
            && !code.as_str().is_some_and(|s| {
                plugin_output::PUBLIC_CODES.contains(&s)
                    || matches!(
                        s,
                        "auth_unavailable"
                            | "OPERATION_COMMITTED"
                            | "STORAGE_ERROR"
                            | "INTERNAL_ERROR"
                            | "VENDOR_PLUGIN_INCOMPATIBLE_ABI"
                            | "VENDOR_PLUGIN_REQUIRES_NEWER_HOST"
                    )
                    || s.strip_prefix("HTTP_")
                        .is_some_and(|v| v.len() == 3 && v.bytes().all(|b| b.is_ascii_digit()))
            })
        {
            *code = json!("PLUGIN_FAILED");
        }
    }
}
fn check_plugin_result(data: &mut Value, write: bool, source_summary: bool) -> Result<()> {
    // 来源确认与开关更新返回上一次目录检查的错误，不是当前操作的 TaskError。
    let history = source_summary
        && data["id"].is_string()
        && data["repository_id"].is_u64()
        && data["enabled"].is_boolean();
    if bare_error(data)
        || (!history && !data["error"].is_null())
        || !data["task_error"].is_null()
        || !data["TaskError"].is_null()
    {
        return Err(if write {
            unknown(true)
        } else {
            Error::Management(1, "Plugin operation failed. commit_state=none".into())
        });
    }
    plugin_output::scrub(data, |_| "//[redacted]".into());
    Ok(())
}
fn unsafe_worker_target(value: &str) -> bool {
    value.contains(['?', '#'])
        || value.contains("://")
        || authority(value)
        || worker_redaction::contains_hf_token(value)
        || value.contains("worker/v1/transfers/")
        || value.contains("worker/v1/streams/")
}

// 节点 RPC 即使在 HTTP 200 下也可能返回 TaskError。写操作未获成功回执时无法确认副作用。
// 裸 TaskError 可出现在批结果中；业务错误在具名 error 字段下，不是失败信封。
fn failed_member(value: &Value, member: bool) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|v| failed_member(v, true)),
        Value::Object(fields) => {
            !value["TaskError"].is_null()
                || !value["task_error"].is_null()
                || value.get("commit_state").is_some()
                || member
                    && (value["code"].is_string()
                        && value["message"].is_string()
                        && !fields.contains_key("id")
                        || !value["data"]["error"].is_null())
                || fields.iter().any(|(k, v)| {
                    !matches!(k.as_str(), "body" | "payload") && failed_member(v, false)
                })
        }
        _ => false,
    }
}

// 观测流在整个 --wait 窗口内检查每个事件；仅保留最后一条已验证的回执。
fn content_type(response: &reqwest::Response) -> Option<mime::Mime> {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn binary_content(response: &reqwest::Response) -> bool {
    content_type(response).is_some_and(|m| {
        m.type_() == mime::IMAGE
            || matches!(
                m.essence_str(),
                "application/octet-stream" | "application/zip"
            )
    })
}

fn delivery_error(write: bool, message: &'static str) -> Error {
    if write {
        Error::Management(
            6,
            format!("commit_state=committed. {message} Do not retry blindly."),
        )
    } else {
        Error::Failed(message)
    }
}

async fn binary_response(
    response: reqwest::Response,
    destination: Option<Destination<'_>>,
    write: bool,
) -> Result<Value> {
    if content_type(&response).is_some_and(|m| {
        matches!(
            m.essence_str(),
            "application/json" | "text/html" | "text/event-stream"
        ) || m.suffix() == Some(mime::JSON)
    }) {
        return Err(delivery_error(
            write,
            "Expected binary content. No file was saved.",
        ));
    }
    let failed = |_| delivery_error(write, "Cannot save binary response to --output.");
    let mut file = destination
        .as_ref()
        .map(|_| tempfile::tempfile())
        .transpose()
        .map_err(failed)?;
    let (bytes, _) = copy_response(response, file.as_mut(), 0, write).await?;
    if let (Some(destination), Some(file)) = (destination, file) {
        destination.publish_file(file).map_err(failed)?;
        Ok(json!({"bytes":bytes,"saved":true}))
    } else {
        Ok(
            json!({"bytes":bytes,"saved":false,"hint":"Binary response not displayed. Use --output PATH to save it to a new private file."}),
        )
    }
}

fn event_stream(response: &reqwest::Response) -> bool {
    content_type(response).is_some_and(|m| m.essence_str() == "text/event-stream")
}

async fn observation_stream(response: reqwest::Response, route: &str, wait: bool) -> Result<Value> {
    if !wait {
        return Err(Error::Failed("Event stream requires --wait."));
    }
    if !event_stream(&response) {
        return Err(unknown(false));
    }
    let mut events = Events {
        next_event: true,
        observation: Some(route),
        ..Default::default()
    };
    // 观测在等待窗口结束时返回最后一个完整事件，窗口内后续错误仍优先。
    let source = response
        .bytes_stream()
        .take_while(|chunk| futures::future::ready(!matches!(chunk, Err(e) if e.is_timeout())));
    events.consume(source, false).await?;
    events.last.ok_or_else(|| unknown(false))
}

fn check_observation_result(route: &str, data: &mut Value) -> Result<()> {
    let historical = route == "observations/upstream-errors/{id}"
        && data["error"]["id"].is_string()
        && data["error"]["error"].is_object()
        && data["attempts"].is_array()
        && data["events"].is_array()
        && data["snapshot_sequence"].is_i64();
    if !data.as_object().is_some_and(|obj| !obj.is_empty())
        || (!historical && !data["error"].is_null())
        || failed_member(data, false)
        || data.get("data").is_some()
    {
        return Err(unknown(false));
    }
    let valid = match route {
        "observations/contents" => data["contents"].is_array(),
        "observations/interactions" => {
            data["roots"].is_array() && data["snapshot_sequence"].is_i64()
        }
        "observations/interactions/changes" => {
            data["changes"].is_array() && data["snapshot_sequence"].is_i64()
        }
        "observations/interactions/{id}" => {
            data["interaction"]["id"].is_string() && data["runs"].is_array()
        }
        "observations/interactions/{id}/events" => {
            data["runs"].is_array() && data["snapshot_sequence"].is_i64()
        }
        "observations/client-errors/{kind}/{id}" => {
            data["request"]["id"].is_string() && data["events"].is_array()
        }
        "observations/rejections/{id}" => {
            data["rejection"]["id"].is_string() && data["events"].is_array()
        }
        "observations/upstream-errors/{id}" => historical,
        "observations/events" | "observations/interactions/{id}/live" => {
            // SSE 的 payload 是事件信封；持久事件内的 payload 和正文仍然是业务数据。
            let payload = &data["payload"];
            if failed_member(payload, false) {
                return Err(unknown(false));
            }
            match (route, data["event"].as_str()) {
                ("observations/events", Some("observation")) => {
                    payload["sequence"].is_i64()
                        && payload["kind"].is_string()
                        && payload["occurred_at"].is_i64()
                }
                ("observations/events", Some("reset_required")) => {
                    payload["reset_required"] == true && payload["snapshot_sequence"].is_i64()
                }
                ("observations/events", _) => false,
                (_, Some("live_snapshot")) => payload["blocks"].is_array(),
                (_, Some("live_content")) => {
                    payload["interaction_id"].is_string()
                        && payload["block_id"].is_string()
                        && payload["revision"].is_i64()
                }
                (_, Some("live_finished" | "live_gap")) => {
                    payload["interaction_id"].is_string() && payload["run_id"].is_string()
                }
                _ => false,
            }
        }
        _ => data["items"].is_array() && data["total"].is_i64(),
    };
    if !valid {
        return Err(unknown(false));
    }
    observation_output::scrub(data);
    Ok(())
}

fn excessive_text(data: &Value) -> bool {
    data.as_str().is_some_and(|v| v.len() > 65536) || task_children(data).any(excessive_text)
}
fn system_receipt(
    mut payload: Value,
    write: bool,
    receipt: SystemReceipt,
    key: Option<&str>,
) -> Result<Value> {
    // 更新检查的上一次失败是持久化状态，不是本次操作的 TaskError。
    if !payload.is_object() {
        return Err(system_error(&payload, write, 1));
    }
    let data = &mut payload["data"];
    if matches!(receipt, SystemReceipt::Update | SystemReceipt::Notes)
        && data["last_failure"].is_object()
    {
        let last = &mut data["last_failure"];
        if last["attempted_at"].is_string()
            && last["code"].is_string()
            && last["message"].is_string()
            && last.as_object().is_some_and(|o| o.len() == 3)
        {
            last.as_object_mut().unwrap().remove("message");
        }
    }
    if task_error(&payload).is_some()
        || task_commit_state(&payload).is_some()
        || payload.as_object().is_some_and(|obj| {
            obj.keys()
                .any(|name| !matches!(name.as_str(), "error" | "data"))
        })
    {
        return Err(system_error(&payload, write, 1));
    }
    let mut data = payload["data"].take();
    if !receipt.accepts(&data, key) || excessive_text(&data) {
        return Err(system_error(&payload, write, 1));
    }
    let setting_key = if receipt == SystemReceipt::Setting {
        Some(data["setting"]["key"].take())
    } else {
        None
    };
    // 回执校验不拒绝全部扩展字段。只投影已知地址，其余文本仍检查凭据。
    fn project(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|key, child| {
                    (key == "has_credentials" && child.is_boolean())
                        || (key == "download_error"
                            && (child.is_null() || child == "Download unavailable."))
                        || (!web_output::sensitive_key(key) && !credential_text::sensitive(key))
                });
                for (key, child) in fields {
                    if matches!(
                        key.as_str(),
                        "url"
                            | "client_base_url"
                            | "file_public_base_url"
                            | "endpoint"
                            | "detected_url"
                            | "release_url"
                            | "manifest_url"
                    ) && let Value::String(url) = child
                    {
                        web_output::project_url(url);
                    } else {
                        project(child);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(project),
            Value::String(_) => web_output::scrub_public(value),
            _ => {}
        }
    }
    project(&mut data);
    if let Some(key) = setting_key {
        data["setting"]["key"] = key;
    }
    Ok(data)
}
fn system_error(payload: &Value, write: bool, exit: u8) -> Error {
    let state = task_commit_state(payload)
        .filter(|s| matches!(*s, "committed" | "partial" | "none"))
        .unwrap_or("unknown");
    let exit = if write {
        match state {
            "committed" => 6,
            "partial" => 7,
            "unknown" => 5,
            _ => exit,
        }
    } else {
        exit
    };
    Error::Management(exit, format!("Operation failed. commit_state={state}"))
}

fn bare_error(v: &Value) -> bool {
    v["code"].is_string() && v["message"].is_string()
}
fn is_task_error_node(value: &Value) -> bool {
    value.is_object()
        && (bare_error(value)
            || ["error", "task_error", "TaskError", "taskError"]
                .iter()
                .any(|key| !value[*key].is_null()))
}
fn task_children(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.values())
        .chain(value.as_array().into_iter().flatten())
}
fn task_error(value: &Value) -> Option<&Value> {
    // 检出任一错误后保留完整信封，提交状态可能分布在父级和其他分支。
    (is_task_error_node(value) || task_children(value).any(|child| task_error(child).is_some()))
        .then_some(value)
}
// partial 是明确的部分提交；其余状态只有全部一致时才可信。
fn task_commit_state(value: &Value) -> Option<&str> {
    fn merge<'a>(left: &'a str, right: &'a str) -> &'a str {
        match (left, right) {
            ("partial", _) | (_, "partial") => "partial",
            _ if left == right => left,
            _ => "unknown",
        }
    }
    value
        .get("commit_state")
        .and_then(Value::as_str)
        .into_iter()
        .chain(task_children(value).filter_map(task_commit_state))
        .reduce(merge)
        // 只有错误节点自身和子树都没有状态时才补 unknown，普通元数据不参与归并。
        .or_else(|| is_task_error_node(value).then_some("unknown"))
}
fn task_failure(value: &Value, write: bool) -> Error {
    let (code, state) = match (write, task_commit_state(value)) {
        (false, _) | (_, Some("none")) => (1, "none"),
        (_, Some("partial")) => (7, "partial"),
        (_, Some("committed")) => (6, "committed"),
        _ => return unknown(true),
    };
    Error::Management(code, format!("Operation failed. commit_state={state}"))
}
// 节点 RPC 即使在 HTTP 200 下也可能返回 TaskError。
fn check_worker_result(data: &mut Value, may_write: bool) -> Result<()> {
    if let Some(error) = task_error(data) {
        return Err(task_failure(error, may_write));
    }
    redact_worker_data(data);
    Ok(())
}

fn redact_worker_data(data: &mut Value) {
    redact_metadata(
        data,
        |text| {
            worker_redaction::scrub(text, |_| "//[redacted]".into());
            if credential_text::sensitive(text) {
                *text = "[redacted]".into();
            }
        },
        |key| sensitive_key(key) || credential_text::protected_field(key),
    );
}

fn redact_metadata(data: &mut Value, scrub: fn(&mut String), secret: fn(&str) -> bool) {
    match data {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| redact_metadata(v, scrub, secret)),
        Value::Object(fields) => {
            fields.retain(|key, _| !credential_text::sensitive(key));
            for (key, value) in fields {
                if value.is_null() {
                    continue;
                }
                if key == "error"
                    && value.is_object()
                    && let Some(message) = value.get_mut("message")
                {
                    *message = json!("Worker operation failed.");
                }
                if secret(key) {
                    *value = json!("[redacted]");
                } else {
                    redact_metadata(value, scrub, secret);
                }
            }
        }
        Value::String(text) => scrub(text),
        _ => {}
    }
}

// 只处理该域的 JSON 回执，不把空响应、任务失败或带明文的命中当成成功。
fn redaction_result(mut result: Value, write: bool, delete: bool) -> Result<Value> {
    fn failed(value: &Value) -> bool {
        match value {
            // 该域没有承载历史错误的业务字段。TaskError 也可能直接作为数组元素出现。
            Value::Object(fields) => {
                fields.contains_key("commit_state")
                    || (fields.contains_key("code") && fields.contains_key("message"))
                    || fields.iter().any(|(name, value)| match name.as_str() {
                        "error" | "task_error" | "TaskError" => !value.is_null(),
                        _ => failed(value),
                    })
            }
            Value::Array(items) => items.iter().any(failed),
            _ => false,
        }
    }
    // 规则 ID 不是插件 ID：允许 Unicode 和分段名称，但不接受 URL、路径穿越或空段。
    fn identifier(text: &str) -> bool {
        if let Some((host, _)) = text.split_once('/')
            && (host.contains('.') || host.eq_ignore_ascii_case("localhost"))
        {
            return false;
        }
        text.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        })
    }
    mod builtin {
        use super::rule_identity;

        // 仅对规则回执中的完整身份豁免。不能以包含某个 ID 或同对象的其他字段为依据。
        pub(super) fn matches(parent: &str, key: &str, text: &str) -> bool {
            match (parent, key) {
                ("" | "rules", "name" | "target") => rule_identity::is_name(text),
                ("" | "rules" | "components", "id")
                | ("" | "hits" | "matches", "rule_id")
                | ("" | "items", "rule_ids") => rule_identity::IDS.binary_search(&text).is_ok(),
                _ => false,
            }
        }
    }
    fn sensitive_text(text: &str, key: &str) -> bool {
        // 只有复用游标的工具 ID 允许分段。逐字段检查，不能把整个 JSON 当成 ID 放行。
        if key == "next_cursor" && text.contains('/') {
            if text.len() > 4096 || text.contains('\\') {
                return true;
            }
            let Ok((at, interaction, source, tool, _)) =
                serde_json::from_str::<(i64, String, String, String, bool)>(text)
            else {
                return true;
            };
            return at < 0
                || interaction.contains('/')
                || source.contains('/')
                || sensitive_text(&interaction, "interaction_id")
                || sensitive_text(&source, "id")
                || sensitive_text(&tool, "tool_id");
        }
        let id = matches!(
            key,
            "rule_ids" | "rule_sets" | "id" | "rule_id" | "interaction_id" | "run_id" | "tool_id"
        );
        if id && !identifier(text) || !id && text.contains(['/', '\\', '@', '?', '#', '=', ':']) {
            return true;
        }
        // = 和 : 已在上面拦截。敏感键后还可能用空白、路径或 ID 连接符携值。
        let text = text.trim_end();
        // 自定义规则使用 custom. 加无连字符 UUID，不能把该标识当作长凭据。
        if matches!(key, "id" | "rule_id" | "rule_ids")
            && text
                .strip_prefix("custom.")
                .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return false;
        }
        let rule_field = matches!(key, "name" | "target" | "id" | "rule_id" | "rule_ids");
        let mut previous = "";
        let mut offset = 0;
        for part in text.split_inclusive(|ch: char| !ch.is_alphanumeric()) {
            let word = part.trim_end_matches(|ch: char| !ch.is_alphanumeric());
            let suffix = &text[offset + word.len()..];
            offset += part.len();
            if word.is_empty() {
                continue;
            }
            if rule_field
                && ((word.eq_ignore_ascii_case("sk")
                    && suffix.starts_with('-')
                    && suffix.len() >= 16)
                    || (word.len() >= 20
                        && word.is_ascii()
                        && word.bytes().any(|b| b.is_ascii_alphabetic())
                        && word.bytes().any(|b| b.is_ascii_digit())))
            {
                return true;
            }
            if offset < text.len()
                && part.ends_with(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '-' | '_'))
                && ([
                    "token",
                    "authToken",
                    "setCookie",
                    "cookie",
                    "accessToken",
                    "refreshToken",
                    "authorization",
                    "bearer",
                    "password",
                    "apiKey",
                ]
                .iter()
                .any(|header| word.eq_ignore_ascii_case(header))
                    || previous.eq_ignore_ascii_case("api") && word.eq_ignore_ascii_case("key"))
            {
                return true;
            }
            previous = word;
        }
        false
    }
    // 规则定义及未知扩展不属于 CLI 输出。字符串数组仅接受规则 ID；其他正文不跨终端边界。
    fn scrub(value: &mut Value, parent: &str, key: &str) {
        match value {
            Value::Object(fields) => fields.retain(|k, v| {
                if v.is_null() {
                    return matches!(
                        k.as_str(),
                        "error"
                            | "base_url"
                            | "next_cursor"
                            | "run_id"
                            | "api_key_name"
                            | "tool_id"
                            | "tool_name"
                            | "latest_input"
                            | "regex"
                            | "path"
                    );
                }
                let keep = match k.as_str() {
                    "rules" | "matches" | "components" | "hits" | "items" | "rule_sets"
                    | "rule_ids" => v.is_array(),
                    "field" => v.is_object(),
                    "enabled" | "optional" | "masked" | "hit" | "linkable" | "latest_input"
                    | "skip_report" => v.is_boolean(),
                    "start" | "end" | "start_line" | "start_column" | "end_line" | "end_column"
                    | "total" | "created_at" | "updated_at" | "last_reused_at" | "specificity"
                    | "secret_group" | "omitted_hits" => v.is_number(),
                    "id" | "rule_id" | "interaction_id" | "run_id" | "tool_id" | "next_cursor"
                    | "source_type" | "state" | "reason" | "mode" | "hit_basis" | "confidence"
                    | "name" | "description" | "target" | "api_key_name" | "tool_name" => {
                        v.is_string()
                    }
                    _ => false,
                };
                if keep {
                    scrub(v, key, k)
                }
                keep
            }),
            Value::Array(items) => items.iter_mut().for_each(|item| {
                if item.is_object() || item.is_string() && matches!(key, "rule_ids" | "rule_sets") {
                    scrub(item, parent, key)
                } else {
                    *item = json!("[redacted]")
                }
            }),
            Value::String(text) => {
                if builtin::matches(parent, key, text) {
                    return;
                }
                if sensitive_text(text, key) {
                    *value = json!("[redacted]");
                } else {
                    plugin_output::scrub(value, |_| "[redacted]".into())
                }
            }
            _ => {}
        }
    }
    if failed(&result) {
        return Err(unknown(write));
    }
    if delete && result["ok"] == true {
        return Ok(json!({"ok":true}));
    }
    let mut data = result
        .get_mut("data")
        .map(Value::take)
        .ok_or_else(|| unknown(write))?;
    scrub(&mut data, "", "");
    if delete
        || !(data.is_array()
            || data.as_object().is_some_and(|fields| {
                fields
                    .keys()
                    .any(|k| !matches!(k.as_str(), "error" | "base_url"))
            }))
    {
        return Err(unknown(write));
    }
    Ok(data)
}

fn media_http_failure(status: StatusCode, error: &Value, write: bool) -> Error {
    failure(
        status,
        json!({"code":"REQUEST_FAILED","message":"Management operation failed.","commit_state":error["commit_state"],"retryable":error["retryable"]}),
        write,
    )
}
fn media_failure(state: &Value, write: bool) -> Error {
    match state.as_str() {
        Some("none") => Error::Management(1, "Operation failed. commit_state=none".into()),
        Some("committed") => {
            Error::Management(6, "Operation failed. commit_state=committed".into())
        }
        Some("partial") => Error::Management(7, "Operation failed. commit_state=partial".into()),
        _ => unknown(write),
    }
}
fn media_result(payload: &mut Value, write: bool, receipt: MediaReceipt) -> Result<Value> {
    fn failed(v: &Value) -> bool {
        match v {
            Value::Array(items) => items.iter().any(failed),
            Value::Object(fields) => {
                !v["error"].is_null()
                    || !v["TaskError"].is_null()
                    || !v["task_error"].is_null()
                    || fields.contains_key("commit_state")
                    || (fields.contains_key("code")
                        && fields.contains_key("message")
                        && !v["valid"].is_boolean())
                    || fields.values().any(failed)
            }
            _ => false,
        }
    }
    let data = &payload["data"];
    if failed(payload) {
        return Err(media_failure(
            payload.get("commit_state").unwrap_or(&data["commit_state"]),
            write,
        ));
    }
    if !receipt.accepts(data) {
        return Err(unknown(write));
    }
    Ok(payload["data"].take())
}
async fn receipt_stream(
    response: reqwest::Response,
    write: bool,
    mut events: Events<'_>,
) -> Result<()> {
    events.consume(response.bytes_stream(), write).await?;
    Err(unknown(write))
}
fn unknown(write: bool) -> Error {
    if write {
        Error::Management(
            5,
            "commit_state=unknown. Do not retry blindly. Check the resource first.".into(),
        )
    } else {
        Error::Failed("Could not read the resource from the Stravia instance.")
    }
}

fn rejection_exit(status: StatusCode) -> u8 {
    match status {
        StatusCode::UNAUTHORIZED => 3,
        StatusCode::FORBIDDEN => 4,
        _ => 1,
    }
}

pub(super) fn project_rejection(
    status: StatusCode,
    payload: &Value,
    project_target: bool,
) -> Option<Error> {
    if !matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
        || payload
            .get("commit_state")
            .is_some_and(|state| state != "none")
    {
        return None;
    }
    match payload["code"].as_str() {
        Some("project_required") => Some(Error::ProjectRequired),
        Some("project_key_mismatch") => Some(Error::Remote(
            4,
            json!({"code":"project_key_mismatch","message":"Project unavailable for this identity.","commit_state":"none"}),
        )),
        Some(
            "project_access_denied"
            | "project_not_found"
            | "PROJECT_NOT_FOUND"
            | "project_forbidden",
        ) => Some(Error::ProjectDenied),
        _ if project_target => Some(Error::ProjectDenied),
        _ => None,
    }
}

pub(super) fn http_error(status: StatusCode, mut payload: Value, write: bool) -> Error {
    if let Some(error) = project_rejection(status, &payload, false) {
        return error;
    }
    if !payload["code"].is_string() || !payload["message"].is_string() {
        return failure(status, payload, write);
    }
    if status.is_client_error() && payload.get("commit_state").is_none() {
        payload["commit_state"] = json!("none");
    }
    if payload.get("retryable").is_none() {
        payload["retryable"] = json!(false);
    }
    let Error::Management(exit, _) = failure(status, payload.clone(), write) else {
        return unknown(write);
    };
    payload.as_object_mut().unwrap().retain(|k, _| {
        matches!(
            k.as_str(),
            "code"
                | "message"
                | "field"
                | "params"
                | "blockers"
                | "retryable"
                | "hint"
                | "commit_state"
        )
    });
    redact_fields(&mut payload, false, true);
    Error::Remote(exit, payload)
}

fn failure(status: StatusCode, mut payload: Value, write: bool) -> Error {
    if let Some(blockers) = payload.get_mut("blockers") {
        redact(blockers);
    }
    let exit = rejection_exit(status);
    let (Some(code), Some(message), Some(state), Some(retryable)) = (
        payload["code"].as_str(),
        payload["message"].as_str(),
        payload["commit_state"].as_str(),
        payload["retryable"].as_bool(),
    ) else {
        return match exit {
            3 => Error::LoginRequired,
            4 => Error::Denied,
            _ if status.is_client_error() => {
                Error::Failed("Instance rejected the management request.")
            }
            _ => unknown(write),
        };
    };
    let result = match state {
        "unknown" if !write => exit,
        "unknown" => 5,
        "committed" => 6,
        "partial" => 7,
        "none" => exit,
        _ => return unknown(write),
    };
    let warning = if result >= 5 {
        " Do not retry blindly. Check the resource first."
    } else {
        ""
    };
    Error::Management(
        result,
        format!(
            "code={} message={} field={} blockers={} commit_state={state} retryable={retryable}{warning}",
            code.escape_debug(),
            message.escape_debug(),
            payload["field"],
            payload["blockers"]
        ),
    )
}

async fn decode(
    response: reqwest::Response,
    wait: bool,
    write: bool,
    next_event: bool,
    plugin: bool,
) -> Result<Value> {
    let stream = event_stream(&response);
    let result: Value = if stream {
        Events {
            next_event,
            plugin,
            ..Default::default()
        }
        .receive(response, wait, write)
        .await?
    } else if next_event
        || (response.status() == StatusCode::OK && response.content_length() == Some(0))
    {
        return Err(unknown(write));
    } else if response.status() == StatusCode::NO_CONTENT || response.content_length() == Some(0) {
        if plugin || response.status() != StatusCode::NO_CONTENT {
            return Err(unknown(write));
        }
        return Ok(Value::Null);
    } else {
        Api::decode(response).await.map_err(|_| unknown(write))?
    };
    if plugin && !stream && result.get("data").is_none() {
        return Err(unknown(write));
    }
    if plugin && result["data"]["commit_state"] == "partial" {
        return Err(Error::Management(
            7,
            "Plugin operation incomplete. commit_state=partial".into(),
        ));
    }
    Ok(result)
}

// 只归并实际错误节点；兄弟元数据不代表未知提交。顺序与容器类型都不能改变最终回执。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DiagnosticFailure {
    None,
    Unknown,
    Committed,
    Partial,
}
// 只有平台详情 data.error_chain 的直接元素是历史错误；其他位置即使形状相同也必须拒绝。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptPart {
    PlatformEnvelope,
    PlatformDetail,
    Chain,
    Cause,
    Other,
}
impl DiagnosticFailure {
    fn receipt(value: &Value, route: &str) -> Option<Self> {
        Self::visit(
            value,
            if route == "observations/platform-errors/{id}" {
                ReceiptPart::PlatformEnvelope
            } else {
                ReceiptPart::Other
            },
        )
    }
    fn scan(value: &Value) -> Option<Self> {
        Self::visit(value, ReceiptPart::Other)
    }
    fn visit(value: &Value, part: ReceiptPart) -> Option<Self> {
        match value {
            Value::Array(items) => {
                let child = if part == ReceiptPart::Chain {
                    ReceiptPart::Cause
                } else {
                    ReceiptPart::Other
                };
                items
                    .iter()
                    .filter_map(|item| Self::visit(item, child))
                    .max()
            }
            Value::Object(fields) => {
                let own = fields.get("commit_state").map(|s| match s.as_str() {
                    Some("none") => Self::None,
                    Some("committed") => Self::Committed,
                    Some("partial") => Self::Partial,
                    _ => Self::Unknown,
                });
                let nested = fields
                    .iter()
                    .filter_map(|(key, v)| {
                        let child = match (part, key.as_str()) {
                            (ReceiptPart::PlatformEnvelope, "data") => ReceiptPart::PlatformDetail,
                            (ReceiptPart::PlatformDetail, "error_chain") => ReceiptPart::Chain,
                            _ => ReceiptPart::Other,
                        };
                        Self::visit(v, child).or_else(|| {
                            (matches!(key.as_str(), "TaskError" | "task_error" | "error")
                                && !v.is_null())
                            .then_some(Self::Unknown)
                        })
                    })
                    .max();
                // 平台错误链中的历史原因带 layer/component/kind，不是当前命令的裸 TaskError。
                own.max(nested).or_else(|| {
                    (fields.contains_key("code")
                        && fields.contains_key("message")
                        && !(part == ReceiptPart::Cause
                            && fields.contains_key("layer")
                            && fields.contains_key("component")
                            && fields.contains_key("kind")))
                    .then_some(Self::Unknown)
                })
            }
            _ => None,
        }
    }
    fn error(self, status: StatusCode, write: bool) -> Error {
        let (code, state) = match self {
            Self::Committed => (6, "committed"),
            Self::Partial => (7, "partial"),
            Self::Unknown => (5, "unknown"),
            Self::None => (1, "none"),
        };
        if self == Self::None && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        {
            return failure(status, Value::Null, false);
        }
        if !write && self == Self::Unknown {
            return Error::Failed("Could not read the resource. commit_state=unknown.");
        }
        let warning = if write && code >= 5 {
            " Check the resource before retrying."
        } else {
            ""
        };
        Error::Management(
            if write { code } else { 1 },
            format!("Diagnostic operation failed. commit_state={state}.{warning}"),
        )
    }
}
fn diagnostic_failure(status: StatusCode, value: &Value, write: bool) -> Error {
    match DiagnosticFailure::scan(value) {
        Some(state) => state.error(status, write),
        None => failure(status, Value::Null, write),
    }
}

fn diagnostic_data(mut result: Value, route: &str, write: bool) -> Result<Value> {
    if let Some(state) = DiagnosticFailure::receipt(&result, route) {
        return Err(state.error(StatusCode::OK, write));
    }
    if route == "performance/timeline" {
        if result["displayTimeUnit"] != "ms"
            || !result["metadata"].is_object()
            || !result["traceEvents"].is_array()
        {
            return Err(unknown(false));
        }
        return Ok(json!({"events":result["traceEvents"].as_array().unwrap().len()}));
    }
    if !result
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.contains_key("data"))
    {
        return Err(unknown(write));
    }
    let mut data = result["data"].take();
    let counts = |keys: &[&str]| keys.iter().all(|k| data[*k].is_u64());
    let summary = |row: &Value| {
        row["id"].is_string()
            && row["trace_id"].is_string()
            && row["domain"].is_string()
            && row["occurred_at"].is_i64()
            && row["pinned_at"].is_i64()
            && row["promotion_reason"].is_string()
            && row["debug_status"].is_string()
            && row["bytes_written"].is_u64()
            && row
                .get("http_status")
                .is_some_and(|v| v.is_null() || v.is_u64())
            && [
                "subject_id",
                "subject_name",
                "message",
                "error_code",
                "error_fingerprint",
                "linked_run_id",
            ]
            .iter()
            .all(|key| row.get(*key).is_some_and(|v| v.is_null() || v.is_string()))
    };
    let valid = match route {
        "observations/debug" => {
            data["always_on"].is_boolean()
                && counts(&[
                    "rolling_window_secs",
                    "rolling_bytes",
                    "pinned_bytes",
                    "retained_bytes",
                    "pinned_error_count",
                    "partial_trace_count",
                    "retention_days",
                ])
                && data.as_object().is_some_and(|o| o.len() == 8)
        }
        "observations/history" => {
            counts(&[
                "deleted_interactions",
                "deleted_rejections",
                "skipped_active",
            ]) && data.as_object().is_some_and(|o| o.len() == 3)
        }
        "performance/recording" => {
            counts(&["remaining_ms", "max_duration_secs"])
                && data.as_object().is_some_and(|o| {
                    o.len() == 5 && o.contains_key("started_at") && o.contains_key("expires_at")
                })
                && match data["enabled"].as_bool() {
                    Some(true) => data["started_at"].is_i64() && data["expires_at"].is_i64(),
                    Some(false) => {
                        data["started_at"].is_null()
                            && data["expires_at"].is_null()
                            && data["remaining_ms"] == 0
                    }
                    None => false,
                }
        }
        "observations/platform-errors" => {
            data["items"]
                .as_array()
                .is_some_and(|items| items.iter().all(summary))
                && data["total"].is_u64()
                && data
                    .get("next_cursor")
                    .is_some_and(|v| v.is_null() || v.is_string())
        }
        "observations/platform-errors/{id}" => {
            summary(&data["summary"])
                && data["runtime_snapshot"].is_object()
                && data["trace"].is_object()
                && ["error_chain", "checkpoints", "tracing_window"]
                    .iter()
                    .all(|k| data[*k].is_array())
        }
        "observations/interactions/{id}/debug-bundle-tickets"
        | "observations/rejections/{id}/debug-bundle-tickets"
        | "observations/platform-errors/{id}/debug-bundle-tickets" => {
            data.as_object().is_some_and(|o| o.len() == 3)
                && bundle_ticket(&data).is_some()
                && counts(&["expires_at", "through_sequence"])
        }
        _ => false,
    };
    if !valid {
        return Err(unknown(write));
    }
    if route == "observations/platform-errors" || route == "observations/platform-errors/{id}" {
        fn project(row: &mut Value) {
            if let Some(fields) = row.as_object_mut() {
                fields.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "id" | "occurred_at"
                            | "http_status"
                            | "bytes_written"
                            | "trace_id"
                            | "error_code"
                            | "domain"
                            | "message"
                    )
                });
            }
            observation_output::scrub(row);
        }
        if route == "observations/platform-errors" {
            let items = data["items"]
                .as_array_mut()
                .expect("validated platform error list");
            items.iter_mut().for_each(project);
            data.as_object_mut()
                .unwrap()
                .retain(|k, _| matches!(k.as_str(), "items" | "total" | "next_cursor"));
        } else {
            project(&mut data["summary"]);
            data.as_object_mut()
                .unwrap()
                .retain(|k, _| matches!(k.as_str(), "summary" | "error_chain" | "trace"));
            for cause in data["error_chain"].as_array_mut().unwrap() {
                if let Some(fields) = cause.as_object_mut() {
                    fields.retain(|k, _| {
                        matches!(
                            k.as_str(),
                            "code" | "layer" | "component" | "kind" | "message" | "retryable"
                        )
                    });
                } else {
                    *cause = Value::Null;
                }
            }
            data["trace"].as_object_mut().unwrap().retain(|k, v| {
                !v.is_object()
                    && !v.is_array()
                    && (k.ends_with("_id")
                        || k.ends_with("_ms")
                        || k.ends_with("_at")
                        || matches!(k.as_str(), "status" | "domain" | "kind" | "name"))
            });
        }
        redact_result(&mut data, false);
    }
    Ok(data)
}

// 时间线不是普通管理回执。阻塞解析器从 HTTP 分块按需读取，逐事件检查并计数，不缓存整条轨迹。
async fn timeline_summary(
    response: reqwest::Response,
    file: Option<std::fs::File>,
) -> Result<Value> {
    let reader = StreamReader::new(response.bytes_stream().map_err(io::Error::other));
    let body = SyncIoBridge::new(reader);
    #[derive(Default)]
    struct EventsSummary {
        count: u64,
        failure: Option<DiagnosticFailure>,
        names: Vec<String>,
    }
    #[derive(serde::Deserialize)]
    struct Timeline {
        // 大数组仍按事件消费；其余根字段先按错误信封处理，再校验成功结构。
        #[serde(rename = "traceEvents", default, deserialize_with = "count_events")]
        trace_events: Option<EventsSummary>,
        #[serde(flatten)]
        root: Value,
    }
    fn count_events<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<EventsSummary>, D::Error> {
        struct Count;
        impl<'de> serde::de::Visitor<'de> for Count {
            type Value = EventsSummary;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("trace event array")
            }
            fn visit_seq<S: serde::de::SeqAccess<'de>>(
                self,
                mut events: S,
            ) -> std::result::Result<Self::Value, S::Error> {
                let mut summary = EventsSummary::default();
                while let Some(event) = events.next_element::<Value>()? {
                    summary.failure = summary.failure.max(DiagnosticFailure::scan(&event));
                    summary.count += 1;
                    if summary.names.len() < 5
                        && let Some(name) = event["name"].as_str().filter(|s| diagnostic_name(s))
                        && !summary.names.iter().any(|v| v == name)
                    {
                        summary.names.push(name.to_owned());
                    }
                }
                Ok(summary)
            }
        }
        deserializer.deserialize_seq(Count).map(Some)
    }
    let timeline: Timeline = tokio::task::spawn_blocking(move || {
        if let Some(mut file) = file {
            use std::io::Seek;
            io::copy(&mut { body }, &mut file).map_err(serde_json::Error::io)?;
            file.rewind().map_err(serde_json::Error::io)?;
            serde_json::from_reader(io::BufReader::new(file))
        } else {
            serde_json::from_reader(io::BufReader::new(body))
        }
    })
    .await
    .map_err(|_| unknown(false))?
    .map_err(|_| unknown(false))?;
    let failure = timeline.trace_events.as_ref().and_then(|v| v.failure);
    if let Some(state) = failure.max(DiagnosticFailure::scan(&timeline.root)) {
        return Err(state.error(StatusCode::OK, false));
    }
    let events = timeline.trace_events.ok_or_else(|| unknown(false))?;
    if timeline.root["displayTimeUnit"] != "ms"
        || !timeline.root["metadata"].is_object()
        || !timeline.root.as_object().is_some_and(|o| o.len() == 2)
    {
        return Err(unknown(false));
    }
    Ok(json!({"events":events.count,"event_names":events.names}))
}

fn diagnostic_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !sensitive_text(s)
}

// 仅采样完整行中的指标名与数值，不输出任意标签、注释或原始文本。
fn metric_samples(prefix: &[u8]) -> Vec<Value> {
    prefix
        .split_inclusive(|b| *b == b'\n')
        .filter_map(|line| {
            let line = std::str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
            let (series, value) = line.rsplit_once(' ')?;
            let name = series.split('{').next()?;
            let value = value.parse::<f64>().ok()?;
            (name.starts_with("stravia_") && diagnostic_name(name) && value.is_finite())
                .then(|| json!({"name":name,"value":value}))
        })
        .take(5)
        .collect()
}

fn bundle_ticket(data: &Value) -> Option<&str> {
    data["download_url"]
        .as_str()?
        .strip_prefix("/api/v1/observations/debug-bundles/")
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

async fn download_bundle(api: &Api, data: &Value, destination: Destination<'_>) -> Result<()> {
    // 票据本身即凭据。只访问当前实例固定路径，不附加管理 Bearer，不跟随重定向。
    let ticket = bundle_ticket(data).ok_or(INVALID)?;
    let (request, _) = api.admin_request(
        Method::GET,
        &["observations", "debug-bundles", ticket],
        std::iter::empty(),
    )?;
    let failed = || {
        Error::Management(
            6,
            "Ticket issued but archive delivery failed. Request a new ticket.".into(),
        )
    };
    let response = request.send().await.map_err(|_| failed())?;
    if response.status() != StatusCode::OK
        || !content_type(&response).is_some_and(|m| m.essence_str() == "application/zip")
    {
        return Err(failed());
    }
    let mut file = tempfile::tempfile().map_err(|_| failed())?;
    diagnostic_bytes(response, Some(&mut file), true)
        .await
        .map_err(|_| failed())?;
    destination.publish_file(file).map_err(|_| failed())
}

async fn copy_response(
    mut response: reqwest::Response,
    mut file: Option<&mut std::fs::File>,
    prefix_len: usize,
    write: bool,
) -> Result<(u64, Vec<u8>)> {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let mut prefix = vec![0; prefix_len];
    let mut filled = 0;
    let mut size = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(|_| unknown(write))? {
        if chunk.len() as u64 > MAX_BYTES - size {
            return Err(delivery_error(
                write,
                "Download exceeds 64 MiB. No file was saved.",
            ));
        }
        if let Some(file) = &mut file {
            file.write_all(&chunk).map_err(|_| {
                delivery_error(
                    write,
                    "Cannot save response. Choose a new writable --output path.",
                )
            })?;
        }
        size += chunk.len() as u64;
        let n = chunk.len().min(prefix.len() - filled);
        prefix[filled..filled + n].copy_from_slice(&chunk[..n]);
        filled += n;
    }
    prefix.truncate(filled);
    Ok((size, prefix))
}

async fn diagnostic_bytes(
    response: reqwest::Response,
    file: Option<&mut std::fs::File>,
    zip: bool,
) -> Result<(u64, Vec<u8>)> {
    let (size, prefix) = copy_response(response, file, if zip { 9 } else { 16384 }, false).await?;
    if !(if zip {
        prefix.starts_with(b"PK\x03\x04") && size >= 22
    } else {
        prefix.starts_with(b"# ") || prefix.starts_with(b"stravia_")
    }) {
        return Err(unknown(false));
    }
    Ok((size, prefix))
}

async fn diagnostic_response(
    response: reqwest::Response,
    route: &str,
    write: bool,
    wait: bool,
    output: Option<&Path>,
) -> Result<Value> {
    let status = response.status();
    let save_error =
        |_| Error::Failed("Cannot save diagnostic. Choose a new writable --output path.");
    let destination = output
        .map(Destination::prepare)
        .transpose()
        .map_err(save_error)?;
    let mut file = output
        .map(|_| tempfile::tempfile())
        .transpose()
        .map_err(save_error)?;
    let finish = |file: Option<std::fs::File>, mut summary: Value| -> Result<Value> {
        if let (Some(file), Some(path), Some(destination)) = (file, output, destination) {
            destination.publish_file(file).map_err(save_error)?;
            summary["output"] = json!(path);
        } else {
            summary["hint"] = json!("Pass --output PATH to save the full diagnostic privately.");
        }
        Ok(summary)
    };
    let content_type = content_type(&response);
    let mime = content_type
        .as_ref()
        .map(mime::Mime::essence_str)
        .unwrap_or_default();
    if status != StatusCode::OK
        || (mime == "application/json"
            && matches!(route, "performance/snapshot" | "performance/export"))
    {
        let value = Api::decode::<Value>(response).await.unwrap_or_default();
        if status.is_client_error() && !write {
            return Err(http_error(status, value, false));
        }
        return Err(diagnostic_failure(status, &value, write));
    }
    if matches!(route, "performance/snapshot" | "performance/export") {
        let zip = route == "performance/export";
        if mime != if zip { "application/zip" } else { "text/plain" } {
            return Err(unknown(false));
        }
        let mut summary = json!({});
        if zip
            && let Some(entries) = response
                .headers()
                .get("x-stravia-archive-entries")
                .and_then(|h| h.to_str().ok())
        {
            summary["files"] = json!(
                entries
                    .split(',')
                    .filter(|s| diagnostic_name(s))
                    .take(16)
                    .collect::<Vec<_>>()
            );
        }
        let (size, prefix) = diagnostic_bytes(response, file.as_mut(), zip).await?;
        summary["bytes"] = json!(size);
        if !zip {
            summary["samples"] = json!(metric_samples(&prefix));
        }
        return finish(file, summary);
    }
    if !matches!(mime, "application/json" | "text/event-stream") {
        return Err(unknown(write));
    }
    if route == "performance/timeline" && mime == "application/json" {
        let summary = timeline_summary(
            response,
            file.as_ref()
                .map(|f| f.try_clone().map_err(save_error))
                .transpose()?,
        )
        .await?;
        return finish(file, summary);
    }
    let result = if mime == "text/event-stream" {
        Events::diagnostic(route)
            .receive(response, wait, write)
            .await?
    } else {
        Api::decode(response).await.map_err(|_| unknown(write))?
    };
    if route == "performance/timeline" {
        if let Some(f) = &mut file {
            serde_json::to_writer(f, &result)
                .map_err(|_| Error::Failed("Cannot write timeline."))?;
        }
        return finish(file, diagnostic_data(result, route, write)?);
    }
    diagnostic_data(result, route, write)
}

fn observation_data(envelope: Value) -> Result<Value> {
    if envelope.get("commit_state").is_some() {
        return Err(unknown(false));
    }
    result_data(envelope, false)
}

fn result_data(mut result: Value, write: bool) -> Result<Value> {
    if !write
        && result["data"]
            .get("commit_state")
            .is_some_and(|s| s != "none" && s != "committed")
    {
        return Err(unknown(false));
    }
    if write && result["data"]["commit_state"] == "partial" {
        let data = &result["data"];
        return Err(Error::Management(
            7,
            format!(
                "commit_state=partial. Configuration saved but binding incomplete. Check provider_id={} and session_id={}. Do not retry blindly.",
                data["provider_id"], data["session_id"]
            ),
        ));
    }
    if !result["error"].is_null() || is_task_error_node(&result) {
        return Err(task_failure(&result, write));
    }
    Ok(result.get_mut("data").map(Value::take).unwrap_or(result))
}

// sse-stream 在 EOF 静默丢弃尾帧，且不限制内部缓冲。只计原始行长度和空行边界，
// 字段、BOM、UTF-8 与事件分派交给库；跨块 CRLF 只算一次换行。
#[derive(Default)]
struct EventLimit {
    retained: usize,
    line: usize,
    cr: bool,
}

impl EventLimit {
    fn observe(&mut self, bytes: &[u8]) -> io::Result<()> {
        for part in bytes.split_inclusive(|b| matches!(b, b'\r' | b'\n')) {
            if std::mem::take(&mut self.cr) && part == b"\n" {
                continue;
            }
            let end = part.ends_with(b"\n") || part.ends_with(b"\r");
            self.line += part.len() - usize::from(end);
            if self.line != 0 && self.retained + self.line > 4 * 1024 * 1024 {
                return Err(io::Error::other("SSE event too large"));
            }
            if end {
                self.cr = part.ends_with(b"\r");
                self.retained = if self.line == 0 {
                    0
                } else {
                    self.retained + self.line + 1
                };
                self.line = 0;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Events<'a> {
    diagnostic: Option<&'a str>,
    observation: Option<&'a str>,
    system: bool,
    media: bool,
    plugin: bool,
    next_event: bool,
    last: Option<Value>,
}
impl<'a> Events<'a> {
    fn diagnostic(route: &'a str) -> Self {
        Self {
            diagnostic: Some(route),
            ..Default::default()
        }
    }
    async fn receive(
        mut self,
        response: reqwest::Response,
        wait: bool,
        write: bool,
    ) -> Result<Value> {
        if !wait {
            if write {
                return Err(unknown(true));
            }
            return Err(Error::Failed(
                "Event stream requires --wait. Check the resource before retrying.",
            ));
        }
        self.consume(response.bytes_stream(), write)
            .await?
            .ok_or_else(|| unknown(write))
    }

    #[cfg(test)]
    fn push(&mut self, bytes: &[u8], write: bool) -> Result<Option<Value>> {
        self.chunks(&[bytes], write)
    }

    #[cfg(test)]
    fn chunks(&mut self, chunks: &[&[u8]], write: bool) -> Result<Option<Value>> {
        let source = futures::stream::iter(
            chunks
                .iter()
                .map(|b| Ok(axum::body::Bytes::copy_from_slice(b))),
        );
        futures::FutureExt::now_or_never(self.consume(source, write)).expect("in-memory stream")
    }

    async fn consume(
        &mut self,
        source: impl futures::Stream<Item = Result<axum::body::Bytes, reqwest::Error>>,
        write: bool,
    ) -> Result<Option<Value>> {
        let mut limit = EventLimit::default();
        {
            let limited = source.map(|chunk| {
                let bytes = chunk.map_err(io::Error::other)?;
                limit.observe(&bytes)?;
                Ok::<_, io::Error>(bytes)
            });
            let mut stream = std::pin::pin!(sse_stream::SseByteStream::new(limited));
            while let Some(frame) = stream.next().await {
                let frame = frame.map_err(|_| unknown(write))?;
                if let Some(value) = self.dispatch(frame, write)? {
                    return Ok(Some(value));
                }
            }
        }
        if limit.line != 0 || limit.retained != 0 {
            return Err(unknown(write));
        }
        Ok(None)
    }

    fn dispatch(&mut self, frame: sse_stream::Sse, write: bool) -> Result<Option<Value>> {
        let kind = frame.event.as_deref().unwrap_or_default().trim();
        let data = frame.data.as_deref().unwrap_or_default().trim_end();
        // 先判事件类型；终止标记或旧的成功帧不能覆盖流错误。
        if matches!(kind, "TaskError" | "task_error")
            || (kind == "error" && self.diagnostic.is_some())
        {
            if self.system {
                let payload = serde_json::from_str(data).unwrap_or_default();
                return Err(system_error(&payload, write, 1));
            }
            if self.diagnostic.is_none() {
                return Err(if write || self.next_event || self.observation.is_some() {
                    unknown(write)
                } else {
                    Error::Management(1, "Task failed. commit_state=none".into())
                });
            }
            let payload = serde_json::from_str(data).unwrap_or_default();
            return Err(diagnostic_failure(StatusCode::OK, &payload, write));
        }
        if kind == "error"
            && ((!write && !self.plugin && !self.media && !self.system)
                || data.is_empty()
                || data == "[DONE]")
        {
            return Err(unknown(write));
        }
        if self.observation.is_some() && !kind.is_empty() && data.is_empty() {
            return Err(unknown(false));
        }
        if self.next_event
            && (matches!(
                kind,
                "error" | "TaskError" | "task_error" | "done" | "completed" | "complete"
            ) || data == "[DONE]")
        {
            return Err(unknown(false));
        }
        if self.plugin && (data == "[DONE]" || matches!(kind, "done" | "complete" | "completed")) {
            return Err(unknown(write));
        }

        if data == "[DONE]" {
            return self.last.take().map(Some).ok_or_else(|| unknown(write));
        }
        if !data.is_empty() {
            let value = serde_json::from_str(data).unwrap_or_else(|_| Value::String(data.into()));
            if self.media && kind == "error" {
                return Err(media_failure(&value["commit_state"], write));
            }
            if self.system
                && (matches!(kind, "error" | "taskError") || task_error(&value).is_some())
            {
                return Err(system_error(&value, write, 1));
            }
            if self.plugin && kind == "error" {
                if write {
                    return Err(task_failure(&value, true));
                }
                let code = value["code"]
                    .as_str()
                    .filter(|code| plugin_output::PUBLIC_CODES.contains(code))
                    .unwrap_or("PLUGIN_FAILED");
                return Err(Error::Management(
                    1,
                    format!("code={code} Plugin preview failed. commit_state=none"),
                ));
            }
            if kind == "error" {
                return Err(task_failure(&value, write));
            }
            if self.observation.is_none()
                && self.diagnostic.is_none()
                && let Some(error) = task_error(&value)
            {
                return Err(if self.next_event {
                    unknown(false)
                } else {
                    task_failure(error, write)
                });
            }
            if self.plugin && kind == "preview" && !write {
                if !value["id"].is_string() {
                    return Err(unknown(false));
                }
                return Ok(Some(value));
            }

            if self.next_event {
                if kind.is_empty()
                    || !value.as_object().is_some_and(|o| !o.is_empty())
                    || [&value, &value["data"]].iter().any(|v| {
                        !v["error"].is_null()
                            || !v["TaskError"].is_null()
                            || !v["task_error"].is_null()
                            || v.as_object().is_some_and(|o| o.is_empty())
                    })
                {
                    return Err(unknown(false));
                }
                let mut frame = json!({"event":kind,"payload":value});
                if let Some(route) = self.observation {
                    check_observation_result(route, &mut frame)?;
                    self.last = Some(frame);
                    return Ok(None);
                }
                return Ok(Some(frame));
            }
            if let Some(route) = self.diagnostic
                && let Some(state) = DiagnosticFailure::receipt(&value, route)
            {
                return Err(state.error(StatusCode::OK, write));
            }
            self.last = Some(value);
        }
        if matches!(kind, "done" | "complete" | "completed") {
            return Ok(Some(self.last.take().unwrap_or_default()));
        }
        Ok(None)
    }
}
fn request_target(url: &url::Url, template: Option<&str>) -> String {
    if let Some(route) = template {
        return format!("/{route}");
    }
    url[url::Position::BeforePath..]
        .strip_prefix("/api/v1")
        .expect("admin API prefix")
        .to_owned()
}

fn confirm(
    instance: &str,
    scope: &str,
    method: &Method,
    target: &str,
    change: Option<&Value>,
    yes: bool,
) -> Result<()> {
    if yes && crate::output::structured() {
        return Ok(());
    }
    let failed = |_| Error::Failed("Cannot display management change.");
    let mut err = io::stderr().lock();
    writeln!(
        err,
        "Instance: {}\nScope: {}\nChange: {method} {}",
        instance.escape_debug(),
        scope.escape_debug(),
        target.escape_debug()
    )
    .map_err(failed)?;
    if let Some(value) = change {
        writeln!(err, "{value}").map_err(failed)?;
    }
    if yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        return Err(Error::Failed(
            "Confirmation required. Preview with --dry-run or pass --yes to apply this change.",
        ));
    }
    writeln!(err, "Apply this change? [y/N]").map_err(failed)?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|_| Error::Failed("Cannot read confirmation."))?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Err(Error::Failed("Change cancelled."));
    }
    Ok(())
}

// 上游凭据和厂商扩展可包含任意字段名，整个对象都不应出现在确认摘要或输出。
fn worker_credential_metadata(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.retain(|key, value| {
            matches!(
                key.as_str(),
                "key_id" | "status" | "expires_at" | "created_at" | "last_used_at"
            ) && !value.is_object()
                && !value.is_array()
                && !value.as_str().is_some_and(sensitive_text)
        });
    } else {
        *value = Value::String("[redacted]".into());
    }
}
fn secret_preview(method: &Method, route: &str, body: &Value) -> Value {
    // 只展示创建密钥时明确指定的归属，不复制未经校验的字段名或内容。
    if method == Method::POST
        && route == "api-keys"
        && let Some(ownership @ ("personal" | "shared")) = body["ownership"].as_str()
    {
        return json!({"ownership": ownership, "other_fields": "[redacted]"});
    }
    json!("[redacted]")
}

fn redact(value: &mut Value) {
    redact_fields(value, false, true);
}
fn sensitive_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "raw_key",
        "private_key",
        "credential",
        "credentials",
        "set-cookie",
        "set_cookie",
        "access_token",
        "access-token",
        "accesstoken",
        "refreshtoken",
        "apikey",
        "api-key",
        "api_key",
        "api.key",
        "api key",
        "authorization",
        "clientsecret",
        "secret",
        "secrets",
        "password",
        "token",
        "cookie",
    ]
    .iter()
    .any(|suffix| {
        lower.strip_suffix(suffix).is_some_and(|prefix| {
            prefix.is_empty() || prefix.ends_with(|c: char| !c.is_alphanumeric())
        })
    })
}
// 组合标记只延续已有的词；U+0345 等标记本身也有 Alphabetic 属性。
fn authority(s: &str) -> bool {
    let mut word = false;
    for (i, c) in s.char_indices() {
        if matches!(c,'\u{0300}'..='\u{036f}'|'\u{1ab0}'..='\u{1aff}'|'\u{1dc0}'..='\u{1dff}'|'\u{20d0}'..='\u{20ff}'|'\u{fe20}'..='\u{fe2f}')
        {
            continue;
        }
        if c == '/' && !word && s[i..].starts_with("//") {
            return true;
        }
        word = c.is_alphanumeric();
    }
    false
}
fn sensitive_text(text: &str) -> bool {
    credential_text::sensitive(text)
}

// 未经服务端校验的预览与错误内容维持原有严格边界。
fn sensitive_preview(text: &str) -> bool {
    if sensitive_text(text) {
        return true;
    }
    let mut prior_api = false;
    let mut prior_basic = false;
    for part in text.split_whitespace() {
        let word = part.trim_start_matches(|c: char| {
            !c.is_alphanumeric() && !matches!(c, '/' | '@' | '?' | '#' | ':')
        });
        // 无协议的主机路径也可能包含签名；不要把组织/路由、时区等普通 ID 当 URL。
        let host_path = word.split_once('/').is_some_and(|(host, _)| {
            host.contains(['.', '。', '．', '｡'])
                || host.eq_ignore_ascii_case("localhost")
                || host.contains(':')
        });
        if prior_basic
            || word.eq_ignore_ascii_case("bearer")
            || word.contains(":/")
            || host_path
            || authority(part)
            || (prior_api
                && word
                    .split([':', '='])
                    .next()
                    .is_some_and(|key| key.eq_ignore_ascii_case("key")))
            || word.contains('@')
            || word.contains(['?', '#']) && word.contains('/')
            || word.split([':', '=']).next().is_some_and(sensitive_key)
        {
            return true;
        }
        prior_api = word.eq_ignore_ascii_case("api");
        prior_basic = word.eq_ignore_ascii_case("basic");
    }
    false
}
fn safe_worker_mirror_url(text: &str) -> bool {
    if text.is_empty()
        || text.chars().any(char::is_whitespace)
        || text.contains(['@', '?', '#', '%'])
        || worker_redaction::contains_hf_token(text)
    {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(text) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    // 合法镜像路径仅包含简单路径段字符；显式拒绝 `=`、`:`、`%` 等路径凭据注入形态。
    if !url
        .path()
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        return false;
    }
    let bytes = text.as_bytes();
    !(0..bytes.len()).any(|i| credential_text::credential_at(bytes, i, true))
}
fn scrub_status(data: &mut Value) {
    // 生成的配置片段混有凭据，不能按 JSON 字段规则处理任意格式的配置文本。
    if let Some(fields) = data.as_object_mut() {
        for field in ["auth_url", "user_code", "preview"] {
            if let Some(value) = fields.get_mut(field)
                && !value.is_null()
            {
                *value = json!("[redacted]");
            }
        }
        if let Some(downloads) = fields.get_mut("downloads").and_then(Value::as_array_mut) {
            for item in downloads {
                if let Some(content) = item.get_mut("content") {
                    *content = json!("[redacted]");
                }
            }
        }
    }
    redact_result(data, false);
}
fn redact_result(value: &mut Value, worker: bool) {
    redact_fields(value, worker, false);
}
fn redact_fields(value: &mut Value, worker: bool, preview: bool) {
    let hide_text = if preview {
        sensitive_preview
    } else {
        sensitive_text
    };
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| redact_fields(item, worker, preview)),
        Value::Object(fields) => {
            fields.retain(|name, v| {
                !(credential_text::sensitive(name) || v.is_null() && sensitive_key(name))
            });
            let credential = fields.contains_key("key_preview")
                || fields.contains_key("key_id") && fields.contains_key("project_id");
            for (name, value) in fields {
                if value.is_null() {
                    continue;
                }
                if !value.is_boolean()
                    && (sensitive_key(name) || credential_text::secret_name(name))
                    && !(worker && matches!(name.as_str(), "credential" | "credentials"))
                {
                    *value = json!("[redacted]");
                    continue;
                }
                match name.to_ascii_lowercase().as_str() {
                    "credential" | "credentials" if worker => match value {
                        Value::Array(items) => {
                            items.iter_mut().for_each(worker_credential_metadata)
                        }
                        other => worker_credential_metadata(other),
                    },
                    "hf_mirrors" if worker => {
                        if let Value::Array(items) = value {
                            for item in items {
                                if !item.as_str().is_some_and(safe_worker_mirror_url) {
                                    *item = Value::String("[redacted]".into());
                                }
                            }
                        } else {
                            *value = Value::String("[redacted]".into());
                        }
                    }
                    "proxy_override" => {
                        if let Some(url) = value.get_mut("url") {
                            *url = Value::String("[redacted]".into());
                        }
                        redact_fields(value, worker, preview);
                    }
                    "base_url" | "base_url_override" if !preview => {
                        if let Value::String(url) = value {
                            web_output::project_url(url);
                        } else {
                            *value = json!("[redacted]");
                        }
                    }
                    "hf_mirrors" => redact_fields(value, worker, true),
                    "vendor_options" | "models_source" if preview => *value = json!("[redacted]"),
                    "key"
                        if name == "key"
                            && !preview
                            && !credential
                            && value.as_str().is_some_and(|s| segment(s) && s.len() < 32) =>
                    {
                        redact_fields(value, worker, preview)
                    }
                    "key" | "callback_url" | "authorization_code" | "headers" | "base_url"
                    | "proxy_url" | "base_url_override" => *value = json!("[redacted]"),
                    _ => redact_fields(value, worker, preview),
                }
            }
        }
        Value::String(s) if hide_text(s) => *value = json!("[redacted]"),
        _ => (),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_status_accepts_success_not_errors() {
        let value = json!({"data":{"commit_state":"committed"},"error":null});
        assert_eq!(result_data(value.clone(), false).unwrap(), value["data"]);
        assert!(result_data(json!({"data":{},"error":{"message":"failed"}}), false).is_err());
    }
    #[test]
    fn public_status_omits_embedded_credentials() {
        let mut data = json!({"status":"pending","auth_url":"fixture","user_code":"fixture","preview":"fixture","downloads":[{"path":"config","content":"fixture"}],"nested":{"key_preview":"masked","key":"fixture"}});
        scrub_status(&mut data);
        assert_eq!(data["status"], "pending");
        assert_eq!(data["downloads"][0]["path"], "config");
        assert!(!data.to_string().contains("fixture"));
    }
    #[test]
    fn errors_never_expose_nested_keys() {
        let Error::Remote(_, payload) = http_error(
            StatusCode::BAD_REQUEST,
            json!({"code":"invalid_input","message":"Invalid input.","params":{"key":"opaque"}}),
            false,
        ) else {
            panic!()
        };
        assert_eq!(payload["params"]["key"], "[redacted]");
        let mut result = json!({"key":"a".repeat(48)});
        redact_result(&mut result, false);
        assert_eq!(result["key"], "[redacted]");
    }
    #[test]
    fn metadata_is_not_a_credential() {
        let mut data = json!({"key":"budget","has_refresh_token":true,"config_fields":[{"key":"model"}],"token":"fixture","refresh_token":"fixture","api_key":"fixture","Authorization":"fixture","Cookie":"fixture","client_secret":"fixture","password":"fixture","private_key":"fixture"});
        redact_result(&mut data, false);
        assert_eq!(data["key"], "budget");
        assert_eq!(data["config_fields"][0]["key"], "model");
        assert_eq!(data["has_refresh_token"], true);
        assert!(!data.to_string().contains("fixture"));
    }
    #[tokio::test]
    async fn operation_projects_each_domain_once_and_checks_field_names() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let instance = format!("http://{}", listener.local_addr().unwrap());
        // Api::new 安装进程级 TLS provider，编码约定与真实回环请求共用一个客户端。
        let api = Api::new(&instance).unwrap();
        assert_target_includes_encoded_model_query(&api);
        let credentials = Credentials {
            project_key: false,
            instance,
            access_token: "placeholder".into(),
            refresh_token: String::new(),
            device_id: String::new(),
        };
        let router = axum::Router::new().route("/api/v1/observations/debug-bundles/{ticket}", axum::routing::get(|headers: axum::http::HeaderMap| async move {
            assert!(!headers.contains_key("authorization"));
            ([("content-type", "application/zip")], b"PK\x03\x04fixture diagnostic archive".as_slice())
        })).fallback(|uri: axum::http::Uri| async move {
            use axum::response::IntoResponse;
            let mut data = json!({
                "name":"Basic Models", "Headers":{"X-Custom":"PLACEHOLDER"},
                "Authorization_Code":"PLACEHOLDER", "Callback_Url":"PLACEHOLDER",
                "Vendor_Options":"PLACEHOLDER", "Proxy_Url":"PLACEHOLDER", "KEY":"PLACEHOLDER",
                "Details":"PLACEHOLDER", "Error_Message":"PLACEHOLDER",
                "hf_mirrors":["https://mirror.example.test"]
            });
            if uri.path().ends_with("/rejected") {
                return (StatusCode::BAD_REQUEST, axum::Json(json!({
                    "code":"HTTP_400", "message":"private detail", "params":{"name":"private detail"},
                    "hint":"private detail", "field":"name", "blockers":["blocked"]
                }))).into_response();
            }
            if uri.path() == "/api/v1/platform-llm" {
                data["revision"] = json!(1);
                data["status"] = json!("unset");
                data["route_id"] = Value::Null;
                data["route"] = Value::Null;
                data["eligible_routes"] = json!([]);
            } else {
                data["sk-test-PLACEHOLDER123"] = json!(true);
                data["secret=PLACEHOLDER"] = json!(true);
            }
            if uri.path() == "/api/v1/workers/events" {
                return (
                    [("content-type", "text/event-stream")],
                    format!("event: component_job\ndata: {data}\n\n"),
                )
                    .into_response();
            }
            axum::Json(json!({"data":data})).into_response()
        });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.zip");
        let data = json!({"download_url": format!("/api/v1/observations/debug-bundles/{}", "a".repeat(64))});
        download_bundle(&api, &data, Destination::prepare(&path).unwrap())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"PK\x03\x04fixture diagnostic archive"
        );
        assert!(Destination::prepare(&path).is_err());
        assert!(bundle_ticket(&json!({"download_url":format!("https://example.invalid{}", data["download_url"].as_str().unwrap())})).is_none());
        for route in [
            "vendor-plugins",
            "web-providers",
            "platform-llm",
            "workers/events",
            "reversible-redaction/rejected",
            "vendor-plugins/rejected",
            "web-providers/rejected",
            "projects/rejected",
        ] {
            let op = Operation {
                method: Method::GET,
                route: route.into(),
                profile: Profile::resolve("GET", route, "host"),
                scope: Scope::Global,
                guard: Guard::Direct,
                request_key: false,
                binary: false,
                timeout_hint_secs: None,
                secret: false,
                write: false,
            };
            let args = if route == "workers/events" {
                vec!["test", "--wait"]
            } else {
                vec!["test"]
            };
            let matches = op.decorate(Command::new("test")).get_matches_from(args);
            let mut out = Vec::new();
            let result = op
                .execute(
                    Context {
                        api: &api,
                        credentials: &credentials,
                        project: None,
                        json: false,
                        global: false,
                        read_only: true,
                    },
                    &[],
                    &matches,
                    &mut out,
                )
                .await;
            if route.ends_with("/rejected") {
                let Err(Error::Remote(_, payload)) = result else {
                    panic!("{route}")
                };
                if route == "projects/rejected" {
                    assert_eq!(payload["field"], "name");
                    assert_eq!(payload["blockers"], json!(["blocked"]));
                    assert_eq!(payload["params"]["name"], "private detail");
                } else {
                    assert!(!payload.to_string().contains("private detail"), "{route}");
                    for field in ["params", "field", "blockers", "hint"] {
                        assert!(payload.get(field).is_none(), "{route}: {field}");
                    }
                }
                continue;
            }
            result.unwrap();
            let output = String::from_utf8(out).unwrap();
            assert!(output.contains("Basic Models"), "{route}");
            assert!(!output.contains("PLACEHOLDER"), "{route}");
            assert!(
                output.contains(if route == "web-providers" {
                    "//[redacted]"
                } else {
                    "https://mirror.example.test"
                }),
                "{route}"
            );
        }
        server.abort();
    }
    #[test]
    fn public_cli_worker_list_preserves_nested_metadata() {
        let mut value = json!([{"nested":{"credentials":[{"key_id":"id","secret":"fixture"}],"hf_mirrors":["https://mirror.example.test", "https://mirror.example.test?token=fixture"]}}]);
        redact_result(&mut value, true);
        assert_eq!(value[0]["nested"]["credentials"][0], json!({"key_id":"id"}));
        assert_eq!(
            value[0]["nested"]["hf_mirrors"],
            json!(["https://mirror.example.test", "[redacted]"])
        );
    }
    #[test]
    fn public_cli_metadata_retains_versions_and_contacts() {
        let mut value = json!({"base_url":"https://api.example.test/v1", "models_source":"catalog", "vendor_options":{"mode":"Basic plan"},"ids":["claude-3.5/sonnet", "qwen2.5/72b", "v1.2/chat", "alice@example.test", "@org/pkg", "Basic plan", "token budget", "org/model#v1"]});
        let expected = value.clone();
        redact_result(&mut value, false);
        assert_eq!(value, expected);
        redact(&mut value);
        assert_eq!(value["vendor_options"], "[redacted]");
        assert_eq!(value["base_url"], "[redacted]");
        for name in [
            "secret",
            "token",
            "password",
            "api_key",
            "authorization",
            "cookie",
            "adapter_credentials",
            "headers",
        ] {
            let mut raw = json!({"vendor_options":{(name):"fixture"}});
            redact_result(&mut raw, false);
            assert_eq!(raw["vendor_options"][name], "[redacted]");
        }
        for text in [
            "https://u:placeholder@example.test",
            "//u:placeholder@example.test",
            "https://example.test/?sig=placeholder",
            "https://example.test/#token=placeholder",
            "Bearer placeholder",
            "Basic dTpw",
            "sk-test-placeholder-123",
        ] {
            assert!(sensitive_text(text));
        }
    }
    #[test]
    fn public_cli_receipts_project_urls_without_losing_update_notes() {
        let url = "https://test:placeholder@example.test//pool?sig=placeholder#fragment";
        let public = "https://example.test//pool";
        let notes =
            "## Basic token details and key error handling\nhttps://docs.example.test/notes";
        let artifact=system_receipt(json!({"data":{"revision":1,"setting":{"key":"artifact_settings","value":{"client_base_url":url,"file_public_base_url":url,"external_signed_downloads":true,"worker_s3_presigned_downloads":false,"image_compression":{"enabled":true},"s3":{"bucket":"fixture","endpoint":url,"secret_access_key":"placeholder"}}}}}), false, SystemReceipt::Setting,Some("artifact_settings")).unwrap();
        let config = &artifact["setting"]["value"];
        assert_eq!(config["client_base_url"], public);
        assert_eq!(config["file_public_base_url"], public);
        assert_eq!(config["s3"]["endpoint"], public);
        assert!(!config.to_string().contains("placeholder"));
        let release=system_receipt(json!({"data":{"current_version":"1","target_version":"2","channel":"release","entries":[{"version":"2","release_url":url,"locales":{"en-US":notes,"zh-CN":"sk-test-placeholder"}}]}}),false,SystemReceipt::Notes,None).unwrap();
        assert_eq!(release["entries"][0]["release_url"], public);
        assert_eq!(release["entries"][0]["locales"]["en-US"], notes);
        assert_eq!(release["entries"][0]["locales"]["zh-CN"], "[redacted]");
        let data = system_receipt(
            json!({"data":{"source":"system","detected_url":url}}),
            false,
            SystemReceipt::Proxy,
            None,
        )
        .unwrap();
        for origin in [
            "https://app.example.test",
            "http://sk-test-proxy1.internal:8080/",
        ] {
            let receipt = system_receipt(
                json!({"data":{"source":"system","detected_url":origin}}),
                false,
                SystemReceipt::Proxy,
                None,
            )
            .unwrap();
            assert_eq!(receipt["detected_url"], origin);
        }
        assert_eq!(data["detected_url"], public);
        let data = system_receipt(json!({"data":{"revision":1,"current_version":"1","channel":"release","check_status":"available","last_success_at":null,"last_failure":null,"skipped":false,"download_supported":false,"available_update":{"version":"2","release_url":url,"manifest_url":url,"notes":notes,"download_error":"Download unavailable."}}}),false,SystemReceipt::Update,None).unwrap();
        let offer = &data["available_update"];
        assert_eq!(offer["notes"], notes);
        assert_eq!(offer["download_error"], "Download unavailable.");
        assert_eq!(offer["release_url"], public);
        assert_eq!(offer["manifest_url"], public);
    }
    #[test]
    fn account_redaction_and_event_errors() {
        let mut value = json!({"Set-Cookie":"private","x.accessToken":"private","secret":null,"name":"组织/路由","mode":"basic","error":null,"nested":["前缀　private.invalid/a?x=1","http:/private","路径：example.invalid/private","private.invalid/signed"]});
        redact(&mut value);
        assert!(!value.to_string().contains("private"));
        assert_eq!(value["name"], "组织/路由");
        assert_eq!(value["mode"], "basic");
        assert_eq!(value.get("error"), Some(&Value::Null));
        assert!(value.get("secret").is_none());
        let mut download_settings = json!({
            "preferred_hub": "auto",
            "hf_mirrors": [
                "https://hf-mirror.com",
                "https://mirror.example.org/hf",
                "https://example.com/hf-mirror/v1.0_prod",
                "https://user:pass@hf-mirror.com",
                "https://hf-mirror.com?token=secret",
                "https://hf-mirror.com?api_key=secret",
                "https://hf-mirror.com?sig=secret",
                "https://hf-mirror.com#token=secret",
                "https://hf-mirror.com/hf_12345678901234567890123456789012",
                "hf_12345678901234567890123456789012",
                "https://hf-mirror.com/sk-ant-api03-REALKEY1234567890",
                "https://hf-mirror.com/secret=REAL",
                "https://hf-mirror.com/token:REAL",
                "https://hf-mirror.com/token%3DREAL",
                "https://hf-mirror.com/Bearer%20REAL",
                "https://hf-mirror.com/token%253DREAL"
            ],
            "shard_concurrency": 4
        });
        redact_result(&mut download_settings, true);
        assert_eq!(download_settings["hf_mirrors"][0], "https://hf-mirror.com");
        assert_eq!(
            download_settings["hf_mirrors"][1],
            "https://mirror.example.org/hf"
        );
        assert_eq!(
            download_settings["hf_mirrors"][2],
            "https://example.com/hf-mirror/v1.0_prod"
        );
        for idx in 3..16 {
            assert_eq!(
                download_settings["hf_mirrors"][idx], "[redacted]",
                "index {idx} must be redacted"
            );
        }
        // 非 worker 路由仍按通用严格规则处理，不豁免 hf_mirrors。
        let mut non_worker = json!({"hf_mirrors": ["https://hf-mirror.com"]});
        redact_result(&mut non_worker, false);
        assert_eq!(non_worker["hf_mirrors"][0], "[redacted]");
        let mut extra = json!({"x.api.key":"private","a":"api key = private","b":"例子.测试/private","c":"例子。测试/private","d":"\u{345}//private/path"});
        redact(&mut extra);
        assert!(!extra.to_string().contains("private"));
        for word in [
            "abc//def",
            "中文//词",
            "e\u{301}//test",
            "a\u{345}//b",
            "plain-rule-id",
            "basic",
        ] {
            assert!(!sensitive_text(word), "{word}");
        }
        for (write, exit) in [(true, 5), (false, 1)] {
            for frame in [
                "event:error\ndata:[DONE]\n\n",
                "event:done\ndata:{\"code\":\"bad\",\"message\":\"private\"}\n\n",
            ] {
                match Events::default().push(frame.as_bytes(), write) {
                    Err(Error::Failed(_)) => assert_eq!(exit, 1),
                    Err(Error::Management(code, _)) => assert_eq!(code, exit),
                    _ => panic!("expected stream failure"),
                }
            }
            let mut tasks = json!([{"code":"bad","message":"private"}]);
            assert!(
                matches!(check_worker_result(&mut tasks,write),Err(Error::Management(code,_)) if code==exit)
            );
        }
        for (state, exit) in [
            ("none", 1),
            ("committed", 6),
            ("partial", 7),
            ("unknown", 5),
        ] {
            let frame = format!(
                "event:error\ndata:{}\n\n",
                json!({"commit_state":state,"message":"private"})
            );
            assert!(
                matches!(Events::default().push(frame.as_bytes(),true),Err(Error::Management(code,message)) if code==exit && !message.contains("private"))
            );
        }
        assert!(matches!(
            failure(
                StatusCode::BAD_GATEWAY,
                json!({"code":"bad","message":"failed","commit_state":"unknown","retryable":false}),
                false
            ),
            Error::Management(1, _)
        ));
    }
    #[test]
    fn write_error_event_merges_all_task_commit_states() {
        for (states, exit, expected) in [
            (&["partial"][..], 7, "partial"),
            (&["none", "partial"], 7, "partial"),
            (&["partial", "none"], 7, "partial"),
            (&["none", "unknown"], 5, "unknown"),
            (&["unknown", "none"], 5, "unknown"),
            (&["none", "none"], 1, "none"),
            (&["committed", "none"], 5, "unknown"),
            (&["none", "committed"], 5, "unknown"),
            (&["committed", "committed"], 6, "committed"),
            (&["unknown", "none", "partial"], 7, "partial"),
        ] {
            let errors: Value = states
                .iter()
                .map(|state| json!({"code":"bad","message":"private","commit_state":state}))
                .collect();
            let frame = format!("event: error\ndata: {errors}\n\n");
            let Err(Error::Management(code, message)) =
                Events::default().push(frame.as_bytes(), true)
            else {
                panic!("expected task failure: {states:?}")
            };
            assert_eq!(code, exit, "{states:?}");
            assert!(
                message.contains(&format!("commit_state={expected}"))
                    && !message.contains("private")
            );
        }
    }

    #[test]
    fn write_events_merge_nested_task_states_across_the_entire_envelope() {
        let task = |state| json!({"code":"bad","message":"x","commit_state":state});
        for (payload, exit) in [
            (
                json!({"first":{"code":"bad","message":"x"},"other":{"code":"bad","message":"y","commit_state":"none"}}),
                5,
            ),
            (
                json!({"code":"bad","message":"x","commit_state":"committed","blockers":[{"id":"active"}]}),
                6,
            ),
            (
                json!([{"code":"bad","message":"x"},{"code":"bad","message":"y","commit_state":"none"}]),
                5,
            ),
            (
                json!([task("committed"),{"id":"active"},[{"label":"other"}]]),
                6,
            ),
            (
                json!({"first":{"TaskError":{"details":[]}},"other":task("none")}),
                5,
            ),
            (
                json!({"code":"bad","message":"x","result":[{"commit_state":"none"}],"blockers":[{"id":"active"}]}),
                1,
            ),
            (json!([task("partial"),{"code":"bad","message":"x"}]), 7),
            (json!([{"result":task("partial")}]), 7),
            (json!({"commit_state":"none","result":task("partial")}), 7),
            (json!({"commit_state":"committed","result":task("none")}), 5),
            (json!({"commit_state":"none","result":task("committed")}), 5),
            (
                json!({"first":task("none"),"other":{"results":[task("partial")]}}),
                7,
            ),
            (
                json!({"first":task("committed"),"other":[task("unknown")]}),
                5,
            ),
            (json!({"first":task("none"),"other":[task("none")]}), 1),
            (
                json!({"first":task("committed"),"other":[task("committed")]}),
                6,
            ),
        ] {
            for event in ["error", "done"] {
                let frame = format!("event: {event}\ndata: {payload}\n\n");
                let Err(Error::Management(code, _)) =
                    Events::default().push(frame.as_bytes(), true)
                else {
                    panic!("expected task failure: {event} {payload}")
                };
                assert_eq!(code, exit, "{event} {payload}");
            }
        }
    }

    #[test]
    fn media_rejects_missing_or_mistyped_route_bindings() {
        let image = json!({"revision":1,"enabled":false,"state":"disabled","eligible_models":[],"model_id":null,"thinking_level":null});
        let mut audio = image.clone();
        audio["mode"] = json!("native_inference");
        audio["eligible_stt_routes"] = json!([]);
        audio["eligible_text_models"] = json!([]);
        let payload = json!({"data":{"image":image,"audio":audio}});
        for (path, write) in [
            ("media-understanding", false),
            ("media-understanding/{kind}", true),
        ] {
            let Profile::Media(receipt) =
                Profile::resolve(if write { "PUT" } else { "GET" }, path, "")
            else {
                panic!("missing media profile")
            };
            assert_eq!(
                media_result(&mut payload.clone(), write, receipt).unwrap(),
                payload["data"]
            );
            for (kind, key) in [
                ("audio", "mode"),
                ("audio", "model_id"),
                ("audio", "thinking_level"),
                ("image", "model_id"),
                ("image", "thinking_level"),
            ] {
                let mut bad = payload.clone();
                bad["data"][kind].as_object_mut().unwrap().remove(key);
                assert!(media_result(&mut bad, write, receipt).is_err());
                bad["data"][kind][key] = json!(true);
                assert!(media_result(&mut bad, write, receipt).is_err());
            }
        }
        for field in ["route", "route_id", "eligible_routes"] {
            let mut bad = json!({"data":{"revision":1,"status":"unset","route":null,"route_id":null,"eligible_routes":[]}});
            bad["data"][field] = json!(false);
            assert!(media_result(&mut bad, true, MediaReceipt::Platform).is_err());
        }
    }
    #[test]
    fn media_invalid_success_never_reports_success() {
        for mut payload in [
            json!({}),
            json!({"data":{}}),
            json!({"code":"failure","message":"private"}),
            json!({"data":{"TaskError":{},"config":{}}}),
            json!({"data":[{"code":"failure","message":"private"}]}),
            json!({"data":{"commit_state":"none"}}),
        ] {
            assert!(media_result(&mut payload, false, MediaReceipt::EligibleRoutes).is_err());
        }
        assert_eq!(
            Profile::resolve("PATCH", "platform-llm", "host"),
            Profile::Generic
        );
        assert_eq!(
            Profile::resolve("POST", "connect-clients/prompts/extension", "host"),
            Profile::Generic
        );
        for bad in [
            json!({"arbitrary":true}),
            json!({"title":"ok","blocks":[{"code":"failed","message":"private"}]}),
        ] {
            assert!(media_result(&mut json!({"data":bad}), true, MediaReceipt::Title).is_err());
        }
        let err = failure(
            StatusCode::BAD_GATEWAY,
            json!({"code":"failed","message":"failure","commit_state":"unknown","retryable":false}),
            false,
        );
        assert!(matches!(err, Error::Management(1, _)));
        let receipt = json!({"commit_state":"unknown","retryable":false});
        for (write, expected) in [(false, 1), (true, 5)] {
            let Error::Management(exit, stderr) =
                media_http_failure(StatusCode::BAD_GATEWAY, &receipt, write)
            else {
                panic!("missing management receipt");
            };
            assert_eq!(exit, expected);
            assert!(stderr.contains("commit_state=unknown"));
            assert!(!stderr.contains("commit_state=none"));
        }
        for bytes in ["event:error\n\n", "event:error\ndata:[DONE]\n\n"] {
            let mut stream = Events {
                media: true,
                ..Default::default()
            };
            assert!(matches!(
                stream.push(bytes.as_bytes(), true),
                Err(Error::Management(5, _))
            ));
        }
        for (state, exit) in [
            ("unknown", 5),
            ("none", 1),
            ("partial", 7),
            ("committed", 6),
        ] {
            let mut event = Events {
                media: true,
                ..Default::default()
            };
            let frame = format!(
                "event:error\ndata:{}\n\ndata:[DONE]\n\n",
                json!({"commit_state":state,"message":"private"})
            );
            assert!(
                matches!(event.push(frame.as_bytes(),true),Err(Error::Management(actual,message)) if actual==exit&&!message.contains("private"))
            );
        }
        let mut stream = Events::default();
        assert!(matches!(
            stream.push(b"event:error\ndata:[DONE]\n\n", true),
            Err(Error::Management(5, _))
        ));
    }
    #[test]
    fn worker_task_failures_and_nested_secrets_are_not_printed() {
        let mut response =
            json!({"error":{"message":"private diagnostic","code":"execution_failed"}});
        for (write, exit, state) in [(true, 5, "unknown"), (false, 1, "none")] {
            let Err(Error::Management(actual, message)) = check_worker_result(&mut response, write)
            else {
                panic!("expected management failure")
            };
            assert_eq!(actual, exit);
            assert!(message.contains(state) && !message.contains("private"));
        }
        let token = format!("hf_{}", "private".repeat(5));
        assert!(unsafe_worker_target(&token));
        assert!(!unsafe_worker_target("hf_hub_download"));
        let card = "hf_hub_download [ok](https://repo.invalid/x)";
        let mut data = json!([{"model_id":"org/repo@main", "card":card, "extra":{"hf_api_key":"private"},"urls":["/worker/v1/streams/private","https://example.invalid/x#private",format!("Bearer {token}"),"[docs](https://user:private@example.invalid/x)"]}]);
        check_worker_result(&mut data, false).unwrap();
        assert_eq!(data[0]["model_id"], "org/repo@main");
        assert_eq!(data[0]["card"], card);
        assert!(!data.to_string().contains("private"));
    }

    #[test]
    fn secret_preview_only_discloses_explicit_key_ownership() {
        for ownership in ["shared", "personal"] {
            let body = json!({"ownership": ownership, "key": "private", "token": "private",
                "secret": "private", "secrets": {"nested": "private"}, "unknown": "private"});
            assert_eq!(
                secret_preview(&Method::POST, "api-keys", &body),
                json!({"ownership": ownership, "other_fields": "[redacted]"})
            );
            assert_eq!(
                secret_preview(&Method::PATCH, "api-keys", &body),
                "[redacted]"
            );
            assert_eq!(secret_preview(&Method::POST, "grant", &body), "[redacted]");
        }
        for body in [
            json!("shared"),
            json!({}),
            json!({"ownership":"shared extra"}),
            json!({"ownership": ["shared"]}),
        ] {
            assert_eq!(
                secret_preview(&Method::POST, "api-keys", &body),
                "[redacted]"
            );
        }
    }

    #[test]
    fn worker_preview_and_output_protect_proxy_and_preserve_key_ids() {
        let mut body = json!({"node_policy":{"proxy_override":{"mode":"explicit","url":"http://test:fixture-password@example.invalid"}}});
        let mut data = json!({"credential":{"key_id":"new","secret":"private"},"credentials":[{"key_id":"old","raw_key":"private"}],"token":"private","entitlement_summary":body.clone()});
        redact(&mut body);
        assert!(!body.to_string().contains("fixture-password"));
        redact_result(&mut data, true);
        assert_eq!(data["credential"]["key_id"], "new");
        assert_eq!(data["credentials"][0]["key_id"], "old");
        assert!(!data.to_string().contains("private"));
        assert!(!data.to_string().contains("fixture-password"));
        redact(&mut data);
        assert_eq!(data["credential"], "[redacted]");
    }
    #[test]
    fn unsafe_commit_states_require_inspection() {
        for (state, exit) in [("unknown", 5), ("committed", 6), ("partial", 7)] {
            let err = failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"code":"CONFLICT","message":"Refresh","field":"name","blockers":[{"id":"active"}],"commit_state":state,"retryable":false}),
                true,
            );
            let Error::Management(code, text) = err else {
                panic!()
            };
            assert_eq!(code, exit);
            for value in [
                state,
                "CONFLICT",
                "Refresh",
                "name",
                "active",
                "retryable=false",
                "Do not retry",
            ] {
                assert!(text.contains(value));
            }
        }
    }
    #[test]
    fn worker_events_return_next_complete_frame_without_waiting_for_done() -> Result<()> {
        let mut events = Events {
            next_event: true,
            ..Default::default()
        };
        assert_eq!(
            events.chunks(
                &[
                    b": heartbeat\n\nevent: component_job\ndata: {\"job_id\":",
                    b"\"abc\"}\n\n"
                ],
                false
            )?,
            Some(json!({"event":"component_job","payload":{"job_id":"abc"}}))
        );
        Ok(())
    }

    #[test]
    fn system_settings_receipts_preserve_nested_commit_and_hide_credentials() {
        for input in [
            json!({}),
            json!({"data":{}}),
            json!({"data":[]}),
            json!({"error":"upstream","data":{"revision":0}}),
            json!({"data":[{"task_error":{"commit_state":"unknown"}}]}),
        ] {
            let Err(Error::Management(code, text)) =
                system_receipt(input, false, SystemReceipt::Update, None)
            else {
                panic!("expected read error")
            };
            assert_ne!(code, 5);
            assert!(text.contains("unknown"));
        }
        for states in [["none", "committed"], ["committed", "none"]] {
            let input = json!({"data":[{"TaskError":{"commit_state":states[0]}},{"error":{"commit_state":states[1]}}]});
            assert!(matches!(
                system_receipt(input, true, SystemReceipt::Update, None),
                Err(Error::Management(5, _))
            ));
        }
        let data=system_receipt(json!({"data":{"revision":1,"setting":{"key":"outbound_proxy","value":{"proxies":[{"name":"accesskey MARK","id":"id","url":"http://MARK:MARK@localhost","has_credentials":true,"proxy_user":"MARK","user.name":"MARK","secret_access_key":"MARK"}]}}}}),false,SystemReceipt::Setting,Some("outbound_proxy")).unwrap();
        assert!(!data.to_string().contains("MARK"));
        assert_eq!(data["setting"]["key"], "outbound_proxy");
        assert_eq!(
            data["setting"]["value"]["proxies"][0]["has_credentials"],
            true
        );
    }
    #[test]
    fn system_settings_complete_destinations_and_extensions() {
        for item in [
            json!(1),
            json!({"model":"m","provider_id":"p","rpm_limit":"10"}),
            json!({"model":"m","provider_id":"p","rpm_limit":null,"worker_id":1}),
        ] {
            let data = json!({"revision":1,"setting":{"key":"rpm_admission","value":{"queue_capacity":1,"preferred_wait_ms":0,"total_wait_ms":0,"destinations":[item]}}});
            assert!(
                system_receipt(
                    json!({"data":data}),
                    false,
                    SystemReceipt::Setting,
                    Some("rpm_admission")
                )
                .is_err()
            );
        }
        let entry = json!({"id":"v","capability":"vendor_plugin","version":"1","source":"builtin","status":"ok"});
        for k in ["version", "source", "status"] {
            let mut bad = entry.clone();
            bad[k] = Value::Null;
            assert!(
                system_receipt(
                    json!({"data":[bad]}),
                    false,
                    SystemReceipt::Extensions,
                    None
                )
                .is_err()
            );
        }
        assert_eq!(
            system_receipt(
                json!({"data":[entry]}),
                false,
                SystemReceipt::Extensions,
                None
            )
            .unwrap()[0],
            entry
        );
    }
    #[test]
    fn system_settings_event_states_are_scoped() {
        for kind in ["error", "TaskError", "message"] {
            for (write, state, exit) in [
                (false, "unknown", 1),
                (true, "committed", 6),
                (true, "partial", 7),
            ] {
                let value = if kind == "message" {
                    json!({"data":[{"TaskError":{"commit_state":state}}]})
                } else {
                    json!({"commit_state":state})
                };
                let mut stream = Events {
                    system: true,
                    ..Default::default()
                };
                let bytes = format!("event:{kind}\ndata:{value}\n\n");
                assert!(
                    matches!(stream.push(bytes.as_bytes(),write),Err(Error::Management(code,text)) if code==exit&&text.contains(state))
                );
            }
        }
        for mut stream in [
            Events::default(),
            Events {
                media: true,
                ..Default::default()
            },
        ] {
            assert!(
                matches!(stream.push(b"data:{\"data\":{\"TaskError\":{\"commit_state\":\"unknown\"}}}\n\n",false),Err(Error::Management(1,text)) if text.contains("commit_state=none"))
            );
        }
        let mut host = Events::default();
        assert!(matches!(
            host.push(
                b"event:TaskError\ndata:{\"commit_state\":\"committed\"}\n\ndata:[DONE]\n\n",
                false
            ),
            Err(Error::Management(1, text)) if text.contains("commit_state=none")
        ));
    }
    #[test]
    fn stream_error_overrides_previous_frame_and_done() {
        for write in [false, true] {
            for payload in [
                "[DONE]",
                "",
                r#"{"code":"FAILED","message":"private","retryable":false,"commit_state":"unknown"}"#,
            ] {
                let mut events = Events::default();
                let frame = format!("data: 1\n\nevent: error\ndata: {payload}\n\n");
                let error = events.push(frame.as_bytes(), write).unwrap_err();
                assert_eq!(matches!(error, Error::Management(5, _)), write);
                assert!(!format!("{error:?}").contains("private"));
            }
        }
    }

    #[tokio::test]
    async fn host_sse_allows_success_with_commit_metadata() -> Result<()> {
        let body =
            "data: {\"commit_state\":\"none\",\"data\":{\"id\":\"host\"}}\n\ndata: [DONE]\n\n";
        let response = axum::http::Response::builder()
            .header("content-type", "text/event-stream")
            .body(reqwest::Body::from(body))
            .unwrap();
        let result = decode(response.into(), true, false, false, false).await?;
        assert_eq!(result_data(result, false)?, json!({"id":"host"}));
        Ok(())
    }

    #[tokio::test]
    async fn performance_json_errors_precede_success_decoding() {
        for route in [
            "performance/timeline",
            "performance/snapshot",
            "performance/export",
        ] {
            let body = json!({"code":"FAILED","message":"private","retryable":false,"commit_state":"unknown"});
            let response = axum::http::Response::builder()
                .header("content-type", "application/json; charset=utf-8")
                .body(reqwest::Body::from(body.to_string()))
                .unwrap();
            let error = diagnostic_response(response.into(), route, false, false, None)
                .await
                .unwrap_err();
            assert!(
                matches!(error,Error::Failed(message) if message.contains("commit_state=unknown") && !message.contains("private")),
                "{route}"
            );
        }
    }

    #[test]
    fn only_platform_detail_history_is_not_a_task_failure() {
        let cause = json!({"code":"failed","message":"private","layer":"platform","component":"mcp","kind":"mcp","retryable":false});
        let detail = json!({"data":{"error_chain":[cause]}});
        let route = "observations/platform-errors/{id}";
        assert!(DiagnosticFailure::receipt(&detail, route).is_none());
        for (payload, route) in [
            (detail, "performance/timeline"),
            (json!({"data":{"metadata":{"error_chain":[cause]}}}), route),
            (json!({"data":{"error_chain":[{"TaskError":cause}]}}), route),
        ] {
            assert!(DiagnosticFailure::receipt(&payload, route).is_some());
        }
    }
    #[test]
    fn diagnostic_nested_states_and_failed_frames() {
        for (state, code) in [
            ("partial", 7),
            ("committed", 6),
            ("none", 1),
            ("unknown", 5),
        ] {
            for value in [
                json!({"data":[{"meta":1},{"TaskError":{"commit_state":state}}]}),
                json!({"data":{"task_error":[{"commit_state":state}],"metadata":{"nested":[{},true]}}}),
            ] {
                assert!(
                    matches!(diagnostic_data(value.clone(),"performance/recording",true),Err(Error::Management(n,_)) if n==code)
                );
                let frame = format!("data: {value}\n\ndata: 1\n\ndata: [DONE]\n\n");
                assert!(
                    matches!(Events::diagnostic("performance/recording").push(frame.as_bytes(),true),Err(Error::Management(n,_)) if n==code)
                );
                let error = Events::diagnostic("performance/recording")
                    .push(frame.as_bytes(), false)
                    .unwrap_err();
                assert!(!matches!(error, Error::Management(5, _)));
                assert!(format!("{error:?}").contains(&format!("commit_state={state}")));
            }
        }
        for kind in ["TaskError", "task_error"] {
            for payload in ["", "[DONE]"] {
                let frame =
                    format!("data: 1\n\nevent: {kind}\ndata: {payload}\n\ndata: [DONE]\n\n");
                assert!(
                    Events::diagnostic("performance/recording")
                        .push(frame.as_bytes(), false)
                        .is_err()
                );
            }
        }
    }
    #[tokio::test]
    async fn diagnostic_summaries_are_useful_without_file_access() {
        let response = |mime, body: &'static str| {
            axum::http::Response::builder()
                .header("content-type", mime)
                .header("x-stravia-archive-entries", "metrics.prom,trace.json")
                .body(reqwest::Body::from(body))
                .unwrap()
                .into()
        };
        let snapshot = diagnostic_response(
            response(
                "text/plain",
                "# metrics\nstravia_requests{label=\"private\"} 42\n",
            ),
            "performance/snapshot",
            false,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            snapshot["samples"],
            json!([{"name":"stravia_requests","value":42.0}])
        );
        let timeline = diagnostic_response(
            response(
                "application/json",
                r#"{"traceEvents":[{"name":"proxy.run"}],"metadata":{},"displayTimeUnit":"ms"}"#,
            ),
            "performance/timeline",
            false,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(timeline["event_names"], json!(["proxy.run"]));
        let zip = diagnostic_response(
            response("application/zip", "PK\x03\x04abcdefghijklmnopqr"),
            "performance/export",
            false,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(zip["files"], json!(["metrics.prom", "trace.json"]));
        assert!(Destination::prepare(Path::new("out.zip")).is_ok());
    }

    #[test]
    fn capabilities_preserve_only_public_permission_labels() {
        let mut snapshot = json!({
            "edition":"ce", "auth_mode":"single_admin", "capabilities":[],
            "license_status":null, "license_tier":null, "degraded_reason":"api_key:read",
            "permissions":["api_key:read", "own_api_key:read"]
        });
        let report = report_data(snapshot.clone(), "capabilities").unwrap();
        assert_eq!(report["permissions"], snapshot["permissions"]);
        assert_eq!(report["degraded_reason"], "[redacted]");
        snapshot["permissions"] = json!(["api_key:private", {"api_key":"private"}]);
        let report = report_data(snapshot, "capabilities").unwrap();
        assert!(!report.to_string().contains("private"));
    }

    #[test]
    fn empty_stats_are_not_unknown_usage() {
        for count in [0, 1] {
            let stats = report_data(json!({"data":{"total_requests":count,"total_input_tokens":null,"total_output_tokens":null,"upstream_error_count":0,"billing":{},"actual_cost":{},"currency":{}}}),"stats/overview").unwrap();
            assert_eq!(
                stats["total_tokens"],
                if count == 0 { json!(0) } else { Value::Null }
            );
        }
    }

    #[tokio::test]
    async fn diagnostic_private_output_is_complete_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        for (route, mime, body) in [
            (
                "performance/snapshot",
                "text/plain",
                "# metrics\nstravia_requests 42\n",
            ),
            (
                "performance/timeline",
                "application/json",
                r#"{"traceEvents":[],"metadata":{},"displayTimeUnit":"ms"}"#,
            ),
            (
                "performance/export",
                "application/zip",
                "PK\x03\x04abcdefghijklmnopqr",
            ),
        ] {
            let path = dir.path().join(route.rsplit('/').next().unwrap());
            let response = || {
                axum::http::Response::builder()
                    .header("content-type", mime)
                    .body(reqwest::Body::from(body))
                    .unwrap()
                    .into()
            };
            let summary = diagnostic_response(response(), route, false, false, Some(&path))
                .await
                .unwrap();
            assert_eq!(summary["output"], json!(path));
            assert!(
                diagnostic_response(response(), route, false, false, Some(&path))
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), body.as_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }
    #[tokio::test]
    async fn diagnostic_large_timeline_and_bare_task_error() {
        for fail in [false, true] {
            let last = if fail {
                json!({"code":"failure","message":"private","layer":"platform","component":"mcp","kind":"mcp"})
            } else {
                json!({"name":"ok"})
            };
            let body=json!({"displayTimeUnit":"ms","metadata":{},"traceEvents":[{"name":"x".repeat(4194305)},last]}).to_string();
            let response = axum::http::Response::builder()
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))
                .unwrap();
            let result =
                diagnostic_response(response.into(), "performance/timeline", false, false, None)
                    .await;
            if fail {
                assert!(
                    matches!(result,Err(Error::Failed(msg)) if msg.contains("commit_state=unknown"))
                )
            } else {
                let summary = result.unwrap();
                assert_eq!(summary["events"], 2);
                assert!(summary["hint"].as_str().unwrap().contains("--output"));
            }
        }
    }
    #[tokio::test]
    async fn binary_delivery_rejects_error_documents_and_oversized_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        for mime in [
            "application/json",
            "application/problem+json",
            "text/html; charset=utf-8",
            "text/event-stream",
        ] {
            let response = axum::http::Response::builder()
                .header("content-type", mime)
                .body(reqwest::Body::from("unexpected"))
                .unwrap()
                .into();
            assert!(
                binary_response(response, Some(Destination::prepare(&path).unwrap()), false)
                    .await
                    .is_err(),
                "{mime}"
            );
            assert!(!path.exists());
        }
        let block = axum::body::Bytes::from(vec![0u8; 1024 * 1024]);
        let chunks = futures::stream::iter((0..65).map(move |_| Ok::<_, io::Error>(block.clone())));
        let response = axum::http::Response::builder()
            .header("content-type", "application/octet-stream")
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap()
            .into();
        assert!(
            matches!(binary_response(response, Some(Destination::prepare(&path).unwrap()), false).await, Err(Error::Failed(message)) if message.contains("64 MiB"))
        );
        assert!(!path.exists());
    }

    #[test]
    fn management_timeout_uses_catalog_hint_on_the_request() {
        let mut meta = json!({"command_path":["example"],"cli_auth_supported":true,"operation_id":"example","method":"GET","path_template":"/example","params":[],"guard":"direct","secret_output":false,"permissions":[{"action":"read"}]});
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for seconds in [None, Some(60), Some(130)] {
            meta["timeout_hint_secs"] = json!(seconds);
            let (op, _) = Operation::parse(&CommandMeta::deserialize(&meta).unwrap()).unwrap();
            let request = op
                .apply_timeout(client.get("http://127.0.0.1/"))
                .build()
                .unwrap();
            assert_eq!(request.timeout().copied(), seconds.map(Duration::from_secs));
        }
    }

    #[test]
    fn request_key_only_decorates_declared_writes_and_preserves_request_id() {
        let mut meta = json!({"command_path":["example"],"cli_auth_supported":true,"operation_id":"example","method":"POST","path_template":"/example","params":[],"guard":"confirm","secret_output":false,"permissions":[{"action":"write"}], "request_schema":{}, "idempotency":"request_key"});
        let parse = |v: &Value| {
            let (op, _) = Operation::parse(&CommandMeta::deserialize(v).unwrap()).unwrap();
            op.decorate(Command::new("example")).try_get_matches_from([
                "example",
                "--idempotency-key",
                "first",
            ])
        };
        let args = parse(&meta).unwrap();
        let mut body = json!({});
        set_request_key(
            &mut body,
            args.get_one::<String>("idempotency-key").unwrap(),
        )
        .unwrap();
        assert!(set_request_key(&mut body, "other").is_err());
        assert_eq!(body["request_id"], "first");
        meta["idempotency"] = json!("none");
        assert!(parse(&meta).is_err());
    }

    #[test]
    fn diagnostic_ticket_cannot_be_downgraded_by_catalog() {
        for (resource, kind) in [
            ("interactions", "interaction"),
            ("rejections", "rejection"),
            ("platform-errors", "platform_error"),
        ] {
            let meta = json!({"command_path":["bundle"],"cli_auth_supported":true,"operation_id":format!("observation_{kind}_bundle"),"method":"POST","path_template":format!("/observations/{resource}/{{id}}/debug-bundle-tickets"),"params":[],"guard":"confirm","secret_output":false,"permissions":[{"action":"manage_security"}]});
            let (op, _) = Operation::parse(&CommandMeta::deserialize(&meta).unwrap()).unwrap();
            assert!(op.secret && op.write);
            let cmd = op.decorate(Command::new("bundle"));
            assert!(
                cmd.clone()
                    .try_get_matches_from(["bundle", "--output", "out.zip"])
                    .is_ok()
            );
            assert!(
                cmd.try_get_matches_from([
                    "bundle",
                    "--output",
                    "out.zip",
                    "--to-file",
                    "out.json"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn diagnostic_receipts_reject_embedded_failures() {
        for value in [
            json!({}),
            json!({"data":{}}),
            json!({"error":"private","data":{}}),
            json!({"code":"private","commit_state":"unknown","retryable":false,"message":"private"}),
            json!({"data":[{"TaskError":"private"}]}),
            json!({"data":{"items":[{"id":"x","trace_id":"t","domain":"x","occurred_at":1,"info":{"task_error":"private"}}],"next_cursor":null,"total":1}}),
        ] {
            assert!(matches!(
                diagnostic_data(value.clone(), "observations/platform-errors", false),
                Err(Error::Failed(_))
            ));
            assert!(matches!(
                diagnostic_data(value, "performance/recording", true),
                Err(Error::Management(5, _))
            ));
        }
        assert!(matches!(
            Events::diagnostic("performance/recording").push(
                b"event: error\ndata: {\"commit_state\":\"committed\"}\n\n",
                true
            ),
            Err(Error::Management(6, _))
        ));
        assert_ne!(
            Profile::resolve(
                "PATCH",
                "performance/recording",
                "performance_recording_update"
            ),
            Profile::Diagnostic
        );
    }

    #[test]
    fn observation_extensions_keep_their_own_contract() {
        for (route, id, expected) in [
            ("/observations/host", "observation_host", false),
            ("/observations/interactions", "host_list", false),
            (
                "/observations/interactions",
                "observation_interaction_forest",
                true,
            ),
        ] {
            let meta = json!({"command_path":["list"],"cli_auth_supported":true,"operation_id":id,"method":"GET","path_template":route,"params":[],"guard":"direct","secret_output":false,"permissions":[{"action":"read"}]});
            let (op, _) = Operation::parse(&CommandMeta::deserialize(&meta).unwrap()).unwrap();
            assert_eq!(op.report(), expected);
            assert_eq!(op.profile == Profile::Observation, expected);
        }
    }

    #[tokio::test]
    async fn observation_stream_checks_error_after_valid_frame() {
        let good = "event: observation\ndata: {\"sequence\":1,\"kind\":\"x\",\"occurred_at\":2,\"nested\":[\"X-Auth-Token private\"]}\n\n";
        for tail in [
            "",
            "event: error\ndata: [DONE]\n\n",
            "event: error\ndata: private\n\n",
            "event: error\ndata: private\n",
            "data: incomplete",
            "event: error\r\n",
        ] {
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(reqwest::Body::from(format!("{good}{tail}")))
                    .unwrap(),
            );
            let result = observation_stream(response, "observations/events", true).await;
            if tail.is_empty() {
                assert_eq!(result.unwrap()["payload"]["nested"][0], "[redacted]");
            } else {
                assert!(matches!(result,Err(Error::Failed(msg)) if !msg.contains("private")));
            }
        }
    }

    #[test]
    fn live_snapshot_validates_blocks_without_reinterpreting_business_payloads() {
        for block in [
            json!({"code":"failed","message":"private"}),
            json!({"commit_state":"none"}),
        ] {
            let mut events = Events {
                observation: Some("observations/interactions/{id}/live"),
                next_event: true,
                ..Default::default()
            };
            let frame = format!(
                "event: live_snapshot\ndata: {}\n\n",
                json!({"blocks":[block]})
            );
            assert!(
                matches!(events.push(frame.as_bytes(),false),Err(Error::Failed(msg)) if !msg.contains("private"))
            );
        }
        let mut business = json!({"runs":[{"events":[{"payload":{"commit_state":"none","items":[{"code":"ok","message":"business"}]}}]}],"snapshot_sequence":1});
        check_observation_result("observations/interactions/{id}/events", &mut business).unwrap();
        let host = json!({"commit_state":"none","data":{"id":"host"}});
        assert_eq!(result_data(host, false).unwrap(), json!({"id":"host"}));
    }

    #[test]
    fn observation_results_distinguish_business_errors_from_task_failures() {
        assert!(matches!(
            observation_data(json!({"commit_state":"none","data":{"items":[],"total":0}})),
            Err(Error::Failed(_))
        ));
        for mut bad in [
            json!({"items":[{"code":"failed","message":"private"}],"total":1}),
            json!({"items":[[{"TaskError":{}}]],"total":1}),
            json!({}),
            json!({"items":[],"total":1,"error":{}}),
            json!({"TaskError":{}}),
            json!({"data":{"error":{}}}),
        ] {
            assert!(matches!(
                check_observation_result("observations/client-errors", &mut bad),
                Err(Error::Failed(_))
            ));
        }
        let mut client = json!({
            "items": [
                {"error": {"source": "upstream", "message": "Bearer private"}},
                {"error": {"source": "upstream", "message": "retry"}}
            ],
            "total": 2
        });
        check_observation_result("observations/client-errors", &mut client).unwrap();
        assert_eq!(client["items"][0]["error"]["message"], "[redacted]");
        assert_eq!(client["items"][1]["error"]["message"], "retry");
        let mut upstream = json!({"error":{"id":"a","error":{"message":null}},"events":[],"attempts":[],"snapshot_sequence":4});
        check_observation_result("observations/upstream-errors/{id}", &mut upstream).unwrap();
        assert_eq!(upstream["error"]["id"], "a");
        for frame in [
            "event: error\ndata: {}\n\n",
            "event: observation\ndata: {\"data\":{\"error\":{}}}\n\n",
            "event: observation\ndata: {}\n\n",
            "event: TaskError\n\n",
        ] {
            let mut events = Events {
                next_event: true,
                ..Default::default()
            };
            assert!(matches!(
                events.push(frame.as_bytes(), false),
                Err(Error::Failed(_))
            ));
        }
    }
    #[test]
    fn sse_handles_bom_cr_and_rejects_unterminated_writes() -> Result<()> {
        let frame =
            Events::default().chunks(&[b"\xef", b"\xbb\xbfevent: done\rdata: 17\r\r"], false)?;
        assert_eq!(frame, Some(json!(17)));
        for tail in ["event: done\r", "data: [DONE]", "event: done\r\n"] {
            let result = Events::default().chunks(&[b"data: 17\n\n", tail.as_bytes()], true);
            assert!(matches!(result, Err(Error::Management(5, _))));
        }
        Ok(())
    }

    #[test]
    fn sse_limits_unfinished_events_across_chunks() {
        let line = vec![b'x'; 4 * 1024 * 1024];
        let mut events = Events::default();
        assert!(events.chunks(&[&line, b"\r", b"\n\r\n"], false).is_ok());
        assert!(events.chunks(&[&line, b"x\n\n"], false).is_err());
        assert!(
            events
                .chunks(&[b"data: a\r", b"\n", &line, b"\n\n"], false)
                .is_err()
        );
    }

    #[test]
    fn mime_matches_only_the_complete_event_stream_type() {
        for (value, expected) in [
            ("Text/Event-Stream; charset=utf-8", true),
            ("text/event-stream-extra", false),
            ("text/event-stream; broken", false),
        ] {
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-type", value)
                    .body(reqwest::Body::from(""))
                    .unwrap(),
            );
            assert_eq!(event_stream(&response), expected, "{value}");
        }
    }

    #[test]
    fn split_sse_and_done() -> Result<()> {
        let mut events = Events::default();
        assert_eq!(
            events.chunks(
                &[
                    b": ping\r\n\r\ndata: 1\n\nevent: done\r",
                    b"\ndata: {\"data\":",
                    b"false}\r",
                    b"\n\r\n"
                ],
                false
            )?,
            Some(json!({"data":false}))
        );
        Ok(())
    }
    #[test]
    fn partial_response_reports_recovery_ids_without_provider_secrets() {
        let value = json!({"data":{"commit_state":"partial","provider_id":"connection","session_id":"session","provider":{"key":"private"}}});
        let Err(Error::Management(7, message)) = result_data(value, true) else {
            panic!()
        };
        for item in [
            "commit_state=partial",
            "connection",
            "session",
            "Do not retry",
        ] {
            assert!(message.contains(item));
        }
        assert!(!message.contains("private"));
    }

    #[tokio::test]
    async fn plugin_preview_and_task_errors_do_not_report_false_success() {
        let mut events = Events {
            plugin: true,
            ..Default::default()
        };
        let frame = events
            .push(
                b"event: progress\ndata: {}\n\nevent: preview\ndata: {\"id\":\"a\"}\n\n",
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(frame["id"], "a");
        let mut error = Events {
            plugin: true,
            ..Default::default()
        };
        assert!(matches!(error.push(br#"event: error
data: {"code":"artifact_corrupt","message":"private"}

"#,false),Err(Error::Management(1,message)) if message.contains("artifact_corrupt") && !message.contains("private")));
        let mut write_events = Events {
            plugin: true,
            ..Default::default()
        };
        assert!(
            matches!(write_events.push(b"event: error\ndata: {\"message\":\"private\"}\n\n", true),
            Err(Error::Management(5,message)) if message.contains("commit_state=unknown") && !message.contains("private"))
        );
        let mut source = json!({"id":"repo","repository_id":1,"enabled":false,"error":{"code":"network","message":"private"}});
        check_plugin_result(&mut source, true, true).unwrap();
        assert_eq!(source["error"]["code"], "network");
        assert!(!source.to_string().contains("private"));
        for write in [false, true] {
            let empty = reqwest::Response::from(
                axum::http::Response::builder()
                    .status(200)
                    .header("content-length", 0)
                    .body(reqwest::Body::from(""))
                    .unwrap(),
            );
            assert!(decode(empty, false, write, false, true).await.is_err());
        }
        for key in ["error", "task_error", "TaskError"] {
            let mut data = json!({key:{"message":"private"}});
            assert!(matches!(
                check_plugin_result(&mut data, false, false),
                Err(Error::Management(1, _))
            ));
            assert!(matches!(
                check_plugin_result(&mut data, true, false),
                Err(Error::Management(5, _))
            ));
        }
    }

    #[test]
    fn host_statistics_accept_custom_data_but_not_empty_or_failed_receipts() -> Result<()> {
        let route = "stats/latency";
        let latency = json!({"p50_ms":42});
        assert_eq!(report_data(json!({"data":latency}), route)?, latency);
        let result = report_data(
            json!({"data":{"error":null,"X-Auth-Token":"MARK","model":"组织//model#v1"}}),
            route,
        )?;
        assert_eq!(
            result,
            json!({"error":null,"X-Auth-Token":"[redacted]","model":"组织//model#v1"})
        );
        let error =
            json!({"code":"FAIL","message":"private","commit_state":"none","retryable":false});
        for receipt in [
            json!({}),
            json!({"data":{}}),
            json!({"TaskError":{},"data":latency}),
            json!({"data":{"task_error":{}}}),
            json!({"data":error}),
            error,
        ] {
            assert!(matches!(report_data(receipt, route), Err(Error::Failed(_))));
        }
        Ok(())
    }

    #[tokio::test]
    async fn statistics_read_rejects_empty_and_nested_failures_without_replaying_diagnostics() {
        for body in [
            "",
            "{",
            "{}",
            r#"{"data":{}}"#,
            r#"{"code":"INTERNAL_ERROR","message":"private","commit_state":"none","retryable":false}"#,
            r#"{"data":{"status":"running","version":"1"}}"#,
            r#"{"data":[],"TaskError":{"message":"private"}}"#,
            r#"{"data":[],"task_error":{"message":"private"}}"#,
            r#"{"data":{"error":{"message":"private"}}}"#,
        ] {
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-length", body.len())
                    .body(reqwest::Body::from(body))
                    .unwrap(),
            );
            let result = decode(response, false, false, false, false)
                .await
                .and_then(|data| report_data(data, "stats/overview"));
            assert!(matches!(result, Err(Error::Failed(message)) if !message.contains("private")));
        }
        for route in [
            "status",
            "capabilities",
            "instance-window",
            "stats/runtime-resources",
            "stats/overview",
            "stats/models",
        ] {
            assert!(matches!(
                report_data(
                    json!({"code":"FAIL","message":"private","commit_state":"none","retryable":false}),
                    route
                ),
                Err(Error::Failed(_))
            ));
        }
        assert!(
            report_data(json!({"data":null}), "stats/runtime-resources")
                .unwrap()
                .is_null()
        );
        assert!(report_data(json!({"data":[]}), "stats/overview").is_err());
        assert!(report_data(json!({"data":[{}]}), "stats/models").is_err());
        let rows=report_data(json!({"error":null,"data":[{"model":"组织//model#v1","request_count":2,"upstream_error_count":2,"error":null,"variants":[{"provider":"Bearer fixture","path":"/private/fixture","Set-Cookie":"fixture","accessToken":["fixture"],"label":"access-token=fixture","error":{"message":"fixture"},"api_key_id":"visible"}]}]}),"stats/models").unwrap();
        assert_eq!(rows[0]["upstream_error_count"], 2);
        assert_eq!(rows[0]["model"], "组织//model#v1");
        assert_eq!(rows[0]["variants"][0]["api_key_id"], "visible");
        assert!(rows[0]["error"].is_null());
        assert!(!rows.to_string().contains("fixture"));
        let mut events = Events::default();
        assert!(
            events
                .push(b"data: {\"data\":[]}\n\n", false)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            events.push(b"event: error\ndata: [DONE]\n\n", false),
            Err(Error::Failed(_))
        ));
        let result = Events::default().push(
            b"event: error\ndata: {\"message\":\"private\",\"commit_state\":\"unknown\"}\n\n",
            false,
        );
        assert!(matches!(result,Err(Error::Failed(message)) if !message.contains("private")));
    }

    #[tokio::test]
    async fn stream_eof_before_result_only_reports_unknown_for_writes() {
        let response = |body: &'static str| {
            reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-type", "text/event-stream")
                    .header("content-length", body.len())
                    .body(reqwest::Body::from(body))
                    .unwrap(),
            )
        };
        let empty = response("");
        assert_eq!(empty.content_length(), Some(0));
        assert!(
            matches!(decode(empty, true, false, true,false).await, Err(Error::Failed(message)) if message.contains("Could not read"))
        );
        assert!(matches!(
            decode(response(""), true, true, false, false).await,
            Err(Error::Management(5, _))
        ));
        let read = decode(response(": heartbeat\n\n"), true, false, true, false)
            .await
            .unwrap_err();
        assert!(
            matches!(read,Error::Failed(message) if message.contains("Could not read") && !message.contains("commit_state"))
        );
        let write = decode(
            response("event: progress\ndata: 9\n\n"),
            true,
            true,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(write,Error::Management(5,message) if message.contains("Do not retry")));
    }

    #[test]
    fn redaction_receipts_fail_closed() {
        for write in [true, false] {
            for value in [
                Value::Null,
                json!({"data":{}}),
                json!({"data":[],"commit_state":"none"}),
                json!({"code":"FAILED","message":"private","data":{"id":"custom.valid"}}),
                json!({"data":[{"code":"invalid_input","message":"private"}]}),
                json!({"data":{"task_error":"private"}}),
                json!({"data":{"TaskError":"private"}}),
                json!({"data":{"error":"private"}}),
                json!({"data":{"items":[{"error":{"message":"private"}}]}}),
            ] {
                let error = redaction_result(value, write, false).unwrap_err();
                assert_eq!(matches!(error, Error::Management(5, _)), write);
            }
        }
        let value = redaction_result(
            json!({"data":{"id":"custom.secret-id","text":"private","spec":{"text":"private"}}}),
            false,
            false,
        )
        .unwrap();
        assert_eq!(value, json!({"id":"custom.secret-id"}));
        assert!(matches!(
            redaction_result(json!({"ok":true,"data":{"error":"private"}}), true, true),
            Err(Error::Management(5, _))
        ));
        let receipt=redaction_result(json!({"data":{"id":"custom.valid","error":null,"base_url":null,"name":"https:/user:private)@example.invalid","items":["private",{"extension":"private","description":"Bearer private"}],"unknown":["private"],"rule_ids":["custom.valid","https:/private"]}}),false,false).unwrap();
        assert!(!receipt.to_string().contains("private"));
        assert_eq!(receipt["rule_ids"][0], "custom.valid");
        for field in ["error", "base_url"] {
            assert_eq!(receipt.get(field), Some(&Value::Null));
        }
    }
    #[test]
    fn redaction_accepts_segmented_unicode_ids_but_not_credentials_or_urls() {
        let value=redaction_result(json!({"data":{"id":"规则/組-一","rule_ids":["团队/密钥.2","custom.valid","example.invalid/private","//example.invalid/private","Set-Cookie/private","accessToken/private"],"name":"set-cookie private","description":"accessToken private","items":[{"tool_id":"工具/一"}]}}),false,false).unwrap();
        assert_eq!(value["id"], "规则/組-一");
        assert_eq!(value["rule_ids"][0], "团队/密钥.2");
        assert_eq!(value["items"][0]["tool_id"], "工具/一");
        assert!(!value.to_string().contains("private"));
        for malformed in [
            json!({"ok":true,"commit_state":"none"}),
            json!({"ok":true,"code":"FAILED","message":"private"}),
        ] {
            assert!(redaction_result(malformed, true, true).is_err())
        }
    }
    #[test]
    fn redaction_keeps_builtin_rule_ids_and_display_names() {
        for (id, name) in [
            ("anthropic-api-key", "Anthropic Api Key"),
            ("aws-access-token", "Aws Access Token"),
            ("generic-api-key", "Generic Api Key"),
            ("openai-api-key", "Openai Api Key"),
            ("org_access_token", "Org Access Token"),
            ("custom.0123456789ab4def8123456789abcdef", "Custom Rule"),
            (
                "aws-amazon-bedrock-api-key-long-lived",
                "Aws Amazon Bedrock Api Key Long Lived",
            ),
            ("heroku-api-key-v2", "Heroku Api Key V2"),
            ("onfido-live-api-token-eu", "Onfido Live Api Token Eu"),
        ] {
            let data = json!({"rules":[{"id":id,"name":name,"target":name}], "hits":[{"rule_id":id}],"rule_ids":[id]});
            let result = redaction_result(json!({"data":data}), false, false).unwrap();
            assert_eq!(result, data);
        }
    }

    #[test]
    fn redaction_preserves_every_bundled_rule_identity() {
        assert!(!rule_identity::IDS.is_empty());
        for &id in rule_identity::IDS.iter() {
            let name = rule_identity::display_name(id);
            let data = json!({
                "rules":[{"id":id,"name":name,"target":name,"components":[{"id":id}]}],
                "items":[{"hits":[{"rule_id":id}],"rule_ids":[id]}],
                "matches":[{"rule_id":id}],"rule_ids":[id]
            });
            let result = redaction_result(json!({"data":data}), false, false).unwrap();
            assert_eq!(result, data, "rule {id}");
        }
    }

    #[test]
    fn redaction_does_not_exempt_other_fields_or_guessed_qualifiers() {
        let data = json!({"tool_id":"twitter-bearer-token", "description":"Twitter Bearer Token",
            "rule_ids":["org_access_token_v2", "custom-api-key-long-lived"],
            "rules":[{"name":"Unknown Api Key V2", "target":"Unknown Api Token Eu"}]});
        let result = redaction_result(json!({"data":data}), false, false).unwrap();
        assert_eq!(
            result,
            json!({"tool_id":"[redacted]", "description":"[redacted]",
            "rule_ids":["[redacted]", "[redacted]"],
            "rules":[{"name":"[redacted]", "target":"[redacted]"}]})
        );
    }

    #[test]
    fn redaction_sensitive_suffixes_and_space_values() {
        for key in [
            "X-Auth-Token",
            "X-Set-Cookie",
            "X_accessToken",
            "proxy-Authorization",
            "prefix-api-key",
            "prefix-refresh_token",
        ] {
            let value = redaction_result(json!({"data":{
                "name": format!("{key} private"), "tool_id": format!("组织/{key}/private"),
                "description": format!("({key} private),"), "rule_ids":[format!("custom-{key}-private"),format!("custom-{key}=private")],
                "target": format!("{key}=private"), "reason": format!("{key}:private")
            }}),false,false).unwrap();
            assert!(!value.to_string().contains("private"));
        }
        let safe = json!({"name":"basic","error":null,"tool_id":"工具/一","rule_ids":["组织/X-Auth-Tokenizer","团队/Set-CookieJar","团队/accessTokenCount"]});
        assert_eq!(
            redaction_result(json!({"data":safe}), false, false).unwrap(),
            safe
        );
    }

    #[test]
    fn redaction_rule_fields_reject_injected_values_even_with_a_valid_id() {
        for injected in [
            "Heroku Api Key V2=private",
            "twitter-bearer-token=MARK",
            "twitter-bearer-token MARK",
            "Twitter Bearer Token MARK",
            "gitlab-runner-authentication-token-routable MARK",
            "mux-access-token-id.1 MARK",
            "Api Key:private",
            "https://example.invalid/private",
            "//example.invalid/private",
            "example.invalid/private",
            "X-Auth-Token private",
            "Set-Cookie private",
            "accessToken private",
            "custom-X-Auth-Token-private",
            "custom-api-key-private",
            "custom-accessToken-private",
            "custom-Set-Cookie-private",
            "Onfido Live Api Token Eu private",
            "Heroku Api Key V2 Private",
            "fixture-Abcd1234Efgh5678Ijkl9012",
            "fixture-sk-abcdefghijklmnop",
        ] {
            let data = json!({
                "id":"heroku-api-key-v2", "name":injected, "target":injected, "rule_ids":[injected],
                "rules":[{"id":injected,"name":injected,"target":injected}],
                "hits":[{"rule_id":injected}]
            });
            let result = redaction_result(json!({"data":data}), false, false).unwrap();
            for field in [
                &result["name"],
                &result["target"],
                &result["rule_ids"][0],
                &result["rules"][0]["id"],
                &result["rules"][0]["name"],
                &result["rules"][0]["target"],
                &result["hits"][0]["rule_id"],
            ] {
                assert_eq!(field, "[redacted]");
            }
        }
    }
    #[test]
    fn redaction_reuse_cursor_preserves_segmented_tool_only() {
        for tool in [
            "工具/一",
            "example.invalid/private",
            "//host/private",
            "https://host/private",
            "团队/accessToken/private",
            "工具/token=private",
            "工具/X-Auth-Token/private",
        ] {
            let cursor = json!([42, "interaction", "tool_result", tool, false]).to_string();
            let data =
                redaction_result(json!({"data":{"next_cursor":cursor}}), false, false).unwrap();
            if tool == "工具/一" {
                assert_eq!(data["next_cursor"], cursor);
            } else {
                assert_eq!(data["next_cursor"], "[redacted]");
            }
        }
    }

    fn assert_target_includes_encoded_model_query(api: &Api) {
        let (request, url) = api
            .admin_request(
                Method::GET,
                &["providers", "org/model", "a%?#"],
                [("model_id", "a&b")].into_iter(),
            )
            .unwrap();
        assert_eq!(request.build().unwrap().url(), &url);
        assert_eq!(url.path(), "/api/v1/providers/org%2Fmodel/a%25%3F%23");
        assert_eq!(
            request_target(&url, None),
            "/providers/org%2Fmodel/a%25%3F%23?model_id=a%26b"
        );
        assert_eq!(
            request_target(&url, Some("providers/{id}/{name}")),
            "/providers/{id}/{name}"
        );
    }

    #[test]
    fn read_only_delivery_failure_does_not_claim_commit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("result");
        let prepared = Destination::prepare(&path)?;
        std::fs::write(&path, b"other writer")?;
        let error = prepared
            .publish(&json!({"status":"pending"}), false)
            .unwrap_err();
        assert!(
            matches!(error, Error::Failed(message) if message.contains("--to-file") && !message.contains("committed"))
        );
        assert_eq!(std::fs::read(&path)?, b"other writer");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn secret_destination_never_clobbers_or_follows_links() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        assert!(destination(true, None, false).is_err());
        assert!(destination(true, None, true).unwrap().is_none());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("result");
        let prepared = Destination::prepare(&path)?;
        assert!(!path.exists());
        let failure = prepared.write(|file| {
            file.write_all(b"partial")?;
            Err(io::ErrorKind::WriteZero.into())
        });
        assert!(failure.is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        let competing = Destination::prepare(&path)?;
        Destination::prepare(&path)?
            .publish(&json!({"ok":true}), true)
            .unwrap();
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(Destination::prepare(&path).is_err());
        assert!(
            matches!(competing.publish(&json!(false), true),Err(Error::Management(6,message)) if message.contains("committed") && message.contains("Do not retry"))
        );
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        let link = dir.path().join("link");
        symlink(dir.path(), &link)?;
        assert!(Destination::prepare(&link).is_err());
        assert!(Destination::prepare(&link.join("new")).is_err());
        assert_eq!(std::fs::read(path)?, br#"{"ok":true}"#);
        Ok(())
    }
}
