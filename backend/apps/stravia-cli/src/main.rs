use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

mod admin;
mod api;
mod browser;
mod catalog;
mod credentials;
mod login_ui;
mod output;
mod profiles;
mod project;
mod skills;
mod tools;

#[derive(Parser)]
#[command(
    name = "stravia",
    version,
    about = "Stravia command-line client (experimental)",
    after_help = "After login, run `stravia commands` to discover live commands. Use <command> --help while connected."
)]
struct Cli {
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args, Default)]
struct Options {
    /// Write JSON (default when stdout is piped or redirected).
    #[arg(long, global = true, conflicts_with = "text")]
    json: bool,
    /// Write human-readable text (default on a terminal).
    #[arg(long, global = true)]
    text: bool,
    /// Block management writes and tool calls locally.
    #[arg(long, global = true)]
    read_only: bool,
    /// Override the current project for this invocation only (project-scoped commands).
    #[arg(long, global = true, value_name = "ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    project: Option<String>,
    /// Select the tool scope.
    #[arg(long, global = true, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    scope: Option<String>,
    /// Select a saved login (overrides STRAVIA_PROFILE).
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Override request or login timeout in seconds.
    #[arg(long,global=true,value_parser=clap::value_parser!(u32).range(1..))]
    timeout: Option<u32>,
    /// Select comma-separated JSON paths.
    #[arg(long, global = true, value_delimiter = ',', conflicts_with = "text")]
    fields: Vec<String>,
    /// Suppress normal output.
    #[arg(long, global = true)]
    quiet: bool,
    /// Hide text headers.
    #[arg(long, global = true)]
    no_headers: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in via browser, Desktop or device code and select a default project.
    Login(browser::Login),
    /// Show instance, account, workspace and project.
    Status,
    /// Manage named logins.
    #[command(subcommand)]
    Auth(Auth),
    /// Bind this workspace to an existing project.
    Init(project::Bind),
    /// Bind this directory to a project with `project bind ID`.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Discover and download skills available in the current project.
    #[command(subcommand)]
    Skills(skills::Command),
    /// Discover commands from the signed-in instance and the selected project.
    Commands(catalog::Filter),
    /// Show a command skeleton. Use --schema for a slice or --full for the complete definition.
    Describe {
        #[arg(long, conflicts_with = "project")]
        global: bool,
        #[arg(long, conflicts_with_all=["schema","full"])]
        skeleton: bool,
        /// Request, response, all, or a reachable schema name (case sensitive).
        #[arg(
            long,
            value_name = "request|response|all|SchemaName",
            conflicts_with = "full"
        )]
        schema: Option<String>,
        #[arg(long)]
        full: bool,
        #[arg(required = true)]
        command: Vec<String>,
    },
    /// Revoke this login on the instance and delete its local credentials.
    Logout,
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Bind the main workspace (including linked worktrees) or current directory.
    Bind(project::Bind),
}
#[derive(Subcommand)]
enum Auth {
    Login(browser::Login),
    Status,
    Switch { name: String },
    Logout,
}

static TIMEOUT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
fn timeout(hint: Option<u64>) -> Option<std::time::Duration> {
    TIMEOUT
        .get()
        .copied()
        .map(u64::from)
        .or(hint.filter(|v| *v > 0 && *v <= 86400))
        .map(std::time::Duration::from_secs)
}
fn login_timeout() -> u32 {
    TIMEOUT.get().copied().unwrap_or(300)
}

#[derive(Debug, Clone)]
enum Error {
    Usage(&'static str),
    LoginRequired,
    Denied,
    ProjectDenied,
    ProjectRequired,
    ToolDisabled,
    ToolFailed(String),
    Remote(u8, serde_json::Value),
    Management(u8, String),
    Failed(&'static str),
}

type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Deserialize, Serialize)]
struct User {
    id: String,
    username: Option<String>,
}

