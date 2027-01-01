//! 只解释版本化的纯数据目录。引导、全局参数、确认和本机 I/O 不接受远端重定义。
use crate::{
    Error, Identity, Options, Result, admin, api::Api, credentials::Credentials, print_json,
    project::DirectoryConfig, tools,
};
use clap::{
    Arg, ArgAction, Args, Command, FromArgMatches,
    error::{ContextKind, ContextValue, ErrorKind},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
};
use stravia_api_contract::cli_schema as schema;

pub(super) const INVALID: Error =
    Error::Failed("Invalid or unsupported command catalog. Check the instance and CLI versions.");

fn options(args: &[OsString]) -> impl Iterator<Item = &OsString> {
    args.iter().skip(1).take_while(|s| *s != "--")
}

fn bootstrap_flag(word: &str) -> bool {
    matches!(
        word,
        "--text" | "--json" | "--read-only" | "--global" | "--quiet" | "--no-headers"
    )
}

fn global_arg() -> Arg {
    Arg::new("global")
        .long("global")
        .global(true)
        .action(ArgAction::SetTrue)
        .help("Use instance-wide settings or query all projects for reports.")
}

fn command_words(args: &[OsString]) -> impl Iterator<Item = &str> {
    let mut words = options(args).filter_map(|arg| arg.to_str());
    std::iter::from_fn(move || {
        loop {
            match words.next()? {
                arg if bootstrap_flag(arg) => (),
                "--project" | "--scope" | "--profile" | "--fields" | "--timeout" => {
                    words.next()?;
                }
                arg if arg.starts_with("--") && arg.contains('=') => (),
                arg => return Some(arg),
            }
        }
    })
}

/// 只识别本地命令前缀。业务命令及其所有选项随后由同一份目录一次解析。
pub(super) fn business_root(args: &[OsString]) -> Option<&str> {
    let mut words = command_words(args);
    let mut next = || words.next();
    let mut root = next()?;
    if root == "help" {
        root = next()?;
    }
    match root {
        "auth" | "init" | "login" | "logout" | "status" | "describe" | "commands" | "skills"
        | "help" => None,
        "project" if next() == Some("bind") => None,
        arg if arg.starts_with('-') => None,
        _ => Some(root),
    }
}

#[derive(Deserialize)]
struct Catalog {
    version: u32,
    project_id: Option<String>,
    commands: Vec<Entry>,
}

/// 命令路径按空格分级，不是 URL，也不参与请求拼接。
#[derive(Deserialize)]
pub(super) struct Entry {
    path: String,
    about: String,
    action: Action,
    timeout_hint_secs: Option<u64>,
    #[serde(default)]
    pub args: Vec<Parameter>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    #[serde(skip)]
    Admin(admin::Operation),
    List,
    Describe,
    Call {
        tool: Option<String>,
        #[serde(default)]
        tool_timeouts: BTreeMap<String, u64>,
        #[serde(default)]
        fixed: BTreeMap<String, String>,
    },
}

/// 位置参数、普通选项与本地受保护输入分开建模，不能把普通字符串改作文件来源。
#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Positional,
    Option,
    Flag,
    Input,
    File,
    Files,
    Attachments,
    Strings,
    Output,
    Wait,
    Json,
    Range,
    Task,
    Stdin,
}

#[derive(Deserialize)]
pub(super) struct Parameter {
    pub name: String,
    pub kind: Kind,
    pub help: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub choices: Vec<String>,
    pub field: Option<String>,
    pub member: Option<String>,
    pub requires: Option<String>,
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(super) fn segment(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 16384
        && !value.chars().any(|ch| ch.is_control() && ch != '\n')
}

impl Parameter {
    pub(super) fn management(field: &str, kind: Kind, required: bool) -> Self {
        Self {
            name: field.replace('_', "-"),
            kind,
            required,
            field: Some(field.to_owned()),
            help: if kind == Kind::Input {
                "JSON file or - for stdin.".into()
            } else {
                field.to_owned()
            },
            choices: vec![],
            member: None,
            requires: None,
        }
    }
    fn positional(&self) -> bool {
        matches!(self.kind, Kind::Positional | Kind::Stdin | Kind::Task)
    }

    fn valid(&self, args: &[Self]) -> bool {
        use Kind::*;
        let name = self.name.as_str();
        if !identifier(name)
            || !text(&self.help)
            || matches!(
                name,
                "yes"
                    | "dry-run"
                    | "idempotency-key"
                    | "read-only"
                    | "to-file"
                    | "json"
                    | "text"
                    | "project"
                    | "scope"
                    | "global"
                    | "help"
                    | "profile"
                    | "fields"
                    | "quiet"
                    | "no-headers"
                    | "timeout"
                    | "body"
                    | "version"
            )
            || self
                .requires
                .as_ref()
                .is_some_and(|other| other == name || !args.iter().any(|a| &a.name == other))
            || self
                .field
                .as_deref()
                .is_some_and(|field| field.len() > 128 || !field.split('.').all(segment))
            || self.choices.len() > 256
            || self
                .choices
                .iter()
                .any(|s| s.len() > 128 || !s.split('/').all(segment))
            || self
                .member
                .as_deref()
                .is_some_and(|member| self.kind != Attachments || !segment(member))
            || self.choices.iter().collect::<BTreeSet<_>>().len() != self.choices.len()
        {
            return false;
        }
        match self.kind {
            Input => name == "input",
            File | Attachments => name == "file" && self.field.is_some(),
            Files => name == "file" && self.field.is_none(),
            Output => name == "output",
            Wait => name == "wait" && !self.required,
            Json => name == "args" && self.required,
            Range => name == "range" && !self.required,
            _ => !matches!(
                name,
                "input" | "show-key" | "file" | "output" | "wait" | "args"
            ),
        }
    }

