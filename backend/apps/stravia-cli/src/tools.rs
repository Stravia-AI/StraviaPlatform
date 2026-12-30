//! 在线工具目录和项目级命令输出。
use crate::{
    Error, Result,
    api::Api,
    catalog::{Kind, Parameter},
    credentials::Credentials,
    print_json,
};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;

pub(super) mod files;

mod tasks;

const READ: &str = "StraviaRead";

/// 本次目录和调用共用的工具选择。作用域只来自命令行，不读取目录中的同名偏好。
pub(super) struct Preferences {
    enabled: BTreeMap<String, bool>,
    capabilities: Vec<String>,
    pub(super) scope: Option<String>,
    pub(super) timeout_hint_secs: Option<u64>,
}

impl Preferences {
    /// 本地偏好按名称保留；只有受支持且已校验的能力标识可发给实例。
    pub(super) fn new(
        enabled: BTreeMap<String, bool>,
        capabilities: Vec<String>,
        scope: Option<String>,
    ) -> Self {
        Self {
            enabled,
            capabilities,
            scope,
            timeout_hint_secs: None,
        }
    }

    pub(super) fn disabled_capabilities(&self) -> impl Iterator<Item = &str> {
        self.capabilities
            .iter()
            .map(String::as_str)
            .filter(|name| !self.enabled(name))
    }

    pub(super) fn enabled(&self, name: &str) -> bool {
        self.enabled.get(name).copied().unwrap_or(true)
    }

    /// 等待需要能调用读取工具，也需要允许查询后台任务。
    pub(super) fn task_queries_enabled(&self) -> bool {
        self.enabled(READ) && self.enabled("tasks")
    }

    fn require(&self, name: &str) -> Result<()> {
        if !self.enabled(name) {
            return Err(Error::ToolDisabled);
        }
        Ok(())
    }
}

/// 发现只允许 GET；只有显式调用才会构造参数与本机文件流。
pub(super) enum Command<'a> {
    List,
    Describe(&'a str),
    Call {
        name: &'a str,
        arguments: Value,
        files: Vec<files::Input>,
        output: Option<PathBuf>,
        result_field: Option<&'a str>,
        wait: tasks::Wait,
    },
}

/// 拒绝混用通用 JSON 与快捷映射，防止文件槽、参数类型和字段写入互相覆盖。
pub(super) fn valid(
    args: &[Parameter],
    tool: Option<&str>,
    named: bool,
    fixed: &BTreeMap<String, String>,
) -> bool {
    use crate::catalog::segment;
    // 固定字段只允许短标识或实例内资源根；不能指定 URL、私有引用、本地路径或文件槽。
    if fixed.len() > 16
        || fixed.iter().any(|(key, value)| {
            !segment(key)
                || !(segment(value)
                    || value
                        .strip_prefix("stravia://")
                        .is_some_and(|s| segment(s.trim_end_matches('/')) && s.len() <= 128))
        })
    {
        return false;
    }
    if let Some(name) = tool {
        if name.is_empty()
            || name.len() > 256
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
            || matches!(name, "." | "..")
        {
            return false;
        }
        let mut fields = fixed.keys().map(String::as_str).collect::<Vec<_>>();
        for arg in args {
            match arg.kind {
                Kind::File | Kind::Range | Kind::Output | Kind::Wait => (),
                Kind::Positional
                | Kind::Option
                | Kind::Task
                | Kind::Stdin
                | Kind::Flag
                | Kind::Attachments
                | Kind::Strings => {
                    let field = arg.field.as_deref().unwrap_or(&arg.name);
                    if fields.iter().any(|other: &&str| {
                        field == *other
                            || field.starts_with(&format!("{other}."))
                            || other.starts_with(&format!("{field}."))
                    }) {
                        return false;
                    }
                    fields.push(field);
                }
                _ => return false,
            }
        }
        true
    } else {
        fixed.is_empty()
            && named
            && args.iter().any(|a| a.kind == Kind::Json)
            && args.iter().all(|a| {
                matches!(a.kind, Kind::Files | Kind::Output | Kind::Wait | Kind::Json)
                    || a.name == "name"
            })
    }
}

