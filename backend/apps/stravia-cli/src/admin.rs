//! 只解释 CLI 管理前缀内的相对路由模板。显式目标、确认与脱敏不由目录控制。
use crate::catalog::{INVALID, Kind, Parameter, segment};
use crate::{
    Error, Result, api::Api, credentials::Credentials, print_json, project::DirectoryConfig,
};
use clap::{Arg, ArgAction, ArgMatches, Command};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Global,
    CurrentUser,
    Project,
    Query,
    Report,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
enum Verb {
    Get,
    Post,
    Put,
    Delete,
}

/// 方法决定是否确认；项目范围决定是否选项目及其传递位置。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    method: Verb,
    route: String,
    scope: Scope,
}

impl Operation {
    pub(super) fn report(&self) -> bool {
        self.scope == Scope::Report
    }

    pub(super) fn project(&self, global: bool) -> Result<bool> {
        if global && !self.report() {
            return Err(Error::Usage("This command does not accept --global."));
        }
        Ok(!matches!(self.scope, Scope::Global | Scope::CurrentUser) && !global)
    }

    // v1 的用户单例属于 user-<组> 命名空间；项目设置只允许选定项目和显式子项。
    // 其他资源的 ID 必须紧随集合名，不能把固定 ID 藏在另一个占位符之前。
    fn valid_write_target(&self, parts: &[&str]) -> bool {
        if self.scope == Scope::Project {
            return self.method == Verb::Put
                && match parts {
                    ["projects", "{id}", setting] => segment(setting),
                    ["projects", "{id}", group, item] => {
                        segment(group) && placeholder(item).is_some_and(|name| name != "id")
                    }
                    _ => false,
                };
        }
        let parts = parts.strip_prefix(&["global"]).unwrap_or(parts);
        match parts {
            [resource] => {
                segment(resource)
                    && (self.method == Verb::Post
                        || self.scope == Scope::Global && self.method == Verb::Put)
            }
            [collection, "{id}", suffix @ ..] => {
                segment(collection) && suffix.iter().all(|s| segment(s))
            }
            [group, field, action @ ..]
                if matches!(self.scope, Scope::Global | Scope::CurrentUser)
                    && group.strip_prefix("user-").is_some_and(segment)
                    && segment(field) =>
            {
                matches!((&self.method, action), (Verb::Put, []) | (Verb::Post, [_]))
                    && action.iter().all(|s| segment(s))
            }
            _ => false,
        }
    }

    pub(super) fn valid(&self, args: &[Parameter]) -> bool {
        let parts = self.route.split('/').collect::<Vec<_>>();
        let write = self.method != Verb::Get;
        if parts.len() > 12
            || self.route.len() > 512
            || (write && self.report())
            || (self.scope == Scope::CurrentUser && !self.route.starts_with("user-"))
            || (self.scope == Scope::Project && !parts.starts_with(&["projects", "{id}"]))
            || (write && !self.valid_write_target(&parts))
            || (self.route.starts_with("global/") && self.scope != Scope::Global)
        {
            return false;
        }
        for part in parts {
            if segment(part) || (part == "{id}" && self.scope == Scope::Project) {
                continue;
            }
            let Some(key) = placeholder(part) else {
                return false;
            };
            if !args.iter().any(|arg| {
                arg.name == key
                    && arg.kind == Kind::Positional
                    && (arg.required || (!arg.choices.is_empty() && !write))
                    && (key != "id" || arg.choices.is_empty())
            }) {
                return false;
            }
        }
        args.iter().all(|arg| match arg.kind {
            Kind::Positional => {
                !write
                    || self
                        .route
                        .split('/')
                        .any(|p| placeholder(p) == Some(arg.name.as_str()))
            }
            Kind::Option => !write || (arg.required && arg.field.is_some()),
            Kind::Switch | Kind::Input => matches!(self.method, Verb::Post | Verb::Put),
            Kind::ShowKey => {
                self.method == Verb::Post && self.route == "api-keys" && self.scope == Scope::Query
            }
            _ => false,
        })
    }