    fn argument(&self) -> Arg {
        use Kind::*;
        let mut arg = Arg::new(self.name.clone())
            .help(self.help.clone())
            .required(self.required);
        if !self.positional() {
            arg = arg.long(self.name.clone());
        }
        if let Some(other) = &self.requires {
            arg = arg.requires(other.clone());
        }
        match self.kind {
            Flag => arg.action(ArgAction::SetTrue),
            Input | Output | File => arg.value_parser(clap::value_parser!(PathBuf)),
            Files => arg
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(tools::files::Input)),
            Wait => arg
                .num_args(0..=1)
                .default_missing_value("120")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u32).range(1..=900)),
            Attachments => arg
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf)),
            Strings => arg.action(ArgAction::Append),
            Range => arg.allow_hyphen_values(true),
            Option if self.choices == ["true", "false"] => arg
                .num_args(0..=1)
                .default_missing_value("true")
                .value_parser(self.choices.clone()),
            _ if !self.choices.is_empty() => arg.value_parser(self.choices.clone()),
            _ => arg.value_parser(clap::builder::NonEmptyStringValueParser::new()),
        }
    }
}

impl Entry {
    fn root(&self) -> &str {
        self.path.split(' ').next().unwrap_or_default()
    }

    fn valid(&self, project: bool) -> bool {
        let mut names = BTreeSet::new();
        let mut optional = false;
        if !text(&self.about)
            || !self.path.split(' ').all(|s| identifier(s) && s != "help")
            || matches!(
                self.root(),
                "login" | "logout" | "status" | "describe" | "commands"
            )
            || self.path == "project"
            || self.path == "project bind"
            || self.path.starts_with("project bind ")
            || self.args.iter().any(|a| {
                if a.positional() {
                    if optional && a.required {
                        return true;
                    }
                    optional = !a.required;
                }
                !names.insert(&a.name) || !a.valid(&self.args)
            })
        {
            return false;
        }
        // 已发布的发现入口具有只读保证，不能被损坏的目录改成写入或工具调用。
        if (self.path == "tools list" && !matches!(self.action, Action::List))
            || (self.path == "tools describe" && !matches!(self.action, Action::Describe))
        {
            return false;
        }
        match &self.action {
            Action::Admin(op) => !project && op.valid(&self.args),
            Action::List => project && self.args.is_empty(),
            Action::Describe => project && self.args.len() == 1 && self.named(),
            Action::Call { tool, fixed, .. } => {
                project && tools::valid(&self.args, tool.as_deref(), self.named(), fixed)
            }
        }
    }

    fn named(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg.name == "name" && arg.kind == Kind::Positional && arg.required)
    }

    fn visible(&self, preferences: &tools::Preferences) -> bool {
        match &self.action {
            Action::Call {
                tool: Some(name), ..
            } => {
                preferences.enabled(name)
                    && (!self.args.iter().any(|a| a.kind == Kind::Task)
                        || preferences.task_queries_enabled())
            }
            _ => true,
        }
    }
}

#[derive(Deserialize)]
struct Management {
    version: u32,
    // describe 必须原样透传未知字段及 schema；执行只使用借用的强类型视图。
    commands: Vec<Value>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    components: Value,
}

fn command_meta(raw: &Value) -> Result<admin::CommandMeta<'_>> {
    // Serde 也能按字段顺序读取数组，但目录条目必须能按键附加 components。
    if !raw.is_object() {
        return Err(INVALID);
    }
    admin::CommandMeta::deserialize(raw).map_err(|_| INVALID)
}

#[derive(Deserialize)]
struct Discovery {
    #[serde(flatten)]
    catalog: Management,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    groups: schema::Groups,
    #[serde(default)]
    items: Vec<Item>,
    description: Option<Value>,
}

impl Management {
    async fn load(
        api: &Api,
        credentials: &Credentials,
        project: Option<&str>,
        global: bool,
        query: &[(&str, &str)],
    ) -> Result<Discovery> {
        if credentials.is_key() {
            return Err(Error::Usage("Management requires an OAuth profile."));
        }
        let request = async |q: &[(&str, &str)]| {
            api.management::<Discovery>(&credentials.access_token, project, global, q)
                .await
        };
        let doc = match request(query).await {
            // 旧实例拒绝新增查询参数，只回退轻索引或已解析的单个操作。
            Err(Error::Remote(2, e))
                if !query.is_empty() && e["code"] == "unsupported_catalog_query" =>
            {
                let index = request(&[]).await?;
                if let Some((_, target)) = query.iter().find(|(k, _)| *k == "operation") {
                    let op = index.catalog.description(&[target.to_string()])?;
                    request(&[("operation", op["operation_id"].as_str().ok_or(INVALID)?)]).await?
                } else {
                    index
                }
            }
            result => result?,
        };
        if doc.catalog.version != 2 || doc.catalog.capabilities.iter().any(|name| !segment(name)) {
            return Err(INVALID);
        }
        Ok(doc)
    }