impl std::fmt::Display for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.id.escape_debug();
        match &self.username {
            Some(name) => write!(f, "{} ({id})", name.escape_debug()),
            None => write!(f, "{id}"),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Project {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Identity {
    user: User,
    #[serde(default)]
    default_project_id: String,
    #[serde(default)]
    projects: Vec<Project>,
}

#[derive(Serialize)]
struct Status<'a> {
    instance: &'a str,
    user: &'a User,
    default_project_id: &'a str,
    project: &'a Project,
    project_source: &'static str,
    projects: &'a [Project],
    profile: String,
    identity: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_scope: Option<&'static str>,
    credential_storage: String,
    workspace: Option<std::path::PathBuf>,
    key_id: Option<String>,
}

// 仓库中的文件由不受信任的目录提供。打开时不跟随链接，也不阻塞在命名管道上。
fn open_regular_file(path: &std::path::Path) -> io::Result<(std::fs::File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((file, meta.len()))
}

fn print_json(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    let failed = || Error::Failed("Cannot write command output.");
    if output::quiet() {
        return Ok(());
    }
    if let Some(fields) = output::fields() {
        let v = serde_json::to_value(value).map_err(|_| failed())?;
        serde_json::to_writer(&mut out, &output::project(&v, fields)).map_err(|_| failed())?;
    } else {
        serde_json::to_writer(&mut out, value).map_err(|_| failed())?;
    }
    writeln!(out).map_err(|_| failed())
}

async fn run(cli: Cli) -> Result<()> {
    let json = output::configure(&cli.options)?;
    let Options {
        json: explicit_json,
        project,
        scope,
        read_only,
        profile,
        ..
    } = cli.options;
    let workspace = !matches!(
        cli.command,
        Command::Login(_)
            | Command::Auth(Auth::Login(_) | Auth::Switch { .. })
            | Command::Init(_)
            | Command::Project(_)
    );
    profiles::select(profile.as_deref(), workspace)?;
    if scope.is_some() && !matches!(cli.command, Command::Commands(_)) {
        return Err(Error::Usage("--scope requires a tool command or commands."));
    }
    if project.is_some()
        && !matches!(
            cli.command,
            Command::Status
                | Command::Skills(_)
                | Command::Commands(_)
                | Command::Describe { .. }
                | Command::Init(_)
                | Command::Project(_)
                | Command::Login(_)
                | Command::Auth(Auth::Status | Auth::Login(_))
        )
    {
        return Err(Error::Usage("--project requires a project-scoped command."));
    }
    if let Command::Auth(Auth::Switch { name }) = &cli.command {
        profiles::Index::switch(name)?;
        return print_json(&serde_json::json!({"profile":name}));
    }
    if let Command::Login(login) | Command::Auth(Auth::Login(login)) = &cli.command {
        let ui = login_ui::LoginUi::new(explicit_json);
        let api = api::Api::new(&login.instance)?;
        if login.with_key {
            let id = project
                .as_deref()
                .ok_or(Error::Usage("Use auth login --with-key --project ID."))?;
            project::save_key(
                &api,
                profiles::name(),
                &login.instance,
                id,
                browser::paste::key().await?,
                None,
            )
            .await?;
            let profile = profiles::Index::current()?;
            return print_json(
                &serde_json::json!({"instance":login.instance,"project_id":id,"profile":profiles::name(),"credential_storage":profiles::storage(profiles::name(),&profile)}),
            );
        }
        if project.is_some() {
            return Err(Error::Usage(
                "Bind a project after login using stravia init.",
            ));
        }
        let pending = credentials::PendingLogin::begin()?;
        let credentials = api.login(login, ui).await?;
        let me = api.identity(&credentials.access_token).await?;
        pending.finish(&api, &credentials).await?;
        ui.success(&credentials.instance, json);
        if me.projects.is_empty() {
            return account_status(&credentials.instance, &me);
        }
        let (project, source) = project::DirectoryConfig::default().select(&me, None)?;
        return print_status(&credentials.instance, &me, project, source, json, true);
    }
    if matches!(cli.command, Command::Logout | Command::Auth(Auth::Logout)) {
        if std::env::var_os("STRAVIA_API_KEY").is_some() {
            return Err(Error::Usage(
                "Unset STRAVIA_API_KEY before signing out a saved profile.",
            ));
        }
        let instance = credentials::Credentials::logout().await?;
        if output::quiet() {
            return Ok(());
        }
        if json {
            return print_json(&serde_json::json!({"instance": instance, "logged_out": true}));
        }
        return writeln!(io::stdout(), "Signed out of {}.", instance.escape_debug())
            .map_err(|_| Error::Failed("Cannot write command output."));
    }
    let explicit = match &cli.command {
        Command::Init(b) | Command::Project(ProjectCommand::Bind(b)) => {
            b.check(project.as_deref())?;
            project.as_deref().or(b.id.as_deref())
        }
        _ => project.as_deref(),
    };
    let (api, credentials, me) = credentials::Credentials::resume(explicit, workspace).await?;
    let (project, project_source) = match cli.command {
        Command::Init(b) | Command::Project(ProjectCommand::Bind(b)) => {
            let p = b
                .apply(
                    &api,
                    &credentials,
                    &me,
                    project.as_deref(),
                    read_only
                        || std::env::var_os("STRAVIA_CLI_READ_ONLY").is_some_and(|v| v == "1"),
                )
                .await?;
            (p, "bound")
        }
        Command::Status | Command::Auth(Auth::Status) => {
            if me.projects.is_empty() && project.is_none() {
                return account_status(&credentials.instance, &me);
            }
            let selected = project::DirectoryConfig::nearest()?.select(&me, project.as_deref())?;
            if credentials.is_key() {
                api.verify_key(&credentials.access_token, &selected.0.id)
                    .await?;
            }
            selected
        }
        Command::Describe {
            command,
            global,
            schema,
            full,
            ..
        } => {
            return catalog::describe(
                &api,
                &credentials,
                &me,
                project.as_deref(),
                &command,
                global,
                schema.as_deref().or(full.then_some("all")),
            )
            .await;
        }
        Command::Skills(command) => {
            let project = project::DirectoryConfig::nearest()?
                .select(&me, project.as_deref())?
                .0;
            return skills::run(&api, &credentials, &project.id, command, json).await;
        }
        Command::Commands(filter) => {
            return catalog::list(
                &api,
                &credentials,
                &me,
                project.as_deref(),
                scope.as_deref(),
                json,
                &filter,
            )
            .await;
        }
        Command::Login(_) | Command::Logout | Command::Auth(_) => unreachable!("handled above"),
    };
    print_status(
        &credentials.instance,
        &me,
        project,
        project_source,
        json,
        false,
    )
}

fn account_status(instance: &str, me: &Identity) -> Result<()> {
    let profile = profiles::name();
    let storage = profiles::storage(profile, &profiles::Index::current()?);
    print_json(
        &serde_json::json!({"instance":instance,"user":me.user,"project":null,"projects":[],"identity":"oauth","profile":profile,"credential_storage":storage}),
    )
}

fn print_status(
    instance: &str,
    me: &Identity,
    project: &Project,
    project_source: &'static str,
    json: bool,
    login: bool,
) -> Result<()> {
    if output::quiet() {
        return Ok(());
    }
    let binding = if login {
        None
    } else {
        project::DirectoryConfig::nearest()?.binding
    };
    let bound = project_source == "bound";
    let profile = if bound {
        binding
            .as_ref()
            .map(|b| b.profile.as_str())
            .unwrap_or(profiles::name())
    } else {
        profiles::name()
    }
    .to_owned();
    let metadata = profiles::Index::load()?
        .profiles
        .remove(&profile)
        .unwrap_or_default();
    let env = !login && !bound && std::env::var_os("STRAVIA_API_KEY").is_some();
    let status = Status {
        credential_storage: if env {
            "STRAVIA_API_KEY".into()
        } else {
            profiles::storage(&profile, &metadata)
        },
        identity: if env || metadata.project_id.is_some() {
            "project_api_key"
        } else {
            "oauth"
        },
        key_scope: (bound && metadata.project_id.is_some())
            .then_some("Regular project API key (not restricted to tools)"),
        key_id: if env { None } else { metadata.key_id },
        workspace: binding.map(|b| b.anchor),
        profile,
        instance,
        user: &me.user,
        default_project_id: &me.default_project_id,
        project,
        project_source,
        projects: &me.projects,
    };
    if json {
        return print_json(&status);
    }
    if let Some(scope) = status.key_scope {
        writeln!(io::stdout(), "{scope}")
            .map_err(|_| Error::Failed("Cannot write command output."))?;
    }
    let (indent, width) = if login { ("  ", 10) } else { ("", 0) };
    writeln!(
        io::stdout(),
        "{indent}{:<width$} {} ({})\n{indent}{:<width$} {}\n{indent}{:<width$} {:?}",
        "Profile:",
        status.profile,
        status.identity,
        "Storage:",
        status.credential_storage,
        "Workspace:",
        status.workspace
    )
    .map_err(|_| Error::Failed("Cannot write command output."))?;
    if !login {
        for accessible in &me.projects {
            writeln!(
                io::stdout(),
                "Accessible: {} ({})",
                accessible.name.escape_debug(),
                accessible.id.escape_debug()
            )
            .map_err(|_| Error::Failed("Cannot write command output."))?;
        }
    }
    writeln!(
        io::stdout(),
        "{indent}{:<width$} {}\n{indent}{:<width$} {}\n{indent}{:<width$} {} ({})\n{indent}{:<width$} {}",
        "Instance:", status.instance.escape_debug(),
        "User:", status.user,
        "Project:", status.project.name.escape_debug(), status.project.id.escape_debug(),
        "Source:", status.project_source
    )
    .map_err(|_| Error::Failed("Cannot write command output."))
}

fn write_error(
    mut stderr: impl Write,
    value: &serde_json::Value,
    structured: bool,
) -> io::Result<()> {
    if structured {
        return writeln!(stderr, "{value}");
    }
    writeln!(
        stderr,
        "error: {}",
        value["message"].as_str().unwrap_or_default().escape_debug()
    )?;
    for field in [
        "code",
        "field",
        "params",
        "blockers",
        "hint",
        "suggested_cmd",
        "did_you_mean",
    ] {
        if !value[field].is_null() {
            writeln!(stderr, "{field}: {}", value[field])?;
        }
    }
    Ok(())
}

async fn login_cancelled() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        // 在登录 future 首次轮询前接管退出信号，让隐藏输入守卫有机会清理终端。
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
            _ = hangup.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = std::env::args_os().collect::<Vec<_>>();
    let structured = args.iter().any(|a| a == "--json") || !io::stdout().is_terminal();
    let result = async {
        let mut words = args.iter().skip(1).take_while(|a| *a != "--");
        while let Some(a) = words.next() {
            let Some(s) = a.to_str() else { continue };
            if s == "--timeout" || s.starts_with("--timeout=") {
                let n = s
                    .strip_prefix("--timeout=")
                    .or_else(|| words.next()?.to_str())
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|n| *n > 0)
                    .ok_or(Error::Usage("Expected --timeout SECONDS."))?;
                TIMEOUT
                    .set(n)
                    .map_err(|_| Error::Usage("Specify --timeout once."))?;
            }
        }
        if let Some(help) = skills::root_help(&args) {
            return help;
        }
        let Some(root) = catalog::business_root(&args) else {
            let cli = match Cli::try_parse_from(&args) {
                Ok(v) => v,
                Err(e) if !e.use_stderr() => {
                    return e.print().map_err(|_| Error::Failed("Cannot write help."));
                }
                Err(e) => return Err(output::clap_error(&e)),
            };
            return tokio::select! {
                biased;
                signal = login_cancelled() => match signal {
                    Ok(()) => Err(Error::Failed("Login cancelled.")),
                    Err(_) => Err(Error::Failed("Cannot listen for login cancellation.")),
                },
                result = run(cli) => result,
            };
        };
        catalog::run(&args, root).await
    }
    .await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let (code, value) = output::envelope(&error);
            // 终端可能已经挂断；无法写出诊断时仍保留原来的退出码。
            write_error(io::stderr().lock(), &value, structured).ok();
            ExitCode::from(code)
        }
    }
}