    pub(super) fn decorate(&self, command: Command) -> Command {
        if self.method == Verb::Get {
            return command;
        }
        command.arg(
            Arg::new("yes")
                .long("yes")
                .action(ArgAction::SetTrue)
                .help("Confirm this change without prompting."),
        )
    }
}

#[test]
fn current_user_quota_never_selects_a_project() {
    for (method, route) in [
        ("GET", "user-quota/rpm"),
        ("PUT", "user-quota/spend"),
        ("POST", "user-quota/spend/reset"),
    ] {
        let op: Operation = serde_json::from_value(
            serde_json::json!({"scope":"current_user","route":route,"method":method}),
        )
        .unwrap();
        assert!(op.valid(&[]));
        assert!(!op.project(false).unwrap());
        assert!(op.project(true).is_err());
    }
}

fn placeholder(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
}

struct Input {
    input: PathBuf,
    yes: bool,
}

impl Input {
    /// 有界读取非空对象；不回显解析错误、路径或原文。stdin 不能兼作确认输入。
    pub(crate) fn read(&self) -> Result<Value> {
        let failed = |_| Error::Failed("Cannot read management input.");
        let mut bytes = Vec::new();
        const MAX: u64 = 2 * 1024 * 1024;
        if self.input.as_os_str() == "-" {
            if !self.yes {
                return Err(Error::Usage("--input - requires --yes."));
            }
            io::stdin().lock().take(MAX + 1).read_to_end(&mut bytes)
        } else {
            crate::open_regular_file(&self.input)
                .map_err(failed)?
                .0
                .take(MAX + 1)
                .read_to_end(&mut bytes)
        }
        .map_err(failed)?;
        if bytes.len() as u64 > MAX {
            return Err(Error::Usage("Management input exceeds 2 MiB."));
        }
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
            .ok_or(Error::Usage("Expected a non-empty JSON object in --input."))
    }
}

/// 一个管理命令只解析一次目标。全局命令不解析目录配置或登录默认项目。
pub(crate) struct Admin<'a> {
    api: &'a Api,
    credentials: &'a Credentials,
    json: bool,
    project: Option<String>,
    current_user: bool,
    show_new_key: bool,
}

impl<'a> Admin<'a> {
    /// 用已登录实例构造全局上下文。调用方需拒绝额外的 --project。
    pub(crate) fn global(api: &'a Api, credentials: &'a Credentials, json: bool) -> Self {
        Self {
            api,
            credentials,
            json,
            project: None,
            current_user: false,
            show_new_key: false,
        }
    }

    /// 按显式、目录、登录默认的顺序选择当前可读项目；不可用时直接失败。
    pub(crate) fn project(
        api: &'a Api,
        credentials: &'a Credentials,
        me: &crate::Identity,
        json: bool,
        explicit: Option<&str>,
    ) -> Result<Self> {
        let config = DirectoryConfig::nearest()?;
        let (project, _) = config.select(me, explicit)?;
        Ok(Self {
            project: Some(project.id.clone()),
            ..Self::global(api, credentials, json)
        })
    }

    /// 路径型项目资源取此 ID；其他项目资源自动附带 project_id 查询条件。
    pub(crate) fn project_id(&self) -> Result<&str> {
        self.project
            .as_deref()
            .ok_or(Error::Usage("Select a project first."))
    }