    async fn execution(
        api: &Api,
        credentials: &Credentials,
        project: Option<&str>,
        global: bool,
        root: &str,
        args: &[OsString],
    ) -> Result<Discovery> {
        if !identifier(root) {
            return Err(Error::Usage("Unknown command. Run stravia commands."));
        }
        let load = async |query: &[(&str, &str)]| {
            Self::load(api, credentials, project, global, query).await
        };
        let index = load(&[("command", root), ("view", "paths")]).await?;
        if index
            .paths
            .iter()
            .any(|path| path.split(' ').next() != Some(root) || !path.split(' ').all(identifier))
            || index.groups.keys().any(|name| !identifier(name))
        {
            return Err(INVALID);
        }
        if index.paths.is_empty() {
            // 未知组继续尝试项目工具；旧实例回退得到的目录可直接执行。
            return Ok(index);
        }
        // 只把可见路径发给实例，绝不把位置参数或文件名拼入目录 URL。
        let words = command_words(args).skip_while(|word| *word != root);
        let mut prefix = String::new();
        for word in words {
            if !identifier(word) || word == "help" {
                // Clap 的组内 help 需要完整的当前子树，也可能带后续子命令。
                break;
            }
            if !prefix.is_empty() {
                prefix.push(' ');
            }
            prefix.push_str(word);
            if index.paths.contains(&prefix) {
                break;
            }
            if !index.paths.iter().any(|path| {
                path.strip_prefix(&prefix)
                    .is_some_and(|tail| tail.starts_with(' '))
            }) {
                return Err(unknown_command(&prefix, index.paths));
            }
        }
        load(&[("command", &prefix)]).await
    }

    fn description(self, path: &[String]) -> Result<Value> {
        let mut names = Vec::new();
        for mut op in self.commands {
            let meta = command_meta(&op)?;
            if meta.guard == "channel_only" {
                continue;
            }
            if meta.command_path == path
                || (path.len() == 1
                    && (meta.operation_id == path[0] || meta.command_path.join(" ") == path[0]))
            {
                schema::attach(&mut op, self.components);
                return Ok(op);
            }
            names.push(meta.command_path.join(" "));
        }
        Err(unknown_command(&path.join(" "), names))
    }

    fn entries(self) -> Result<(Vec<Entry>, Vec<String>)> {
        let mut entries = Vec::new();
        for raw in &self.commands {
            let meta = command_meta(raw)?;
            if meta.guard == "channel_only" || !meta.cli_auth_supported {
                continue;
            }
            if meta.command_path.is_empty() || !meta.command_path.iter().all(|s| identifier(s)) {
                return Err(INVALID);
            }
            let path = meta.command_path.join(" ");
            let about = meta.operation_id.to_owned();
            let (op, args) = admin::Operation::parse(&meta)?;
            entries.push(Entry {
                path,
                about,
                args,
                action: Action::Admin(op),
                timeout_hint_secs: None,
            });
        }
        validate(&entries, false)?;
        Ok((entries, self.capabilities))
    }
}

pub(super) async fn describe(
    api: &Api,
    credentials: &Credentials,
    me: &Identity,
    explicit: Option<&str>,
    path: &[String],
    global: bool,
    requested: Option<&str>,
) -> Result<()> {
    let project = if global {
        None
    } else {
        let selected = DirectoryConfig::nearest()?.select(me, explicit);
        if explicit.is_some() {
            Some(selected?.0.id.as_str())
        } else {
            selected.ok().map(|(p, _)| p.id.as_str())
        }
    };
    let global = global || project.is_none();
    let target = path.join(" ");
    let (section, name) = match requested {
        None => ("skeleton", None),
        Some(s @ ("request" | "response" | "all")) => (s, None),
        Some(name) => ("all", Some(name)),
    };
    let mut query = vec![("operation", target.as_str()), ("section", section)];
    if let Some(name) = name {
        query.push(("schema", name));
    }
    let doc = Management::load(api, credentials, project, global, &query).await?;
    let result = match doc.description {
        Some(v) => v,
        None => schema::section(doc.catalog.description(path)?, section, name)
            .ok_or(Error::Usage("Unknown schema for this operation."))?,
    };
    print_json(&result)
}
fn unknown_command(input: &str, names: Vec<String>) -> Error {
    let mut cmd = Command::new("stravia")
        .no_binary_name(true)
        .disable_help_subcommand(true);
    let unique = names.into_iter().collect::<BTreeSet<_>>();
    for name in &unique {
        cmd = cmd.subcommand(Command::new(name.clone()));
    }
    if let Err(e) = cmd.try_get_matches_from([input]) {
        return crate::output::clap_error(&e);
    }
    Error::Usage("Unknown command. Run stravia commands.")
}