fn set(arguments: &mut Value, field: &str, value: Value) -> Result<()> {
    let mut target = arguments;
    for key in field.split('.') {
        if !target.is_object() && !target.is_null() {
            return Err(crate::catalog::INVALID);
        }
        target = &mut target[key];
    }
    if !target.is_null() {
        return Err(Error::Usage("Conflicting tool arguments."));
    }
    *target = value;
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Tool {
    name: String,
    description: Option<String>,
    input_schema: Value,
    output_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_hint_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_mode: Option<String>,
}

impl Tool {
    fn write_summary(&self, out: &mut dyn Write) -> io::Result<()> {
        write!(out, "{}", self.name.escape_debug())?;
        if let Some(description) = &self.description {
            write!(out, ": {}", description.escape_debug())?;
        }
        writeln!(out)
    }
}

#[derive(Deserialize, Serialize)]
struct Listing {
    project_id: String,
    tools: Vec<Tool>,
}

#[derive(Deserialize, Serialize)]
struct Description {
    project_id: String,
    tool: Tool,
}

#[derive(Deserialize, Serialize)]
struct CallResult {
    project_id: String,
    name: String,
    is_error: bool,
    structured_content: Value,
    content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<files::Artifact>,
}

#[derive(Serialize)]
struct Output<'a, T> {
    instance: &'a str,
    #[serde(flatten)]
    response: T,
}

const INVALID: Error = Error::Failed("Tool response does not match the request.");