    /// 只用显式位置参数或当前已授权项目填充目标；查询和变更正文互斥。
    pub(super) async fn execute(
        mut self,
        op: &Operation,
        args: &[Parameter],
        matches: &ArgMatches,
        global: bool,
    ) -> Result<()> {
        let method = match op.method {
            Verb::Get => Method::GET,
            Verb::Post => Method::POST,
            Verb::Put => Method::PUT,
            Verb::Delete => Method::DELETE,
        };
        let yes = method != Method::GET && matches.get_flag("yes");
        self.current_user = op.scope == Scope::CurrentUser;
        self.show_new_key =
            args.iter().any(|p| p.kind == Kind::ShowKey) && matches.get_flag("show-key");
        let mut path = Vec::new();
        if global {
            path.push("global");
        }
        for part in op.route.split('/') {
            if part == "{id}" && op.scope == Scope::Project {
                path.push(self.project_id()?);
            } else if let Some(key) = placeholder(part) {
                let param = args.iter().find(|p| p.name == key).ok_or(INVALID)?;
                let value = matches
                    .get_one::<String>(key)
                    .or_else(|| param.choices.first())
                    .ok_or(INVALID)?;
                if !global && param.global_only.contains(value) {
                    return Err(Error::Usage("This view requires --global."));
                }
                if param.choices.is_empty() {
                    path.push(value);
                } else {
                    path.extend(value.split('/'));
                }
            } else {
                path.push(part);
            }
        }
        let mut body = None;
        if let Some(param) = args.iter().find(|a| a.kind == Kind::Input) {
            let input = Input {
                input: matches.get_one::<PathBuf>("input").ok_or(INVALID)?.clone(),
                yes,
            };
            let value = input.read()?;
            if param.exclude.iter().any(|k| value.get(k).is_some())
                || param.only.as_ref().is_some_and(|k| {
                    !value[k].is_string() || value.as_object().is_none_or(|obj| obj.len() != 1)
                })
            {
                return Err(Error::Usage(
                    "Unexpected management fields. Check the command help.",
                ));
            }
            body = Some(value);
        }
        let mut query = Vec::new();
        for arg in args {
            let name = arg.name.as_str();
            match arg.kind {
                Kind::Switch | Kind::Option if method != Method::GET => {
                    let field = arg.field.as_deref().ok_or(INVALID)?;
                    let value = if arg.kind == Kind::Switch {
                        &arg.choices[usize::from(matches.get_flag(name))]
                    } else {
                        matches.get_one::<String>(name).ok_or(INVALID)?
                    };
                    let object = body.get_or_insert_with(|| serde_json::json!({}));
                    if object.get(field).is_some() {
                        return Err(Error::Usage("Do not duplicate command options in --input."));
                    }
                    object[field] = Value::from(value.as_str());
                }
                Kind::Positional | Kind::Option if method == Method::GET => {
                    if !op.route.split('/').any(|p| placeholder(p) == Some(name))
                        && let Some(value) = matches.get_one::<String>(name)
                    {
                        query.push((arg.field.as_deref().unwrap_or(name), value.as_str()));
                    }
                }
                _ => (),
            }
        }
        self.request(method, &path, &query, body, yes).await
    }

