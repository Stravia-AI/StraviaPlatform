//! 绑定只写本机私有索引。仓库内容不提供服务器地址、令牌或工具偏好。
use crate::{
    Error, Identity, Project, Result,
    api::Api,
    credentials::{self, Credentials, Locked},
    profiles::{self, Index, Profile},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    env,
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub anchor: PathBuf,
    pub local: bool,
    pub project_id: String,
    pub profile: String,
    pub instance: String,
}
#[derive(Default)]
pub struct DirectoryConfig {
    pub binding: Option<Binding>,
}

struct Workspace {
    cwd: PathBuf,
    common: Option<PathBuf>,
    root: Option<PathBuf>,
}
const BAD: Error = Error::Failed("Cannot resolve the workspace directory.");
impl Workspace {
    fn at(path: &Path) -> Result<Self> {
        let cwd = path.canonicalize().map_err(|_| BAD)?;
        let git = |arg: &str| -> Result<Option<PathBuf>> {
            let output = match Command::new("git")
                .current_dir(&cwd)
                .args(["rev-parse", "--path-format=absolute", arg])
                .output()
            {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(BAD),
            };
            if !output.status.success() {
                return Ok(None);
            }
            let p = String::from_utf8(output.stdout).map_err(|_| BAD)?;
            Ok(Some(
                cwd.join(p.trim_end_matches(['\r', '\n']))
                    .canonicalize()
                    .map_err(|_| BAD)?,
            ))
        };
        let common = git("--git-common-dir")?;
        let root = if common.is_some() {
            git("--show-toplevel")?
        } else {
            None
        };
        Ok(Self { cwd, common, root })
    }
    fn anchor(&self, local: bool) -> PathBuf {
        if local { &self.root } else { &self.common }
            .as_ref()
            .unwrap_or(&self.cwd)
            .clone()
    }
    fn lookup(&self, bindings: &[Binding]) -> DirectoryConfig {
        let binding = bindings
            .iter()
            .filter(|b| {
                self.cwd.starts_with(&b.anchor)
                    || (!b.local && Some(&b.anchor) == self.common.as_ref())
            })
            .max_by_key(|b| {
                let shared = Some(&b.anchor) == self.common.as_ref();
                let anchor = if shared {
                    self.root.as_ref().unwrap_or(&self.cwd)
                } else {
                    &b.anchor
                };
                (anchor.components().count(), b.local, shared)
            })
            .cloned();
        DirectoryConfig { binding }
    }
}
impl DirectoryConfig {
    pub fn nearest() -> Result<Self> {
        let index = Index::load()?;
        if index.bindings.is_empty() {
            return Ok(Self::default());
        }
        Ok(Workspace::at(&env::current_dir().map_err(|_| BAD)?)?.lookup(&index.bindings))
    }
    pub fn select<'a>(
        &self,
        me: &'a Identity,
        explicit: Option<&str>,
    ) -> Result<(&'a Project, &'static str)> {
        let binding = self
            .binding
            .as_ref()
            .filter(|b| b.profile == profiles::name());
        let (id, source) = match (explicit, binding) {
            (Some(id), _) => (id, "explicit"),
            (None, Some(b)) => (
                b.project_id.as_str(),
                if b.local { "local" } else { "workspace" },
            ),
            (None, None) => (me.default_project_id.as_str(), "login"),
        };
        me.projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p, source))
            .ok_or(Error::ProjectDenied)
    }
    pub fn tool_preferences(self) -> Result<BTreeMap<String, bool>> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            #[serde(default)]
            tools: BTreeMap<String, bool>,
        }
        const BAD_CONFIG: Error =
            Error::Failed("Cannot read valid tool preferences from ~/.stravia-cli/config.toml.");
        let path = credentials::directory()?.join("config.toml");
        let (file, _) = match crate::open_regular_file(&path) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(_) => return Err(BAD_CONFIG),
        };
        let mut s = String::new();
        file.take(65537)
            .read_to_string(&mut s)
            .map_err(|_| BAD_CONFIG)?;
        if s.len() > 65536 {
            return Err(BAD_CONFIG);
        }
        let cfg: Config = toml::from_str(&s).map_err(|_| BAD_CONFIG)?;
        if cfg
            .tools
            .keys()
            .any(|k| k.trim().is_empty() || k.chars().any(char::is_control))
        {
            return Err(BAD_CONFIG);
        }
        Ok(cfg.tools)
    }
}
#[derive(clap::Args)]
#[group(multiple = true)]
pub struct Bind {
    /// Existing project ID (or use --project ID).
    pub id: Option<String>,
    /// Only this worktree or directory.
    #[arg(long)]
    local: bool,
    /// Issue a regular project API key (not restricted to tools). Requires --yes without a TTY.
    #[arg(long, group = "key_mode")]
    create_key: bool,
    /// Read an existing key from stdin or a hidden prompt.
    #[arg(long, alias = "api-key-stdin", group = "key_mode")]
    with_key: bool,
    /// Use the signed-in profile without issuing a key.
    #[arg(long, group = "key_mode")]
    no_key: bool,
    /// Replace the current binding without prompting.
    #[arg(long)]
    yes: bool,
}
fn prompt(label: &str) -> Result<String> {
    eprintln!("{label}");
    let mut s = String::new();
    if io::stdin().read_line(&mut s).map_err(|_| BAD)? == 0 {
        return Err(Error::Usage("Cancelled."));
    }
    Ok(s.trim().into())
}
const EXAMPLE: Error = Error::Usage(
    "Choose an existing project and credential mode, e.g. stravia init --project ID --no-key.",
);
impl Bind {
    pub fn check(&self, project: Option<&str>) -> Result<()> {
        if self.create_key && !self.yes && !io::stdin().is_terminal() {
            return Err(Error::Usage(
                "Pass --yes to issue a regular project API key (not restricted to tools).",
            ));
        }
        if self.id.is_some() && project.is_some()
            || !io::stdin().is_terminal()
                && (self.id.is_none() && project.is_none()
                    || !(self.create_key || self.no_key || self.with_key))
        {
            return Err(EXAMPLE);
        }
        Ok(())
    }
    fn choose<'a>(&self, me: &'a Identity, explicit: Option<&str>) -> Result<&'a Project> {
        if let Some(id) = explicit.or(self.id.as_deref()) {
            return DirectoryConfig::default()
                .select(me, Some(id))
                .map(|(p, _)| p);
        }
        let search = prompt("Search existing projects (Enter for all):")?.to_lowercase();
        let matches = me
            .projects
            .iter()
            .filter(|p| {
                p.name.to_lowercase().contains(&search) || p.id.to_lowercase().contains(&search)
            })
            .collect::<Vec<_>>();
        if matches.is_empty() {
            return Err(Error::Usage("No matching accessible project."));
        }
        for p in &matches {
            eprintln!("{} ({})", p.name.escape_debug(), p.id.escape_debug());
        }
        let id = prompt("Enter project ID:")?;
        matches.into_iter().find(|p| p.id == id).ok_or(EXAMPLE)
    }
    pub async fn apply<'a>(
        &self,
        api: &Api,
        credentials: &Credentials,
        me: &'a Identity,
        explicit: Option<&str>,
        read_only: bool,
    ) -> Result<&'a Project> {
        let project = self.choose(me, explicit)?;
        let ws = Workspace::at(&env::current_dir().map_err(|_| BAD)?)?;
        let tty = io::stdin().is_terminal();
        let local = self.local
            || tty
                && ws.common.is_some()
                && match prompt("Bind main workspace including all Git worktrees? [Y/local]")?
                    .as_str()
                {
                    "" | "Y" | "y" => false,
                    "local" => true,
                    _ => return Err(EXAMPLE),
                };
        let anchor = ws.anchor(local);
        let previous = Index::load()?
            .bindings
            .into_iter()
            .find(|b| b.anchor == anchor && b.local == local);
        if previous.is_some()
            && !self.yes
            && (!tty
                || prompt(&format!(
                    "Replace binding for {:?} with {} on {}? [y/N]",
                    anchor,
                    project.id.escape_debug(),
                    credentials.instance.escape_debug()
                ))? != "y")
        {
            return Err(Error::Usage("Pass --yes to replace this binding."));
        }
        let mode = if self.create_key {
            "1".into()
        } else if self.with_key {
            "2".into()
        } else if self.no_key {
            "3".into()
        } else {
            prompt(
                "1: Issue a regular project API key (not tools-only)\n2: Use an existing API key\n3: Use current login",
            )?
        };
        let mut profile = profiles::name().to_owned();
        if mode != "3" {
            if credentials.is_key() {
                return Err(Error::Usage(
                    "Sign in via OAuth before binding a different key.",
                ));
            }
            let query = [("project_id", project.id.as_str())];
            let (key, key_id) = match mode.as_str() {
                "1" => {
                    if read_only {
                        return Err(Error::Usage("Key creation blocked by --read-only."));
                    }
                    if tty
                        && prompt(
                            "Issue a regular project API key (not restricted to tools)? [y/N]",
                        )? != "y"
                    {
                        return Err(Error::Usage("Cancelled."));
                    }
                    let request = api
                        .admin_request(reqwest::Method::POST, &["api-keys"], query.into_iter())?
                        .0
                        .json(&json!({"name":"Stravia CLI workspace","project_id":project.id}));
                    let token = credentials.confirmed_token(api, tty).await?;
                    let response = api.issue_key(request, &token).await?;
                    let data = &response["data"];
                    let invalid = Error::Management(
                        6,
                        "Invalid issued key. Inspect project API keys.".into(),
                    );
                    if data["project_id"] != project.id {
                        return Err(invalid);
                    }
                    (
                        data["key"].as_str().ok_or(invalid.clone())?.into(),
                        Some(data["id"].as_str().ok_or(invalid)?.to_owned()),
                    )
                }
                "2" => {
                    if tty {
                        let request = api
                            .admin_request(reqwest::Method::GET, &["api-keys"], query.into_iter())?
                            .0;
                        let list = api.control(request, &credentials.access_token).await?;
                        let items = list["data"]["items"].as_array().ok_or(BAD)?;
                        for item in items {
                            eprintln!("{} ({})", item["name"], item["id"]);
                        }
                        let selected = prompt(
                            "Select a listed key ID (CLI can validate project membership only):",
                        )?;
                        if !items.iter().any(|item| item["id"] == selected) {
                            return Err(Error::Usage("Unknown key ID."));
                        }
                    }
                    (crate::browser::paste::key().await?, None)
                }
                _ => return Err(EXAMPLE),
            };
            profile = format!("workspace-{:016x}", rand::random::<u64>());
            let stored = save_key(
                api,
                &profile,
                &credentials.instance,
                &project.id,
                key,
                key_id,
            )
            .await;
            if mode == "1" && stored.is_err() {
                return Err(Error::Management(
                    6,
                    "Key created but storage failed. Inspect and revoke the workspace key.".into(),
                ));
            }
            stored?;
        } else if credentials.is_key() {
            api.verify_key(&credentials.access_token, &project.id)
                .await?;
        }
        Index::update(|index| {
            if index
                .bindings
                .iter()
                .find(|b| b.anchor == anchor && b.local == local)
                != previous.as_ref()
            {
                return Err(Error::Failed(
                    "Binding changed during confirmation. Check stravia status.",
                ));
            }
            index
                .bindings
                .retain(|b| b.anchor != anchor || b.local != local);
            index.bindings.push(Binding {
                anchor,
                local,
                project_id: project.id.clone(),
                instance: credentials.instance.clone(),
                profile,
            });
            Ok(())
        })?;
        Ok(project)
    }
}
pub async fn save_key(
    api: &Api,
    target: &str,
    instance: &str,
    project: &str,
    key: String,
    key_id: Option<String>,
) -> Result<()> {
    api.verify_key(&key, project).await?;
    profiles::save(
        &Locked::acquire()?,
        target,
        &Credentials::key(instance.into(), key),
        Profile {
            project_id: Some(project.into()),
            key_id,
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linked_worktrees_share_and_override() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        let linked = d.path().join("linked");
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(d.path())
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        git(&["init", "repo"]);
        git(&[
            "-C",
            "repo",
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@invalid",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        git(&["-C", "repo", "worktree", "add", "../linked"]);
        let main = Workspace::at(&root).unwrap();
        let work = Workspace::at(&linked).unwrap();
        assert!(main.common.is_some());
        assert_eq!(main.common, work.common);
        let bind = |anchor, local, id: &str| Binding {
            anchor,
            local,
            project_id: id.into(),
            instance: String::new(),
            profile: "default".into(),
        };
        let mut rows = vec![bind(main.anchor(false), false, "main")];
        assert_eq!(work.lookup(&rows).binding.unwrap().project_id, "main");
        rows.push(bind(work.anchor(true), true, "local"));
        assert_eq!(work.lookup(&rows).binding.unwrap().project_id, "local");
        assert_eq!(main.lookup(&rows).binding.unwrap().project_id, "main");
        let child = d.path().join("a/b");
        std::fs::create_dir_all(&child).unwrap();
        rows.push(bind(d.path().canonicalize().unwrap(), true, "outer"));
        assert_eq!(main.lookup(&rows).binding.unwrap().project_id, "main");
        rows.push(bind(
            child.parent().unwrap().canonicalize().unwrap(),
            false,
            "inner",
        ));
        assert_eq!(
            Workspace::at(&child)
                .unwrap()
                .lookup(&rows)
                .binding
                .unwrap()
                .project_id,
            "inner"
        );
        assert_eq!(std::fs::read_dir(&child).unwrap().count(), 0);
    }
}
