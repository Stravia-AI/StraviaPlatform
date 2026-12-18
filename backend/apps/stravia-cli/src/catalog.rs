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
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::PathBuf,
};

pub(super) const INVALID: Error =
    Error::Failed("Invalid or unsupported command catalog. Check the instance and CLI versions.");

/// 只识别本地命令前缀。业务命令及其所有选项随后由同一份目录一次解析。
pub(super) fn business_root(args: &[OsString]) -> Option<&str> {
    let mut words = args.iter().skip(1).filter_map(|arg| arg.to_str());
    let mut next = || loop {
        match words.next()? {
            "--text" | "--json" => (),
            "--project" | "--scope" => {
                words.next()?;
            }
            arg if arg.starts_with("--project=") || arg.starts_with("--scope=") => (),
            arg => return Some(arg),
        }
    };
    let mut root = next()?;
    if root == "help" {
        root = next()?;
    }
    match root {
        "login" | "logout" | "status" | "commands" | "help" => None,
        "project" if next() == Some("bind") => None,
        arg if arg.starts_with('-') => None,
        _ => Some(root),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    project_id: Option<String>,
    commands: Vec<Entry>,
    #[serde(default)]
    capabilities: Vec<String>,
    tool_scope_help: Option<String>,
}

/// 命令路径按空格分级，不是 URL，也不参与请求拼接。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    path: String,
    about: String,
    action: Action,
    #[serde(default)]
    pub args: Vec<Parameter>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Admin(admin::Operation),
    List,
    Describe,
    Call {
        tool: Option<String>,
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
    ShowKey,
    Switch,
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
#[serde(deny_unknown_fields)]
pub(super) struct Parameter {
    pub name: String,
    pub kind: Kind,
    help: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub choices: Vec<String>,
    #[serde(default)]
    pub global_only: Vec<String>,
    pub field: Option<String>,
    pub member: Option<String>,
    requires: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub only: Option<String>,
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
                "yes" | "json" | "text" | "project" | "scope" | "global" | "help" | "version"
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
            || self.global_only.len() > 256
            || self.global_only.iter().any(|s| !self.choices.contains(s))
            || self
                .member
                .as_deref()
                .is_some_and(|member| self.kind != Attachments || !segment(member))
            || self.choices.iter().collect::<BTreeSet<_>>().len() != self.choices.len()
            || self.exclude.iter().any(|s| !segment(s))
            || self.only.as_deref().is_some_and(|s| !segment(s))
        {
            return false;
        }
        match self.kind {
            Input => name == "input" && self.required,
            ShowKey => name == "show-key" && !self.required,
            File | Attachments => name == "file" && self.field.is_some(),
            Files => name == "file" && self.field.is_none(),
            Output => name == "output",
            Wait => name == "wait" && !self.required,
            Json => name == "args" && self.required,
            Range => name == "range" && !self.required,
            // 共享归属必须显式选择，不能由目录反转默认值或改用别的选项触发。
            Switch => {
                name == "shared"
                    && self.field.as_deref() == Some("ownership")
                    && self.choices == ["personal", "shared"]
                    && !self.required
            }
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
            Flag | Switch | ShowKey => arg.action(ArgAction::SetTrue),
            Input | Output | File => arg.value_parser(clap::value_parser!(PathBuf)),
            Files => arg
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(tools::files::Input)),
            Wait => arg
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("120")
                .value_name("SECONDS")
                .value_parser(clap::value_parser!(u32).range(1..=900)),
            Attachments => arg
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf)),
            Strings => arg.action(ArgAction::Append),
            Range => arg.allow_hyphen_values(true),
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
            || self.path.split(' ').count() > 4
            || !self.path.split(' ').all(|s| identifier(s) && s != "help")
            || matches!(self.root(), "login" | "logout" | "status" | "commands")
            || self.path == "project"
            || self.path == "project bind"
            || self.path.starts_with("project bind ")
            || self.args.len() > 64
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
            Action::Call { tool, fixed } => {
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

impl Catalog {
    async fn load(
        api: &Api,
        credentials: &Credentials,
        project: Option<(&str, &tools::Preferences)>,
    ) -> Result<Self> {
        let catalog: Self = api.commands(&credentials.access_token, project).await?;
        if catalog.version != 1
            || catalog.project_id.as_deref() != project.map(|(id, _)| id)
            || catalog.commands.len() > 512
        {
            return Err(INVALID);
        }
        if catalog.capabilities.len() > 64
            || catalog.capabilities.iter().any(|name| !segment(name))
            || (project.is_some() && !catalog.capabilities.is_empty())
            || catalog
                .tool_scope_help
                .as_deref()
                .is_some_and(|help| project.is_some() || !text(help))
        {
            return Err(INVALID);
        }
        let mut paths = BTreeSet::new();
        for entry in &catalog.commands {
            if !entry.valid(project.is_some()) || !paths.insert(entry.path.as_str()) {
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
        Ok(catalog)
    }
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
            cmd = tree(
                cmd.subcommand_required(true),
                entries,
                &format!("{prefix}{name} "),
            );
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

fn select<'a>(
    me: &'a Identity,
    explicit: Option<&str>,
    capabilities: Vec<String>,
    scope: Option<&str>,
    scope_supported: bool,
) -> Result<(&'a str, tools::Preferences)> {
    if let Some(value) = scope {
        if !scope_supported {
            return Err(Error::Usage("This instance does not support --scope."));
        }
        if value.is_empty()
            || value.len() > 512
            || value.trim() != value
            || value.chars().any(char::is_control)
        {
            return Err(Error::Usage("Invalid tool scope."));
        }
    }
    let config = DirectoryConfig::nearest()?;
    let (project, _) = config.select(me, explicit)?;
    Ok((
        &project.id,
        tools::Preferences::new(
            config.tool_preferences()?,
            capabilities,
            scope.map(str::to_owned),
        ),
    ))
}

async fn append_tools(
    entries: &mut Vec<Entry>,
    api: &Api,
    credentials: &Credentials,
    project: &str,
    preferences: &tools::Preferences,
) -> Result<()> {
    let commands = Catalog::load(api, credentials, Some((project, preferences)))
        .await?
        .commands;
    if commands
        .iter()
        .any(|cmd| entries.iter().any(|other| other.root() == cmd.root()))
    {
        return Err(INVALID);
    }
    entries.extend(commands.into_iter().filter(|cmd| cmd.visible(preferences)));
    Ok(())
}

/// 在线列出可发现的命令，不加载业务正文，也不执行命令。
pub(super) async fn list(
    api: &Api,
    credentials: &Credentials,
    me: &Identity,
    explicit: Option<&str>,
    scope: Option<&str>,
    json: bool,
) -> Result<()> {
    let Catalog {
        commands: mut entries,
        capabilities,
        tool_scope_help,
        ..
    } = Catalog::load(api, credentials, None).await?;
    let (project, preferences) =
        select(me, explicit, capabilities, scope, tool_scope_help.is_some())?;
    append_tools(&mut entries, api, credentials, project, &preferences).await?;
    if json {
        return print_json(
            &serde_json::json!({"instance":credentials.instance,"project_id":project,"commands":entries.iter().map(|e| &e.path).collect::<Vec<_>>() }),
        );
    }
    let mut out = io::stdout().lock();
    for entry in entries {
        writeln!(
            out,
            "{}: {}",
            entry.path,
            entry.about.lines().next().unwrap_or_default()
        )
        .map_err(|_| Error::Failed("Cannot write command output."))?;
    }
    Ok(())
}

// 工具声明依赖项目和作用域。在构造完整解析器前只预取这两项，解析后再核对。
fn selection(args: &[OsString]) -> Result<(Option<&str>, Option<&str>)> {
    let mut words = args.iter().skip(1).take_while(|s| *s != "--");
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
    Ok((project, scope))
}

/// 每次重新认证与发现。先匹配管理命令，避免全局操作读取工作目录或工具偏好。
pub(super) async fn run(args: &[OsString], root: &str) -> Result<()> {
    let (project_arg, scope) = selection(args)?;
    if args.iter().any(|arg| arg == "--text") && args.iter().any(|arg| arg == "--json") {
        return Err(Error::Usage("Choose either --json or --text."));
    }
    let (api, credentials, me) = Credentials::resume().await?;
    let Catalog {
        commands: mut entries,
        capabilities,
        tool_scope_help,
        ..
    } = Catalog::load(&api, &credentials, None).await?;
    let selected = if entries.iter().any(|cmd| cmd.root() == root) {
        if scope.is_some() {
            return Err(Error::Usage(
                "--scope cannot be used with management commands.",
            ));
        }
        None
    } else {
        let (project, preferences) = select(
            &me,
            project_arg,
            capabilities,
            scope,
            tool_scope_help.is_some(),
        )?;
        append_tools(&mut entries, &api, &credentials, project, &preferences).await?;
        if !entries.iter().any(|cmd| cmd.root() == root) {
            return Err(Error::Denied);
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
    if selected.is_some()
        && let Some(help) = tool_scope_help
    {
        command = command.mut_arg("scope", |arg| arg.hide(false).help(help));
    }
    if entries
        .iter()
        .any(|e| matches!(&e.action, Action::Admin(op) if op.report()))
    {
        command = command.arg(
            Arg::new("global")
                .long("global")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Query all projects instead of the selected project (reports only)."),
        );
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
            return Err(Error::Usage(
                "Invalid command arguments. See the command's --help.",
            ));
        }
    };
    let options = Options::from_arg_matches(&matches).map_err(|_| INVALID)?;
    let json = options.json || (!options.text && !io::stdout().is_terminal());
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
    let entry = entries.iter().find(|e| e.path == path).ok_or(INVALID)?;
    let explicit = options.project.as_deref();
    if (explicit, options.scope.as_deref()) != (project_arg, scope) {
        return Err(Error::Usage("Invalid project or tool scope."));
    }
    if let Action::Admin(op) = &entry.action {
        let admin = if op.project(global)? {
            admin::Admin::project(&api, &credentials, &me, json, explicit)?
        } else {
            if explicit.is_some() {
                return Err(Error::Usage("--project requires a project-scoped command."));
            }
            admin::Admin::global(&api, &credentials, json)
        };
        return admin.execute(op, &entry.args, leaf, global).await;
    }
    let (project, preferences) = selected.ok_or(INVALID)?;
    if global {
        return Err(Error::Usage("Invalid project scope."));
    }
    let command = match &entry.action {
        Action::List => tools::Command::List,
        Action::Describe => {
            tools::Command::Describe(leaf.get_one::<String>("name").ok_or(INVALID)?)
        }
        Action::Call { tool, fixed } => {
            tools::Command::call(tool.as_deref(), &entry.args, leaf, fixed)?
        }
        Action::Admin(_) => unreachable!(),
    };
    command
        .run(&api, &credentials, &me.user.id, project, preferences, json)
        .await
}