fn validate(entries: &[Entry], project: bool) -> Result<()> {
    let mut paths = BTreeSet::new();
    for entry in entries {
        if !entry.valid(project) || !paths.insert(entry.path.as_str()) {
            return Err(INVALID);
        }
    }
    for path in &paths {
        if path
            .match_indices(' ')
            .any(|(i, _)| paths.contains(&path[..i]))
        {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn tree(mut parent: Command, entries: &[Entry], prefix: &str) -> Command {
    let mut seen = BTreeSet::new();
    for entry in entries {
        let Some(tail) = entry.path.strip_prefix(prefix) else {
            continue;
        };
        let (name, group) = tail
            .split_once(' ')
            .map_or((tail, false), |(n, _)| (n, true));
        if !seen.insert(name) {
            continue;
        }
        let mut cmd = Command::new(name.to_owned());
        if group {
            let mut child = cmd.subcommand_required(true);
            if name == "project" && prefix.is_empty() {
                child = child.after_help("Bind an existing project: stravia project bind --help");
            }
            cmd = tree(child, entries, &format!("{prefix}{name} "));
        } else {
            cmd = cmd
                .about(entry.about.clone())
                .args(entry.args.iter().map(Parameter::argument));
            if let Action::Admin(op) = &entry.action {
                cmd = op.decorate(cmd);
            }
        }
        parent = parent.subcommand(cmd);
    }
    parent
}

fn preferences(
    config: DirectoryConfig,
    capabilities: Vec<String>,
    scope: Option<&str>,
) -> Result<tools::Preferences> {
    if let Some(value) = scope
        && (value.is_empty()
            || value.len() > 512
            || value.trim() != value
            || value.chars().any(char::is_control))
    {
        return Err(Error::Usage("Invalid tool scope."));
    }
    let tools = config.tool_preferences()?;
    let capabilities = if capabilities.is_empty() {
        tools.keys().filter(|k| segment(k)).cloned().collect()
    } else {
        capabilities
    };
    Ok(tools::Preferences::new(
        tools,
        capabilities,
        scope.map(str::to_owned),
    ))
}

/// 复用实时命令发现和本地工具偏好，不根据登录方式猜测管理权限。
pub(super) async fn skill_scopes(
    api: &Api,
    credentials: &Credentials,
    project: &str,
) -> Result<std::collections::HashSet<String>> {
    let mut scopes = std::collections::HashSet::new();
    let mut capabilities = vec![];
    if !credentials.is_key() {
        let discovery = Management::load(
            api,
            credentials,
            Some(project),
            false,
            &[("schemas", "none")],
        )
        .await?;
        scopes.extend(discovery.items.into_iter().map(|i| i.path));
        let (entries, caps) = discovery.catalog.entries()?;
        scopes.extend(entries.into_iter().map(|e| e.path));
        capabilities = caps;
    }
    let preferences = preferences(DirectoryConfig::nearest()?, capabilities, None)?;
    let mut entries = vec![];
    match append_tools(&mut entries, api, credentials, project, &preferences).await {
        Ok(()) => {}
        Err(Error::Denied | Error::Remote(4, _)) if !credentials.is_key() => return Ok(scopes),
        Err(error) => return Err(error),
    }
    scopes.extend(entries.into_iter().map(|e| e.path));
    scopes.insert("project".into());
    Ok(scopes)
}

async fn append_tools(
    entries: &mut Vec<Entry>,
    api: &Api,
    credentials: &Credentials,
    project: &str,
    preferences: &tools::Preferences,
) -> Result<()> {
    let catalog: Catalog = api
        .commands(&credentials.access_token, project, preferences)
        .await?;
    if catalog.version != 2 || catalog.project_id.as_deref() != Some(project) {
        return Err(INVALID);
    }
    let commands = catalog.commands;
    validate(&commands, true)?;
    if commands
        .iter()
        .any(|cmd| entries.iter().any(|other| other.root() == cmd.root()))
    {
        return Err(INVALID);
    }
    entries.extend(commands.into_iter().filter(|cmd| cmd.visible(preferences)));
    Ok(())
}

#[derive(clap::Args, Default)]
pub struct Filter {
    /// List every visible command instead of the default group index.
    #[arg(long)]
    all: bool,
    #[arg(long)]
    group: Option<String>,
    #[arg(long)]
    search: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
    /// Start at the next_cursor from an earlier commands listing.
    #[arg(long, default_value_t = 0)]
    cursor: usize,
    #[arg(long)]
    summary: bool,
    #[arg(long,conflicts_with_all=["project","scope"])]
    global: bool,
}
#[derive(Deserialize, serde::Serialize)]
struct Item {
    path: String,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_hint_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_mode: Option<String>,
}
impl Filter {
    fn apply(&self, entries: &mut Vec<Item>) -> Option<usize> {
        entries.retain(|e| {
            self.group
                .as_ref()
                .is_none_or(|s| Some(s.as_str()) == e.path.split_whitespace().next())
                && self.search.as_ref().is_none_or(|s| {
                    format!(
                        "{} {} {}",
                        e.path,
                        e.summary,
                        e.operation_id.as_deref().unwrap_or_default()
                    )
                    .to_lowercase()
                    .contains(&s.to_lowercase())
                })
        });
        entries.drain(..self.cursor.min(entries.len()));
        let limit = self.limit.unwrap_or(usize::MAX);
        let next = (limit > 0 && entries.len() > limit).then(|| self.cursor + limit);
        entries.truncate(limit);
        next
    }
}
/// 给已授权的分组补充业务含义；未知扩展组保留实例给出的操作示例。
fn group_summary(root: &str) -> Option<&'static str> {
    Some(match root {
        "account" => "Account preferences",
        "api-key" => "Project API keys and access",
        "catalog" => "Available models and providers",
        "connect-clients" => "Client configuration previews and prompts",
        "currency" => "Display currency settings",
        "download" => "Save an artifact or text snapshot",
        "fingerprint" => "Client fingerprint profiles",
        "history" => "Find and read conversations",
        "logs" => "Interactions, traces and platform errors",
        "media-generation" => "Image and speech generation settings",
        "media-understanding" => "Image and audio understanding settings",
        "model-change" => "Model availability changes",
        "oauth" => "Provider authorization sessions",
        "performance" => "Performance metrics, traces and exports",
        "platform-llm" => "Models used by platform features",
        "plugin" => "Plugin sources, installation and updates",
        "project" => "Projects, model access and budgets",
        "provider" => "Upstream connections and accounts",
        "quota" => "Usage limits",
        "read" => "Read files, URLs and tool results",
        "redaction" => "Sensitive data rules and diagnostics",
        "route" => "Model routing and targets",
        "settings" => "Instance configuration",
        "spend" => "Spending limits and resets",
        "stats" => "Request, token and cost reports",
        "system" => "Instance status and capabilities",
        "tasks" => "Background tool executions",
        "tools" => "Discover and call project tools",
        "updates" => "Software updates",
        "vendor" => "Vendor definitions and configuration fields",
        "web" => "Web search and fetching",
        "worker" => "Worker nodes, models and tasks",
        _ => return None,
    })
}

/// 在线列出可发现的命令，不加载业务正文，也不执行命令。
pub(super) async fn list(
    api: &Api,
    credentials: &Credentials,
    me: &Identity,
    explicit: Option<&str>,
    scope: Option<&str>,
    json: bool,
    filter: &Filter,
) -> Result<()> {
    let config = DirectoryConfig::nearest()?;
    let global = filter.global || (me.projects.is_empty() && explicit.is_none());
    let project = if global {
        None
    } else {
        Some(config.select(me, explicit)?.0.id.as_str())
    };
    let filtered = filter.group.is_some() || filter.search.is_some();
    let index =
        !filtered && !filter.all && !filter.summary && filter.limit.is_none() && filter.cursor == 0;
    let mut groups = schema::Groups::new();
    let mut items = Vec::new();
    let (mut entries, capabilities) = if credentials.is_key() {
        (vec![], vec![])
    } else {
        let mut query = vec![];
        if index {
            query.push(("view", "groups"));
        }
        if let Some(group) = &filter.group {
            query.push(("group", group.as_str()));
        }
        if let Some(search) = &filter.search {
            query.push(("search", search.as_str()));
        }
        let discovery = Management::load(api, credentials, project, global, &query).await?;
        groups = discovery.groups;
        items = discovery.items;
        discovery.catalog.entries()?
    };
    if let Some(project) = project {
        let preferences = preferences(config, capabilities, scope)?;
        match append_tools(&mut entries, api, credentials, project, &preferences).await {
            Ok(()) => {}
            Err(Error::Denied | Error::Remote(4, _))
                if scope.is_none() && !credentials.is_key() => {}
            Err(e) => return Err(e),
        }
    }
    if crate::output::quiet() {
        return Ok(());
    }
    for entry in entries {
        if index {
            let (root, action) = entry
                .path
                .split_once(' ')
                .unwrap_or((&entry.path, &entry.about));
            schema::add_group(&mut groups, root, action);
        } else {
            items.push(Item {
                path: entry.path,
                summary: entry.about,
                operation_id: None,
                method: None,
                guard: None,
                timeout_hint_secs: None,
                response_mode: None,
            });
        }
    }
    if index {
        for (name, group) in &mut groups {
            if let Some(summary) = group_summary(name) {
                group.summary = summary.into();
            }
        }
        if json {
            return print_json(
                &serde_json::json!({"groups":groups,"hint":"commands --group NAME | --search WORD | --all"}),
            );
        }
        let mut out = io::stdout().lock();
        for (name, g) in groups {
            writeln!(
                out,
                "{} ({}): {}",
                name.escape_debug(),
                g.count,
                g.summary.escape_debug()
            )
            .map_err(|_| Error::Failed("Cannot write command output."))?;
        }
        return Ok(());
    }
    let next = filter.apply(&mut items);
    if json {
        let commands = items
            .iter()
            .map(|e| {
                if filtered {
                    serde_json::json!(e)
                } else if filter.summary {
                    serde_json::json!({"path":e.path,"about":e.summary})
                } else {
                    Value::String(e.path.clone())
                }
            })
            .collect::<Vec<_>>();
        let mut list = serde_json::json!({"instance":credentials.instance,"project_id":project,"commands":commands});
        if let Some(cursor) = next {
            list["next_cursor"] = cursor.into();
        }
        return print_json(&list);
    }
    let mut out = io::stdout().lock();
    for entry in items {
        writeln!(
            out,
            "{}: {}",
            entry.path.escape_debug(),
            entry
                .summary
                .lines()
                .next()
                .unwrap_or_default()
                .escape_debug()
        )
        .map_err(|_| Error::Failed("Cannot write command output."))?;
    }
    Ok(())
}

// 构造完整命令树之前先确认目录所需的项目、工具作用域及全局选择。
fn selection(args: &[OsString]) -> Result<(Option<&str>, Option<&str>, bool)> {
    // 登录前也要诊断跨命令层级的冲突；输出格式的互斥关系只由 Options 定义。
    // 预读会折叠命令层级，同名开关的重复校验留给完整命令树。
    let flags = Options::augment_args(
        Command::new("stravia")
            .arg(global_arg())
            .no_binary_name(true)
            .args_override_self(true),
    )
    .try_get_matches_from(options(args).filter(|s| s.to_str().is_some_and(bootstrap_flag)))
    .map_err(|_| Error::Usage("Choose either --json or --text."))?;
    let mut words = options(args);
    let (mut project, mut scope) = (None, None);
    while let Some(word) = words.next() {
        let Some(word) = word.to_str() else { continue };
        let (name, inline) = word
            .split_once('=')
            .map_or((word, None), |(k, v)| (k, Some(v)));
        let slot = match name {
            "--project" => &mut project,
            "--scope" => &mut scope,
            _ => continue,
        };
        let value = inline.or_else(|| {
            words
                .next()
                .and_then(|s| s.to_str())
                .filter(|v| !v.starts_with('-'))
        });
        if slot.is_some() || value.is_none_or(str::is_empty) {
            return Err(Error::Usage("Expected one non-empty value per selector."));
        }
        *slot = value;
    }
    let global = flags.get_flag("global");
    if global && project.is_some() {
        return Err(Error::Usage("Choose either --global or --project."));
    }
    Ok((project, scope, global))
}

/// 每次只解析一份目录配置。全局操作不依赖目录项目或工具偏好。
pub(super) async fn run(args: &[OsString], root: &str) -> Result<()> {
    let (project_arg, scope, explicit_global) = selection(args)?;
    let mut profile = None;
    let mut words = options(args);
    while let Some(arg) = words.next() {
        if let Some(s) = arg.to_str()
            && (s == "--profile" || s.starts_with("--profile="))
        {
            if profile.is_some() {
                return Err(Error::Usage("Specify --profile once."));
            }
            profile = Some(
                s.strip_prefix("--profile=")
                    .or_else(|| words.next()?.to_str())
                    .ok_or(Error::Usage("Expected --profile NAME."))?,
            );
        }
    }
    crate::profiles::select(profile, true)?;
    let (api, credentials, me) = Credentials::resume(project_arg, true).await?;
    let config = DirectoryConfig::nearest();
    let project_result = config
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|c| c.select(&me, project_arg))
        .map(|(p, _)| p.id.as_str());
    let selected_id = if project_arg.is_some() {
        Some(project_result.clone()?)
    } else {
        project_result.as_ref().ok().copied()
    };
    let builtin = matches!(
        root,
        "tools" | "read" | "search" | "history" | "download" | "tasks" | "generate" | "agent"
    );
    let tool = builtin || credentials.is_key();
    let mut roots = Vec::new();
    let (mut entries, capabilities) = if tool {
        (vec![], vec![])
    } else {
        let discovery =
            Management::execution(&api, &credentials, selected_id, explicit_global, root, args)
                .await?;
        roots.extend(discovery.groups.into_keys());
        discovery.catalog.entries()?
    };
    let selected = if entries.iter().any(|cmd| cmd.root() == root) {
        if scope.is_some() {
            return Err(Error::Usage(
                "--scope cannot be used with management commands.",
            ));
        }
        None
    } else {
        if !tool && selected_id.is_none() {
            roots.extend(entries.iter().map(|e| e.root().to_owned()));
            return Err(unknown_command(root, roots));
        }
        let config = config?;
        let project = project_result.clone()?;
        let preferences = preferences(config, capabilities, scope)?;
        if let Err(e) = append_tools(&mut entries, &api, &credentials, project, &preferences).await
            && (tool || !matches!(e, Error::Denied | Error::Remote(4, _)))
        {
            return Err(e);
        }
        if !entries.iter().any(|cmd| cmd.root() == root) {
            if builtin {
                let enabled = match root {
                    "read" | "download" => preferences.enabled("StraviaRead"),
                    "tasks" => preferences.task_queries_enabled(),
                    "generate" => {
                        preferences.enabled("image_generation")
                            || preferences.enabled("speech_generation")
                    }
                    _ => preferences.enabled(root),
                };
                return Err(if enabled {
                    Error::Denied
                } else {
                    Error::ToolDisabled
                });
            }
            if credentials.is_key() {
                return Err(Error::Usage("Management requires an OAuth profile."));
            }
            roots.extend(entries.iter().map(|e| e.root().to_owned()));
            return Err(unknown_command(root, roots));
        }
        Some((project, preferences))
    };
    // 在截取当前命令树前判断项目是否支持等待，区分能力不可用与用错选项。
    let wait_denial = selected.as_ref().and_then(|(_, preferences)| {
        if !preferences.task_queries_enabled() {
            for entry in &mut entries {
                entry.args.retain(|arg| arg.kind != Kind::Wait);
            }
            Some(Error::ToolDisabled)
        } else if !entries
            .iter()
            .any(|entry| entry.args.iter().any(|arg| arg.kind == Kind::Wait))
        {
            Some(Error::Denied)
        } else {
            None
        }
    });
    entries.retain(|entry| entry.root() == root);
    let mut command = Options::augment_args(Command::new("stravia").subcommand_required(true));
    if selected.is_some() {
        command = command.mut_arg("scope", |arg| {
            arg.hide(false)
                .help("Select the host tool scope for discovery and calls.")
        });
    }
    if entries
        .iter()
        .any(|e| matches!(&e.action, Action::Admin(op) if op.supports_global()))
    {
        command = command.arg(global_arg());
    }
    let matches = match tree(command, &entries, "").try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) if !error.use_stderr() => {
            return error
                .print()
                .map_err(|_| Error::Failed("Cannot write command help."));
        }
        // Clap 的默认错误可能回显未知参数及原始 JSON，业务输入不进入诊断。
        Err(error) => {
            if let Some(denial) = wait_denial
                && error.kind() == ErrorKind::UnknownArgument
                && matches!(error.get(ContextKind::InvalidArg), Some(ContextValue::String(arg)) if arg == "--wait")
            {
                return Err(denial);
            }
            return Err(crate::output::clap_error(&error));
        }
    };
    let options = Options::from_arg_matches(&matches).map_err(|_| INVALID)?;
    let json = crate::output::configure(&options)?;
    let global = matches
        .try_get_one::<bool>("global")
        .ok()
        .flatten()
        .copied()
        .unwrap_or_default();
    let mut path = String::new();
    let mut leaf = &matches;
    while let Some((name, child)) = leaf.subcommand() {
        if !path.is_empty() {
            path.push(' ');
        }
        path.push_str(name);
        leaf = child;
    }
    let read_only =
        options.read_only || std::env::var_os("STRAVIA_CLI_READ_ONLY").is_some_and(|v| v == "1");
    let entry = entries.iter().find(|e| e.path == path).ok_or(INVALID)?;
    let explicit = options.project.as_deref();
    if (explicit, options.scope.as_deref()) != (project_arg, scope) {
        return Err(Error::Usage("Invalid project or tool scope."));
    }
    if let Action::Admin(op) = &entry.action {
        if global && !op.supports_global() {
            return Err(Error::Usage(
                "--global requires an operation supporting global scope.",
            ));
        }
        let project = if op.project(global) {
            Some(project_result?)
        } else {
            if explicit.is_some() {
                return Err(Error::Usage("--project requires a project-scoped command."));
            }
            None
        };
        return op
            .execute(
                admin::Context {
                    api: &api,
                    credentials: &credentials,
                    project,
                    json,
                    global,
                    read_only,
                },
                &entry.args,
                leaf,
                std::io::stdout(),
            )
            .await;
    }
    let (project, mut preferences) = selected.ok_or(INVALID)?;
    preferences.timeout_hint_secs = entry.timeout_hint_secs;
    if global {
        return Err(Error::Usage("Invalid project scope."));
    }
    let command = match &entry.action {
        Action::List => tools::Command::List,
        Action::Describe => {
            tools::Command::Describe(leaf.get_one::<String>("name").ok_or(INVALID)?)
        }
        Action::Call {
            tool,
            fixed,
            tool_timeouts,
        } => {
            if tool.is_none()
                && let Some(seconds) =
                    tool_timeouts.get(leaf.get_one::<String>("name").ok_or(INVALID)?)
            {
                preferences.timeout_hint_secs = Some(*seconds);
            }
            if read_only {
                return Err(Error::Denied);
            }
            tools::Command::call(tool.as_deref(), &entry.args, leaf, fixed)?
        }
        Action::Admin(_) => unreachable!(),
    };
    command
        .run(&api, &credentials, &me.user.id, project, preferences, json)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn best_root_suggestion_wins() {
        let error = unknown_command("projet", vec!["project".into(), "provider".into()]);
        let (exit, payload) = crate::output::envelope(&error);
        assert_eq!(exit, 2);
        assert_eq!(payload["did_you_mean"], "project");
    }

    #[test]
    fn global_preserves_business_root_and_local_commands() {
        for words in [
            "stravia --global stats overview",
            "stravia stats overview --global",
            "stravia --read-only --global help stats",
            "stravia help --global stats",
            "stravia --global stats --help",
        ] {
            let args: Vec<_> = words.split_whitespace().map(OsString::from).collect();
            assert_eq!(business_root(&args), Some("stats"), "{words}");
            assert_eq!(selection(&args).unwrap(), (None, None, true));
        }
        for words in [
            "stravia --global status",
            "stravia --global project bind",
            "stravia --global -- stats",
            "stravia --global --help",
        ] {
            let args: Vec<_> = words.split_whitespace().map(OsString::from).collect();
            assert_eq!(business_root(&args), None, "{words}");
        }
    }

    #[test]
    fn global_conflicts_with_project_before_login_but_not_after_separator() {
        for words in [
            "stravia --global stats --project=a",
            "stravia --project a stats --global",
        ] {
            let args: Vec<_> = words.split_whitespace().map(OsString::from).collect();
            assert!(matches!(
                selection(&args),
                Err(Error::Usage("Choose either --global or --project."))
            ));
        }
        assert_eq!(
            selection(&["stravia", "--project=a", "search", "--", "--global"].map(OsString::from))
                .unwrap(),
            (Some("a"), None, false)
        );
    }

    #[test]
    fn search_after_separator_is_not_an_output_option() -> Result<()> {
        let args = ["stravia", "--json", "search", "--", "--text"].map(OsString::from);
        assert_eq!(business_root(&args), Some("search"));
        assert_eq!(selection(&args)?, (None, None, false));
        let matches = Options::augment_args(Command::new("stravia"))
            .subcommand(Command::new("search").arg(Arg::new("query").required(true)))
            .try_get_matches_from(args)
            .unwrap();
        assert!(matches.get_flag("json"));
        assert_eq!(
            matches
                .subcommand_matches("search")
                .unwrap()
                .get_one::<String>("query")
                .unwrap(),
            "--text"
        );
        assert!(selection(&["stravia", "--json", "search", "--text"].map(OsString::from)).is_err());
        Ok(())
    }

    #[test]
    fn repeated_output_flags_across_command_levels_do_not_conflict() -> Result<()> {
        for args in [
            ["stravia", "--json", "search", "foo", "--json"],
            ["stravia", "--text", "tools", "list", "--text"],
        ] {
            assert_eq!(selection(&args.map(OsString::from))?, (None, None, false));
        }
        Ok(())
    }

    #[test]
    fn typed_queries_and_wait_syntax() -> Result<()> {
        let raw = serde_json::json!({"operation_id":"example_list","command_path":["example","list"],"method":"GET","path_template":"/example","guard":"direct","cli_auth_supported":true,"secret_output":false,"permissions":[{"action":"read"}],"params":[{"name":"force","in":"query","schema":{"type":"boolean"}},{"name":"mode","in":"query","schema":{"enum":["one","two"]}}]});
        let doc = Management {
            commands: vec![raw],
            version: 2,
            capabilities: vec![],
            components: Value::Null,
        };
        let (entries, _) = doc.entries()?;
        for flag in [vec!["--wait", "30"], vec!["--wait=30"]] {
            let matches = tree(Command::new("stravia"), &entries, "")
                .try_get_matches_from(
                    [
                        "stravia", "example", "list", "--force", "false", "--mode", "two",
                    ]
                    .into_iter()
                    .chain(flag),
                )
                .unwrap();
            let leaf = matches
                .subcommand_matches("example")
                .unwrap()
                .subcommand_matches("list")
                .unwrap();
            assert_eq!(leaf.get_one::<u32>("wait"), Some(&30));
            assert_eq!(leaf.get_one::<String>("force").unwrap(), "false");
        }
        assert!(
            tree(Command::new("stravia"), &entries, "")
                .try_get_matches_from(["stravia", "example", "list", "--force", "no"])
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn management_rejects_array_commands_before_attaching_components() {
        let doc = || Management {
            version: 2,
            commands: vec![serde_json::json!([
                "host_list", ["host", "list"], "direct", true, "GET", "/host", false,
                [{"action":"read"}], [], null, false
            ])],
            components: Value::Null,
            capabilities: vec![],
        };
        assert!(matches!(
            doc().description(&["host".into(), "list".into()]),
            Err(Error::Failed(_))
        ));
        assert!(matches!(doc().entries(), Err(Error::Failed(_))));
    }

    #[test]
    fn management_preserves_help_and_rejects_mistyped_requirements() -> Result<()> {
        let command = serde_json::json!({
            "operation_id":"host_list", "command_path":["host", "list"],
            "method":"GET", "guard":"direct", "secret_output":false,"path_template":"/host",
            "params":[{"in":"query", "name":"limit", "description":"Maximum rows.", "required":true}],
            "cli_auth_supported":true, "permissions":[{"action":"read"}]
        });
        let parse = |meta| {
            Management {
                version: 2,
                commands: vec![meta],
                components: Value::Null,
                capabilities: vec![],
            }
            .entries()
        };
        let (entries, _) = parse(command.clone())?;
        let arg = &entries[0].args[0];
        assert!(arg.required);
        assert_eq!(arg.help, "Maximum rows.");
        for invalid in [serde_json::json!("true"), serde_json::json!(1), Value::Null] {
            let mut param = command.clone();
            param["params"][0]["required"] = invalid.clone();
            assert!(parse(param).is_err());
            let mut body = command.clone();
            body["request_body_required"] = invalid;
            assert!(parse(body).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_stats_with_both_time_options_require_a_pair() -> Result<()> {
        let command = |group: &str, name: &str, fields: &[&str]| {
            serde_json::json!({
                "operation_id":format!("{group}_{name}"),"command_path":[group,name],
                "method":"GET","guard":"direct","secret_output":false,"path_template":format!("/{group}/{name}"),
                "params":fields.iter().map(|field|serde_json::json!({"in":"query","name":field})).collect::<Vec<_>>(),
                "cli_auth_supported":true,"permissions":[{"action":"read"}]
            })
        };
        let both = ["start_at", "end_at"];
        let doc = Management {
            version: 2,
            commands: vec![
                command("host", "recent", &["start_at"]),
                command("host", "search", &both),
                command("stats", "overview", &both),
            ],
            components: Value::Null,
            capabilities: vec![],
        };
        let (entries, _) = doc.entries()?;
        let parse = |args: Vec<&str>| {
            tree(Command::new("stravia"), &entries, "").try_get_matches_from(args)
        };
        for name in ["recent", "search"] {
            assert!(parse(vec!["stravia", "host", name, "--start-at", "900000"]).is_ok());
        }
        for flag in ["--start-at", "--end-at"] {
            assert_eq!(
                parse(vec!["stravia", "stats", "overview", flag, "900000"])
                    .unwrap_err()
                    .kind(),
                ErrorKind::MissingRequiredArgument
            );
        }
        assert!(
            parse(vec![
                "stravia",
                "stats",
                "overview",
                "--start-at",
                "900000",
                "--end-at",
                "1800000"
            ])
            .is_ok()
        );
        Ok(())
    }

    #[test]
    fn v2_accepts_large_deep_catalog_and_patch() -> Result<()> {
        let mut commands:Vec<_>=(0..520).map(|i|serde_json::json!({
            "operation_id":format!("operation_{i}"),"command_path":["host","resource","actions","more",format!("op-{i}")],
            "method":"PATCH","guard":"confirm","secret_output":false,"path_template":"/resources",
            "params":[],"cli_auth_supported":true,"permissions":[{"action":"write"}],"future":true
        })).collect();
        commands[519]["params"] = Value::Array(
            (0..70)
                .map(|i| serde_json::json!({"name":format!("option_{i}"),"in":"query"}))
                .collect(),
        );
        let doc = Management {
            commands,
            version: 2,
            components: Value::Null,
            capabilities: vec![],
        };
        let (entries, _) = doc.entries()?;
        let matches = tree(Command::new("stravia"), &entries, "")
            .try_get_matches_from([
                "stravia",
                "host",
                "resource",
                "actions",
                "more",
                "op-519",
                "--option-69",
                "x",
                "--yes",
            ])
            .unwrap();
        let mut leaf = &matches;
        while let Some((_, child)) = leaf.subcommand() {
            leaf = child;
        }
        assert_eq!(leaf.get_one::<String>("option-69").unwrap(), "x");
        assert!(leaf.get_flag("yes"));
        Ok(())
    }
}
