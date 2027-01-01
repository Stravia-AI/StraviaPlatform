//! 技能目录始终来自当前项目授权；帮助探测不续期、不信任离线缓存。
use crate::{
    Cli, Error, Options, Result, api::Api, catalog, credentials::Credentials, output, print_json,
    profiles, project::DirectoryConfig,
};
use clap::{CommandFactory, Parser, Subcommand};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};
use stravia_web_access_contract::{
    read_path::{valid_skill_path, valid_skill_slug},
    skills::{SkillAuthKind, SkillCliMeta, SystemSkillDirectory},
};

mod pull;

#[derive(Subcommand)]
pub(super) enum Command {
    /// List visible skills.
    List,
    /// Read SKILL.md or a relative file.
    Show { slug: String, path: Option<String> },
    /// Update changed files under DIR/<slug>/ without following links.
    Pull {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        slug: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        dir: PathBuf,
    },
}

const INVALID: Error = Error::Failed("Invalid skill directory.");
const MISSING: Error = Error::Failed("Skill or file unavailable.");

fn builtin() -> [(SkillCliMeta, &'static str); 5] {
    use SkillAuthKind::{OAuth, Project};
    macro_rules! skill {
        ($name:literal, $kind:expr, $($scope:literal),+) => {{
            let doc = include_str!(concat!("../../../../.agents/skills/stravia-cli-", $name, "/SKILL.md"));
            let description = doc.lines()
                .find_map(|line| line.strip_prefix("description: "))
                .expect("built-in skill description");
            let meta = SkillCliMeta {
                slug: concat!("stravia-cli-", $name).into(),
                description: description.into(),
                auth_kind: $kind,
                required_scopes: vec![$($scope.into()),+],
            };
            (meta, doc)
        }}
    }
    [
        skill!("workspace", Project, "project"),
        skill!("tools", Project, "tools list", "tools call", "read"),
        skill!("stats", OAuth, "stats overview", "stats series"),
        skill!("providers", OAuth, "provider list", "provider model-list"),
        skill!(
            "diagnostics",
            OAuth,
            "logs platform-errors",
            "logs platform-error-bundle"
        ),
    ]
}

struct Access {
    key: bool,
    scopes: HashSet<String>,
}
impl Access {
    fn allows(&self, meta: &SkillCliMeta) -> bool {
        (!self.key || meta.auth_kind == SkillAuthKind::Project)
            && meta
                .required_scopes
                .iter()
                .all(|scope| self.scopes.contains(scope))
    }
    fn filter(&self, mut skills: Vec<SkillCliMeta>) -> Result<Vec<SkillCliMeta>> {
        skills.retain(|meta| self.allows(meta));
        let mut seen = HashSet::new();
        for meta in &skills {
            if !valid_skill_slug(&meta.slug)
                || !seen.insert(&meta.slug)
                || meta.description.chars().any(char::is_control)
            {
                return Err(INVALID);
            }
        }
        Ok(skills)
    }
}

struct Directory<'a> {
    api: &'a Api,
    credentials: &'a Credentials,
    project: &'a str,
    access: Access,
    external: bool,
    skills: Vec<SkillCliMeta>,
}
impl<'a> Directory<'a> {
    async fn load(api: &'a Api, credentials: &'a Credentials, project: &'a str) -> Result<Self> {
        let (remote, scopes) = tokio::join!(
            api.skills(&credentials.access_token, project, None),
            catalog::skill_scopes(api, credentials, project)
        );
        let scopes = scopes?;
        // 技能路由与工具目录共用门禁。仅两者均拒绝的 OAuth 身份可回退到管理目录；
        // 单独拒绝技能目录、跨项目 Key 和网络错误不能触发回退。
        let remote = match remote {
            Err(Error::Denied) if !credentials.is_key() && !scopes.contains("project") => None,
            other => other?,
        };
        let access = Access {
            key: credentials.is_key(),
            scopes,
        };
        let external = remote.is_some();
        let skills = access.filter(remote.map_or_else(
            || builtin().into_iter().map(|(m, _)| m).collect(),
            |d| d.skills,
        ))?;
        Ok(Self {
            api,
            credentials,
            project,
            access,
            external,
            skills,
        })
    }
    async fn files(&self, slug: &str) -> Result<BTreeMap<String, String>> {
        if !self.skills.iter().any(|m| m.slug == slug) {
            return Err(MISSING);
        }
        if !self.external {
            let (_, doc) = builtin()
                .into_iter()
                .find(|(m, _)| m.slug == slug)
                .ok_or(MISSING)?;
            return Ok([("SKILL.md".into(), doc.to_owned())].into());
        }
        let SystemSkillDirectory { skills, files } = self
            .api
            .skills(&self.credentials.access_token, self.project, Some(slug))
            .await?
            .ok_or(MISSING)?;
        if !matches!(skills.as_slice(),[meta] if meta.slug==slug && self.access.allows(meta)) {
            return Err(MISSING);
        }
        if !files.contains_key("SKILL.md") || !files.keys().all(|p| valid_skill_path(p)) {
            return Err(INVALID);
        }
        Ok(files)
    }
}