    async fn request(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        mut body: Option<Value>,
        yes: bool,
    ) -> Result<()> {
        if query
            .iter()
            .any(|(k, _)| matches!(*k, "project" | "project_id" | "project_ids"))
        {
            return Err(Error::Usage("Use --project to select a project."));
        }
        let scope = match (self.project.as_deref(), path) {
            (Some(id), ["projects", target, ..]) if id == *target => None,
            (Some(_), ["projects", ..]) => return Err(Error::ProjectDenied),
            (Some(id), _) => Some(("project_id", id)),
            (None, _) => None,
        };
        let mut request =
            self.api
                .admin_request(method.clone(), path, query.iter().copied().chain(scope))?;
        if let Some(value) = &mut body {
            let bytes =
                serde_json::to_vec(value).map_err(|_| Error::Usage("Invalid JSON input."))?;
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes);
            redact(value);
        }
        let writing = method != Method::GET;
        request = if writing {
            self.confirm(&method, path, body.as_ref(), yes)?;
            request.bearer_auth(self.credentials.confirmed_token(self.api, !yes).await?)
        } else {
            request.bearer_auth(&self.credentials.access_token)
        };
        // 断线、服务异常或成功响应损坏时，写入可能已经提交。不能重发或回显错误正文。
        let unknown = || {
            if writing {
                Error::Failed("Change outcome unknown. Check the resource before retrying.")
            } else {
                Error::Failed("Could not read the resource from the Stravia instance.")
            }
        };
        let response = request.send().await.map_err(|_| unknown())?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err(Error::LoginRequired),
            StatusCode::FORBIDDEN => return Err(Error::Denied),
            StatusCode::NOT_FOUND => {
                return Err(Error::Failed("Resource not found in this scope."));
            }
            StatusCode::CONFLICT => {
                return Err(Error::Failed("Resource conflict. Check the current state."));
            }
            status if status.is_client_error() => {
                return Err(Error::Failed(
                    "Instance rejected the management request. Check the input.",
                ));
            }
            status if status.is_success() => (),
            _ => return Err(unknown()),
        }
        let mut result: Value = Api::decode(response).await.map_err(|_| unknown())?;
        let fields = result.as_object_mut().ok_or_else(unknown)?;
        if fields.contains_key("error") {
            return Err(unknown());
        }
        let mut data = match fields.remove("data") {
            Some(data) if data.is_object() || data.is_array() => data,
            None if path == ["status"] && fields.contains_key("status") => result,
            None if method == Method::DELETE && fields.get("ok") == Some(&Value::Bool(true)) => {
                serde_json::json!({"ok": true})
            }
            _ => return Err(unknown()),
        };
        // 只有项目内创建密钥可显式取回刚生成的值，普通输出直接省略该字段。
        let created_key = if method == Method::POST && path == ["api-keys"] {
            data.as_object_mut().and_then(|fields| fields.remove("key"))
        } else {
            None
        };
        redact(&mut data);
        if self.show_new_key {
            data["key"] = created_key.filter(Value::is_string).ok_or_else(unknown)?;
        }
        let instance = &self.credentials.instance;
        if self.json {
            #[derive(serde::Serialize)]
            struct Output<'b> {
                instance: &'b str,
                project_id: Option<&'b str>,
                data: Value,
            }
            return print_json(&Output {
                instance,
                project_id: self.project.as_deref(),
                data,
            });
        }
        writeln!(
            io::stdout(),
            "Instance: {}\nScope: {}\n{data:#}",
            instance.escape_debug(),
            self.scope().escape_debug()
        )
        .map_err(|_| Error::Failed("Cannot write command output."))
    }

    fn scope(&self) -> &str {
        self.project.as_deref().unwrap_or(if self.current_user {
            "current_user"
        } else {
            "global"
        })
    }

    fn confirm(
        &self,
        method: &Method,
        path: &[&str],
        change: Option<&Value>,
        yes: bool,
    ) -> Result<()> {
        let failed = |_| Error::Failed("Cannot display management change.");
        let mut err = io::stderr().lock();
        writeln!(
            err,
            "Instance: {}\nScope: {}\nChange: {method} /{}",
            self.credentials.instance.escape_debug(),
            self.scope().escape_debug(),
            path.join("/").escape_debug()
        )
        .map_err(failed)?;
        if let Some(value) = change {
            writeln!(err, "{value}").map_err(failed)?;
        }
        if self.show_new_key {
            writeln!(err, "Warning: the new API key will be written to stdout.").map_err(failed)?;
        }
        if yes {
            return Ok(());
        }
        if !io::stdin().is_terminal() {
            return Err(Error::Failed(
                "Confirmation required. Pass --yes to apply this change.",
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
}

// 上游凭据和厂商扩展可包含任意字段名，整个对象都不应出现在确认摘要或输出。
fn redact(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::Object(fields) => {
            for (name, value) in fields {
                match name.to_ascii_lowercase().as_str() {
                    "key"
                    | "api_key"
                    | "api-key"
                    | "token"
                    | "access_token"
                    | "refresh_token"
                    | "password"
                    | "secret"
                    | "client_secret"
                    | "credential"
                    | "credentials"
                    | "authorization"
                    | "headers"
                    | "cookie"
                    | "vendor_options"
                    | "base_url"
                    | "proxy_url"
                    | "adapter_credentials"
                    | "base_url_override"
                    | "models_source" => *value = Value::String("[redacted]".into()),
                    _ => redact(value),
                }
            }
        }
        _ => (),
    }
}