impl<'a> Command<'a> {
    /// 只从命令行取本地路径，远端字段名仅用于 JSON 映射，不用作路径或默认值。
    pub(super) fn call(
        tool: Option<&'a str>,
        params: &'a [Parameter],
        matches: &'a ArgMatches,
        fixed: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let name = match tool {
            Some(name) => name,
            None => matches
                .get_one::<String>("name")
                .ok_or(crate::catalog::INVALID)?,
        };
        let mut files = Vec::new();
        let mut output = None;
        let mut wait = tasks::Wait::default();
        let mut arguments = serde_json::json!(fixed);
        let mut result_field = None;
        let mut suffix = String::new();
        let mut file_field = None;
        for param in params {
            let key = param.name.as_str();
            let field = param.field.as_deref().unwrap_or(key);
            match param.kind {
                Kind::Wait => wait.seconds = matches.get_one::<u32>(key).copied(),
                Kind::Output => {
                    if let Some(path) = matches.get_one::<PathBuf>(key) {
                        output = Some(path.clone());
                        result_field = param.field.as_deref();
                    }
                }
                Kind::Strings => {
                    if let Some(values) = matches.get_many::<String>(key) {
                        set(
                            &mut arguments,
                            field,
                            Value::Array(values.map(|v| Value::String(v.clone())).collect()),
                        )?;
                    }
                }
                Kind::Attachments => {
                    let mut slots = Vec::new();
                    for (index, path) in matches
                        .get_many::<PathBuf>(key)
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        if index >= 16 {
                            return Err(Error::Usage("Attach at most 16 files."));
                        }
                        let mut pointer = format!("/{}/{index}", field.replace('.', "/"));
                        let mut slot = Value::Null;
                        if let Some(member) = &param.member {
                            pointer.push('/');
                            pointer.push_str(member);
                            slot[member] = Value::Null;
                        }
                        slots.push(slot);
                        files.push(files::Input {
                            pointer,
                            path: path.clone(),
                            suffix: String::new(),
                        });
                    }
                    set(&mut arguments, field, Value::Array(slots))?;
                }
                Kind::Files => files.extend(
                    matches
                        .get_many::<files::Input>(key)
                        .into_iter()
                        .flatten()
                        .cloned(),
                ),
                Kind::File => {
                    if let Some(path) = matches.get_one::<PathBuf>(key) {
                        file_field = Some((field, path.clone()));
                    }
                }
                Kind::Range => {
                    if let Some(range) = matches.get_one::<String>(key) {
                        if !range
                            .bytes()
                            .all(|b| b.is_ascii_digit() || b",-+".contains(&b))
                        {
                            return Err(Error::Usage("--range requires line numbers, e.g. 1-50."));
                        }
                        suffix = format!(":{range}");
                    }
                }
                Kind::Flag => {
                    if matches.get_flag(key) {
                        set(&mut arguments, field, Value::Bool(true))?;
                    }
                }
                Kind::Positional | Kind::Option | Kind::Task | Kind::Stdin if tool.is_some() => {
                    if let Some(value) = matches.get_one::<String>(key) {
                        if param.kind == Kind::Task && !tasks::is_reference(value) {
                            return Err(Error::Usage(
                                "Expected a stravia://tool-executions/<id> path.",
                            ));
                        }
                        if param.kind == Kind::Stdin && value == "-" {
                            set(&mut arguments, field, Value::Null)?;
                            files.push(files::Input {
                                pointer: format!("/{}", field.replace('.', "/")),
                                path: "-".into(),
                                suffix: String::new(),
                            });
                        } else {
                            set(&mut arguments, field, Value::from(value.as_str()))?;
                        }
                    }
                }
                _ => (),
            }
        }
        if tool.is_none() {
            arguments = files::arguments(
                matches
                    .get_one::<String>("args")
                    .ok_or(crate::catalog::INVALID)?
                    .clone(),
                &files,
            )?;
        }
        if let Some((field, path)) = file_field {
            set(&mut arguments, field, Value::Null)?;
            files.push(files::Input {
                pointer: format!("/{}", field.replace('.', "/")),
                path,
                suffix: String::new(),
            });
        }
        if !suffix.is_empty() {
            if output.is_some() {
                return Err(Error::Usage("Cannot combine --range and --output."));
            }
            if let Some(file) = files.iter_mut().find(|file| file.pointer == "/path") {
                file.suffix = suffix;
            } else if let Value::String(path) = &mut arguments["path"] {
                path.push_str(&suffix);
            } else {
                return Err(Error::Usage("--range requires a path or file."));
            }
        }
        Ok(Self::Call {
            name,
            arguments,
            files,
            output,
            result_field,
            wait,
        })
    }

    /// 仅在已选定的项目执行命令；验证响应目标后才写入标准输出。
    pub(super) async fn run(
        self,
        api: &Api,
        credentials: &Credentials,
        user: &str,
        project: &str,
        preferences: Preferences,
        json: bool,
    ) -> Result<()> {
        let web_fetch = preferences.enabled("web_fetch");
        let token = &credentials.access_token;
        let instance = &credentials.instance;
        let (name, mut arguments, files, destination, result_field, wait) = match self {
            Self::List => {
                let mut response: Listing =
                    api.tools(token, project, None, None, &preferences).await?;
                response
                    .tools
                    .retain(|tool| preferences.enabled(&tool.name));
                if response.project_id != project {
                    return Err(INVALID);
                }
                return output(instance, project, json, response, |out, listing| {
                    for tool in &listing.tools {
                        tool.write_summary(out)?;
                    }
                    Ok(())
                });
            }
            Self::Describe(name) => {
                preferences.require(name)?;
                let response: Description = api
                    .tools(token, project, Some(name), None, &preferences)
                    .await?;
                if response.project_id != project || response.tool.name != name {
                    return Err(INVALID);
                }
                return output(instance, project, json, response, |out, info| {
                    let tool = &info.tool;
                    tool.write_summary(out)?;
                    writeln!(
                        out,
                        "Input: {:#}\nOutput: {:#}",
                        tool.input_schema, tool.output_schema
                    )
                });
            }
            Self::Call {
                name,
                arguments,
                files,
                output,
                result_field,
                wait,
            } => (name, arguments, files, output, result_field, wait),
        };
        preferences.require(name)?;
        // 本地即可拒绝外部 URL；不透明的快照引用只有实例能按其来源判断。
        if name == READ
            && !web_fetch
            && arguments["path"]
                .as_str()
                .is_some_and(|path| !path.starts_with("stravia://"))
        {
            return Err(Error::ToolDisabled);
        }
        if result_field.is_some() {
            preferences.require(READ)?;
        }
        if destination.is_some() && result_field.is_none() {
            // 只有显式取件可消费下载授权，其他工具返回同名字段也不访问。
            let reference = arguments["path"]
                .as_str()
                .filter(|path| {
                    name == READ && files.is_empty() && path.starts_with("stravia://artifacts/")
                })
                .ok_or(Error::Usage(
                    "--output requires a StraviaRead artifact reference.",
                ))?;
            if !reference.ends_with(":download") {
                arguments["path"] = Value::String(format!("{reference}:download"));
            }
        }
        // 只检查字段形态。路径语法、选择器及可用能力由实例的实时契约判断。
        if name == READ
            && (!(arguments["path"].is_string()
                || files.iter().any(|file| file.pointer == "/path"))
                || arguments
                    .get("body")
                    .is_some_and(|body| !body.is_object() && !body.is_null()))
        {
            return Err(Error::Usage(
                "StraviaRead requires a path or a file at /path, and an optional object body.",
            ));
        }
        let download = name == READ
            && arguments["path"].as_str().is_some_and(|path| {
                path.starts_with("stravia://artifacts/") && path.ends_with(":download")
            });
        let session = tasks::Session {
            api,
            credentials,
            user,
            project,
            preferences: &preferences,
        };
        // 从首次提交到交接后查询沿用同一订阅，避免交付引用后复验身份时丢失 Ctrl+C。
        let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
        let response = wait
            .call(
                &session,
                name,
                files::Call { arguments, files },
                &mut interrupt,
            )
            .await?;
        if response.is_error {
            if download {
                return Err(Error::Failed(
                    "Artifact download unavailable. Check the reference and project.",
                ));
            }
            let error = &response.structured_content["error"];
            let code = error["code"].as_str().unwrap_or("tool_failed");
            let message = error["message"]
                .as_str()
                .unwrap_or("Tool execution failed.");
            return Err(Error::ToolFailed(format!(
                "{}: {}",
                code.escape_debug(),
                message.escape_debug()
            )));
        }
        if let (Some(field), Some(path)) = (result_field, destination.as_deref()) {
            let data = &response.structured_content;
            if let Some(reference) = data["path"].as_str().filter(|p| tasks::is_reference(p))
                && matches!(data["status"].as_str(), Some("running" | "pending"))
            {
                return Err(Error::ToolFailed(format!(
                    "Task received. Query it before saving the artifact: {}",
                    reference.escape_debug()
                )));
            }
            let data = if data["status"] == "completed" {
                &data["result"]
            } else {
                data
            };
            let reference = field
                .split('.')
                .try_fold(data, |v, k| v.get(k))
                .and_then(Value::as_str)
                .filter(|p| {
                    p.starts_with("stravia://artifacts/") && !p.chars().any(char::is_control)
                })
                .ok_or(Error::Failed(
                    "No completed artifact to save. Check the result or use --wait.",
                ))?;
            // 只获取已交付引用。取件或保存失败仍保留可重用的引用，不重发原操作。
            let delivery = async {
                let delivery = session.retrieve(reference, None, &mut interrupt).await?;
                if delivery.is_error {
                    return Err(Error::Failed("Artifact download unavailable."));
                }
                save_artifact(
                    api,
                    instance,
                    project,
                    &delivery.structured_content,
                    path,
                    json,
                )
                .await
            }
            .await;
            if delivery.is_err() {
                eprintln!("Artifact received: {}", reference.escape_debug());
            }
            return delivery;
        }
        if download {
            if let Some(path) = destination {
                return save_artifact(
                    api,
                    instance,
                    project,
                    &response.structured_content,
                    &path,
                    json,
                )
                .await;
            }
            files::Grant::parse(&response.structured_content)?;
        }
        output(instance, project, json, response, write_result)
    }
}