pub(super) async fn run(
    api: &Api,
    credentials: &Credentials,
    project: &str,
    command: Command,
    json: bool,
) -> Result<()> {
    let dir = Directory::load(api, credentials, project).await?;
    let failed = |_| Error::Failed("Cannot write skill output.");
    match command {
        Command::List if json => print_json(&dir.skills),
        Command::List => {
            if !output::quiet() {
                for m in dir.skills {
                    writeln!(io::stdout().lock(), "{}\t{}", m.slug, m.description)
                        .map_err(failed)?;
                }
            }
            Ok(())
        }
        Command::Show { slug, path } => {
            let path = path.as_deref().unwrap_or("SKILL.md");
            let files = dir.files(&slug).await?;
            let text = files.get(path).ok_or(MISSING)?;
            if json {
                return print_json(
                    &serde_json::json!({"slug":slug,"path":path,"content":text,"files":files.keys().collect::<Vec<_>>()}),
                );
            }
            if !output::quiet() {
                let safe: String = text
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect();
                writeln!(io::stdout().lock(), "{safe}").map_err(failed)?;
            }
            Ok(())
        }
        Command::Pull {
            slug, dir: root, ..
        } => {
            let slugs = slug.as_deref().map_or_else(
                || {
                    dir.skills
                        .iter()
                        .map(|m| m.slug.as_str())
                        .collect::<Vec<_>>()
                },
                |s| vec![s],
            );
            let root = pull::Root::open(&root)?;
            let mut changed = 0;
            for slug in slugs {
                let files = dir.files(slug).await?;
                changed += root.install(slug, &files)?;
            }
            if json {
                return print_json(&serde_json::json!({"changed":changed}));
            }
            if !output::quiet() {
                writeln!(io::stdout().lock(), "Updated {changed} files.").map_err(failed)?;
            }
            Ok(())
        }
    }
}

#[derive(Parser)]
#[command(disable_help_flag = true)]
struct RootHelp {
    #[command(flatten)]
    options: Options,
    #[arg(short, long)]
    help: bool,
    #[arg(value_parser=["help"])]
    word: Option<String>,
}

async fn hints(options: Options) -> Result<Vec<SkillCliMeta>> {
    profiles::select(options.profile.as_deref(), true)?;
    let explicit = options.project.as_deref();
    let (api, credentials, me) = Credentials::resolve(explicit, true, false).await?;
    let project = DirectoryConfig::nearest()?.select(&me, explicit)?.0;
    Ok(Directory::load(&api, &credentials, &project.id)
        .await?
        .skills)
}

fn hint_text(result: Result<Vec<SkillCliMeta>>) -> String {
    match result {
        Ok(skills) if !skills.is_empty() => {
            let names = skills.into_iter().map(|m| m.slug).collect::<Vec<_>>().join(", ");
            format!("Available skills: {names}. Run `stravia skills list`.")
        }
        Ok(_) => "Run `stravia commands` to discover live commands.".into(),
        Err(_) => "Sign in with `stravia auth login` or check your connection. After login, run `stravia commands`.".into(),
    }
}

pub(super) fn root_help(args: &[OsString]) -> Option<Result<()>> {
    let request = RootHelp::try_parse_from(args).ok()?;
    // 文件锁、系统凭据服务和 DNS 均可能阻塞，用独立线程限制帮助总等待时间。
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let result = std::thread::Builder::new()
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| Error::LoginRequired)
                .and_then(|rt| rt.block_on(hints(request.options)));
            let _ = tx.send(result);
        })
        .ok()
        .and_then(|_| rx.recv_timeout(Duration::from_millis(600)).ok())
        .unwrap_or(Err(Error::LoginRequired));
    Some(
        Cli::command()
            .after_help(hint_text(result))
            .print_long_help()
            .map_err(|_| Error::Failed("Cannot write help.")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn root_forms_hide_restricted_skills_without_live_permissions() {
        for args in [
            vec!["stravia"],
            vec!["stravia", "--help"],
            vec!["stravia", "help"],
        ] {
            assert!(RootHelp::try_parse_from(args).is_ok());
        }
        assert!(RootHelp::try_parse_from(["stravia", "skills", "list"]).is_err());
        for err in [Error::LoginRequired, Error::Failed("offline")] {
            let text = hint_text(Err(err));
            assert!(text.contains("auth login"));
            assert!(!text.contains("stravia-cli-"));
        }
    }
    #[test]
    fn live_project_key_and_oauth_hints_obey_command_permissions() {
        let all: Vec<_> = builtin().into_iter().map(|(m, _)| m).collect();
        let scopes = all.iter().flat_map(|m| m.required_scopes.clone()).collect();
        let mut access = Access { key: true, scopes };
        let project = hint_text(access.filter(all.clone()));
        for m in &all {
            assert_eq!(
                project.contains(&m.slug),
                m.auth_kind == SkillAuthKind::Project
            );
        }
        access.key = false;
        let admin = hint_text(access.filter(all.clone()));
        for m in &all {
            assert!(admin.contains(&m.slug));
        }
        access.scopes.remove("provider list");
        access.scopes.remove("read");
        let restricted = hint_text(access.filter(all));
        assert!(!restricted.contains("stravia-cli-providers"));
        assert!(!restricted.contains("stravia-cli-tools"));
    }
}
