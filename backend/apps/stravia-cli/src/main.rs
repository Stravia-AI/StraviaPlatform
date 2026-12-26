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
mod project;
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

#[derive(clap::Args)]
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
    // 只有实例声明支持的在线工具命令才展示这个目录选择参数。
    #[arg(long, global = true, hide = true, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    scope: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in via browser, Desktop or device code and select a default project.
    Login(browser::Login),
    /// Show your instance, account and project (--project, nearest .stravia.toml, or login).
    Status,
    /// Bind this directory to a project with `project bind ID`.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Discover commands from the signed-in instance and the selected project.
    Commands,
    /// Print a management operation and its schemas.
    Describe {
        #[arg(required = true)]
        command: Vec<String>,
    },
    /// Revoke this login on the instance and delete its local credentials.
    Logout,
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Write project_id to .stravia.toml in this directory, keeping tool preferences.
    Bind {
        /// ID of a project you can access on the signed-in instance.
        #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
        id: String,
        /// Confirm replacing the existing configuration without prompting.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone)]
enum Error {
    Usage(&'static str),
    LoginRequired,
    Denied,
    ProjectDenied,
    ToolDisabled,
    ToolFailed(String),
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
    default_project_id: String,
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
    serde_json::to_writer(&mut out, value).map_err(|_| failed())?;
    writeln!(out).map_err(|_| failed())
}

async fn run(cli: Cli) -> Result<()> {
    let Options {
        json: explicit_json,
        text,
        project,
        scope,
        read_only: _,
    } = cli.options;
    if scope.is_some() && !matches!(cli.command, Command::Commands) {
        return Err(Error::Usage("--scope requires a tool command or commands."));
    }
    if project.is_some()
        && !matches!(
            cli.command,
            Command::Status | Command::Commands | Command::Describe { .. }
        )
    {
        return Err(Error::Usage("--project requires a project-scoped command."));
    }
    let json = explicit_json || (!text && !io::stdout().is_terminal());
    if let Command::Login(login) = &cli.command {
        let ui = login_ui::LoginUi::new(explicit_json);
        let api = api::Api::new(&login.instance)?;
        let pending = credentials::PendingLogin::begin()?;
        let credentials = api.login(login, ui).await?;
        let me = api.identity(&credentials.access_token).await?;
        let (project, source) = project::DirectoryConfig::default().select(&me, None)?;
        pending.finish(&api, &credentials).await?;
        ui.success(&credentials.instance, json);
        return print_status(&credentials.instance, &me, project, source, json, true);
    }
    if matches!(cli.command, Command::Logout) {
        let instance = credentials::Credentials::logout().await?;
        if json {
            return print_json(&serde_json::json!({"instance": instance, "logged_out": true}));
        }
        return writeln!(io::stdout(), "Signed out of {}.", instance.escape_debug())
            .map_err(|_| Error::Failed("Cannot write command output."));
    }
    let (api, credentials, me) = credentials::Credentials::resume().await?;
    let (project, project_source) = match cli.command {
        Command::Project(ProjectCommand::Bind { id, yes }) => {
            let (project, _) = project::DirectoryConfig::default().select(&me, Some(&id))?;
            project::bind(&credentials.instance, project, yes)?;
            (project, "directory")
        }
        Command::Status => project::DirectoryConfig::nearest()?.select(&me, project.as_deref())?,
        Command::Describe { command } => {
            return catalog::describe(&api, &credentials, &me, project.as_deref(), &command).await;
        }
        Command::Commands => {
            return catalog::list(
                &api,
                &credentials,
                &me,
                project.as_deref(),
                scope.as_deref(),
                json,
            )
            .await;
        }
        Command::Login(_) | Command::Logout => unreachable!("handled above"),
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

fn print_status(
    instance: &str,
    me: &Identity,
    project: &Project,
    project_source: &'static str,
    json: bool,
    login: bool,
) -> Result<()> {
    let status = Status {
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
    let (indent, width) = if login { ("  ", 9) } else { ("", 0) };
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
    let remote = catalog::business_root(&args);
    let cli = remote.is_none().then(|| Cli::parse_from(&args));
    let login = cli
        .as_ref()
        .filter(|cli| matches!(cli.command, Command::Login(_)))
        .map(|cli| cli.options.json);
    let result = tokio::select! {
        biased;
        signal = login_cancelled(), if login.is_some() => match signal {
            Ok(()) => Err(Error::Failed("Login cancelled.")),
            Err(_) => Err(Error::Failed("Cannot listen for login cancellation.")),
        },
        result = async {
            match cli {
                Some(cli) => run(cli).await,
                None => catalog::run(&args, remote.expect("business command")).await,
            }
        } => result,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let (code, message) = match &error {
                Error::Usage(message) => (2, *message),
                Error::LoginRequired => {
                    (3, "Not signed in or session expired. Run `stravia login`.")
                }
                Error::Denied => (4, "Access denied."),
                Error::ProjectDenied => (4, "Project not found or access denied."),
                Error::ToolDisabled => (4, "Tool disabled locally. Check [tools] preferences."),
                Error::Management(code, message) => (*code, message.as_str()),
                Error::ToolFailed(message) => (1, message.as_str()),
                Error::Failed(message) => (1, *message),
            };
            if let Some(explicit_json) = login {
                login_ui::LoginUi::new(explicit_json).error(message);
            } else {
                eprintln!("error: {message}");
            }
            ExitCode::from(code)
        }
    }
}