async fn save_artifact(
    api: &Api,
    instance: &str,
    project: &str,
    data: &Value,
    path: &std::path::Path,
    json: bool,
) -> Result<()> {
    let saved = files::Grant::parse(data)?.save(api, project, path).await?;
    output(instance, project, json, saved, |out, result| {
        writeln!(
            out,
            "Saved {} bytes to {}",
            result.size,
            result.output.escape_debug()
        )
    })
}

fn write_result(out: &mut dyn Write, result: &CallResult) -> io::Result<()> {
    let data = &result.structured_content;
    for file in &result.files {
        writeln!(out, "File: {}", file.path.escape_debug())?;
    }
    let Some(data) = tasks::write_status(out, data)? else {
        return Ok(());
    };
    if result.name == READ
        && let Some(content) = data["content"].as_str()
    {
        for key in ["source_url", "read_path", "next_path"] {
            if let Some(path) = data[key].as_str() {
                writeln!(out, "{key}: {}", path.escape_debug())?;
            }
        }
        if data["source_truncated"] == true {
            writeln!(out, "Source truncated.")?;
        }
        if let Some(limitations) = data["limitations"].as_array() {
            for item in limitations.iter().filter_map(Value::as_str) {
                writeln!(out, "Limitation: {}", item.escape_debug())?;
            }
        }
        // 网页内容可能包含终端控制序列；保留换行和缩进，不允许重写终端。
        let mut start = 0;
        for (i, ch) in content.char_indices() {
            if ch.is_control() && !matches!(ch, '\n' | '\t') {
                write!(out, "{}{}", &content[start..i], ch.escape_debug())?;
                start = i + ch.len_utf8();
            }
        }
        write!(out, "{}", &content[start..])?;
        if !content.ends_with('\n') {
            writeln!(out)?;
        }
        Ok(())
    } else if data.is_null() {
        serde_json::to_writer_pretty(&mut *out, &result.content)?;
        writeln!(out)
    } else {
        writeln!(out, "{data:#}")
    }
}

fn output<T: Serialize>(
    instance: &str,
    project: &str,
    json: bool,
    response: T,
    text: impl FnOnce(&mut dyn Write, &T) -> io::Result<()>,
) -> Result<()> {
    if crate::output::quiet() {
        return Ok(());
    }
    if json {
        return print_json(&Output { instance, response });
    }
    let mut out = io::stdout().lock();
    if crate::output::no_headers() {
        return text(&mut out, &response)
            .map_err(|_| Error::Failed("Cannot write command output."));
    }
    writeln!(
        out,
        "Instance: {}\nProject: {}",
        instance.escape_debug(),
        project.escape_debug()
    )
    .and_then(|()| text(&mut out, &response))
    .map_err(|_| Error::Failed("Cannot write command output."))
}
