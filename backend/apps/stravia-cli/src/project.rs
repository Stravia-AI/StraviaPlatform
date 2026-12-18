//! 目录配置只影响本次项目选择与工具偏好，不参与实例和凭据解析。
use crate::{Error, Identity, Project, Result, credentials};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, ErrorKind, IsTerminal, Read, Write},
    path::Path,
};

const FILE: &str = ".stravia.toml";
const MAX_BYTES: usize = 64 * 1024;
const READ_ERROR: Error =
    Error::Failed("Cannot read .stravia.toml or determine its search boundary.");
const INVALID: Error = Error::Failed("Invalid .stravia.toml project configuration.");

/// 最近一份目录配置；缺失的字段不从父级继承。
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectoryConfig {
    project_id: Option<toml::Spanned<String>>,
    #[serde(default)]
    tools: BTreeMap<String, bool>,
}

impl DirectoryConfig {
    /// 只在实例当前可读的项目中匹配一次，目标失效时不能尝试低优先级项目。
    pub(super) fn select<'a>(
        &self,
        me: &'a Identity,
        explicit: Option<&str>,
    ) -> Result<(&'a Project, &'static str)> {
        let (id, source) = match (explicit, &self.project_id) {
            (Some(id), _) => (id, "explicit"),
            (None, Some(id)) => (id.get_ref().as_str(), "directory"),
            (None, None) => (me.default_project_id.as_str(), "login"),
        };
        let project = me
            .projects
            .iter()
            .find(|p| p.id == id)
            .ok_or(Error::ProjectDenied)?;
        Ok((project, source))
    }

    /// 只合并用户偏好和最近一份目录偏好，后者逐项覆盖。全局文件不能选择项目。
    pub(super) fn tool_preferences(self) -> Result<BTreeMap<String, bool>> {
        const BAD_CONFIG: Error =
            Error::Failed("Cannot read valid tool preferences from ~/.stravia-cli/config.toml.");
        let path = credentials::directory()?.join("config.toml");
        let Some(source) = Self::read(&path).map_err(|_| BAD_CONFIG)? else {
            return Ok(self.tools);
        };
        let mut global = Self::parse(&source).map_err(|_| BAD_CONFIG)?;
        if global.project_id.is_some() {
            return Err(BAD_CONFIG);
        }
        global.tools.extend(self.tools);
        Ok(global.tools)
    }

    fn read(path: &Path) -> Result<Option<String>> {
        let (file, size) = match crate::open_regular_file(path) {
            Ok(info) => info,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(READ_ERROR),
        };
        if size > MAX_BYTES as u64 {
            return Err(INVALID);
        }
        let mut source = String::with_capacity(size as usize);
        file.take((MAX_BYTES + 1) as u64)
            .read_to_string(&mut source)
            .map_err(|_| READ_ERROR)?;
        if source.len() > MAX_BYTES {
            return Err(INVALID);
        }
        Ok(Some(source))
    }

    fn parse(source: &str) -> Result<Self> {
        // TOML 错误包含源文本，不能回显可能误放的凭据。
        let config: Self = toml::from_str(source).map_err(|_| INVALID)?;
        if config
            .project_id
            .as_ref()
            .is_some_and(|id| id.get_ref().trim().is_empty())
            || config.tools.keys().any(|key| key.trim().is_empty())
        {
            return Err(INVALID);
        }
        Ok(config)
    }

    /// 检查边界目录自身；找不到配置时返回空配置，读取或解析失败不再向上查找。
    pub(super) fn nearest() -> Result<Self> {
        let cwd = env::current_dir()
            .and_then(fs::canonicalize)
            .map_err(|_| READ_ERROR)?;
        let home = credentials::home()?
            .canonicalize()
            .map_err(|_| READ_ERROR)?;
        for dir in cwd.ancestors() {
            if let Some(source) = Self::read(&dir.join(FILE))? {
                return Self::parse(&source);
            }
            if dir == home {
                break;
            }
            // 普通仓库、worktree 的 .git 文件及损坏的链接都界定仓库边界。
            match dir.join(".git").symlink_metadata() {
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(_) => return Err(READ_ERROR),
            }
        }
        Ok(Self::default())
    }
}

fn confirm(instance: &str, project: &Project) -> Result<()> {
    if !io::stdin().is_terminal() {
        return Err(Error::Failed(
            ".stravia.toml exists. Pass --yes to overwrite it.",
        ));
    }
    eprintln!(
        "Replace the project in .stravia.toml with {} ({}) on {}? [y/N]",
        project.name.escape_debug(),
        project.id.escape_debug(),
        instance.escape_debug()
    );
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|_| Error::Failed("Cannot read confirmation."))?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Err(Error::Failed("Binding cancelled."));
    }
    Ok(())
}

/// 仅将已核准的项目 ID 绑定到当前目录。覆盖前需确认；配置无效或写入失败不改原文件。
pub(super) fn bind(instance: &str, project: &Project, yes: bool) -> Result<()> {
    let dir = Path::new(".");
    let path = dir.join(FILE);
    let existing = DirectoryConfig::read(&path)?;
    let overwrite = existing.is_some();
    let mut source = existing.unwrap_or_default();
    let config = DirectoryConfig::parse(&source)?;
    if overwrite && !yes {
        confirm(instance, project)?;
        if DirectoryConfig::read(&path)?.as_ref() != Some(&source) {
            return Err(Error::Failed(".stravia.toml changed during confirmation."));
        }
    }
    // 仅替换值对应的字节范围，保留注释和工具偏好，不复制父目录配置。
    let value = toml::Value::String(project.id.clone()).to_string();
    if let Some(id) = config.project_id {
        source.replace_range(id.span(), &value);
    } else {
        let start = usize::from(source.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
        source.insert_str(start, &format!("project_id = {value}\n"));
    }
    if source.len() > MAX_BYTES {
        return Err(Error::Failed("Binding would make .stravia.toml too large."));
    }
    let failed = |_| Error::Failed("Cannot write .stravia.toml.");
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
    file.write_all(source.as_bytes()).map_err(failed)?;
    file.as_file().sync_all().map_err(failed)?;
    if overwrite {
        file.persist(FILE)
    } else {
        file.persist_noclobber(FILE)
    }
    .map_err(|error| failed(error.error))?;
    Ok(())
}
