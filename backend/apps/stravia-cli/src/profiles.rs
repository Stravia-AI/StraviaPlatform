//! 非秘密档案索引、工作区映射与凭据分开保存，共用现有会话锁。
use crate::{
    Error, Result,
    credentials::{self, Credentials, Locked},
    project::Binding,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    process::{Command, Stdio},
    sync::OnceLock,
};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Index {
    pub active: String,
    pub profiles: BTreeMap<String, Profile>,
    pub bindings: Vec<Binding>,
}
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Profile {
    pub instance: String,
    pub project_id: Option<String>,
    pub key_id: Option<String>,
    pub keyring: bool,
}
const BAD: Error =
    Error::Failed("Cannot read private profiles.json. Check permissions and contents.");
static SELECTED: OnceLock<String> = OnceLock::new();
pub fn name() -> &'static str {
    SELECTED.get().map_or("default", String::as_str)
}
pub fn validate(s: &str) -> Result<()> {
    if !crate::catalog::segment(s) {
        return Err(Error::Usage(
            "Expected a profile name using letters, digits, - or _.",
        ));
    }
    Ok(())
}
pub fn select(explicit: Option<&str>, workspace: bool) -> Result<()> {
    let index = Index::load()?;
    let requested = explicit.map(str::to_owned).or_else(|| {
        std::env::var("STRAVIA_PROFILE")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let bound = if workspace && requested.is_none() {
        let binding = crate::project::DirectoryConfig::nearest()?.binding;
        if let Some(b) = &binding
            && let Some(p) = index.profiles.get(&b.profile)
            && p.instance != b.instance
        {
            return Err(Error::Usage(
                "The workspace profile changed instance. Rebind with stravia init.",
            ));
        }
        binding.map(|b| b.profile)
    } else {
        None
    };
    let selected = requested.or(bound).unwrap_or_else(|| {
        if index.active.is_empty() {
            "default".into()
        } else {
            index.active
        }
    });
    validate(&selected)?;
    SELECTED.set(selected).map_err(|_| BAD)
}
pub fn filename(name: &str) -> String {
    if name == "default" {
        "credentials.json".into()
    } else {
        format!("credentials-{name}.json")
    }
}
impl Index {
    pub fn load() -> Result<Self> {
        let dir = credentials::directory()?;
        let path = dir.join("profiles.json");
        if !path.try_exists().map_err(|_| BAD)? {
            return Ok(Self::default());
        }
        credentials::check(&dir, true)?;
        credentials::check(&path, false)?;
        serde_json::from_reader(std::fs::File::open(path).map_err(|_| BAD)?).map_err(|_| BAD)
    }
    pub fn update(change: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let lock = Locked::acquire()?;
        let mut index = Self::load()?;
        change(&mut index)?;
        lock.write("profiles.json", &index)
    }
    pub fn current() -> Result<Profile> {
        Ok(Self::load()?.profiles.remove(name()).unwrap_or_default())
    }
    pub fn switch(target: &str) -> Result<()> {
        validate(target)?;
        Self::update(|i| {
            if !i.profiles.contains_key(target) {
                return Err(Error::Usage(
                    "Unknown profile. Run stravia auth login --profile NAME.",
                ));
            }
            i.active = target.into();
            Ok(())
        })
    }
}

// Secret Service 只通过 stdin 接收明文；无图形会话或缺少工具时使用私有文件。
fn keyring(action: &str, profile: &str, secret: Option<&Credentials>) -> Result<Vec<u8>> {
    if !cfg!(target_os = "linux")
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        || (std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none())
    {
        return Err(BAD);
    }
    let mut cmd = Command::new("secret-tool");
    cmd.env_remove("STRAVIA_API_KEY");
    cmd.arg(action);
    if secret.is_some() {
        cmd.arg("--label=Stravia CLI");
    }
    let mut child = cmd
        .args(["service", "stravia-cli", "profile", profile, "home"])
        .arg(credentials::home()?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| BAD)?;
    let mut pipe = child.stdin.take().ok_or(BAD)?;
    let written = secret
        .map(|s| serde_json::to_writer(&mut pipe, s))
        .transpose();
    drop(pipe);
    let out = child.wait_with_output().map_err(|_| BAD)?;
    written.map_err(|_| BAD)?;
    if !out.status.success() {
        return Err(BAD);
    }
    Ok(out.stdout)
}
pub fn lookup() -> Result<Credentials> {
    serde_json::from_slice(&keyring("lookup", name(), None)?).map_err(|_| BAD)
}
pub fn remove(lock: &Locked) -> Result<()> {
    let mut index = Index::load()?;
    if index.profiles.remove(name()).is_some_and(|p| p.keyring) {
        keyring("clear", name(), None)?;
    } else {
        lock.remove_file()?;
    }
    index.bindings.retain(|b| b.profile != name());
    if index.active == name() {
        index.active.clear();
    }
    lock.write("profiles.json", &index)
}
pub fn save(
    lock: &Locked,
    target: &str,
    credentials: &Credentials,
    mut profile: Profile,
) -> Result<()> {
    validate(target)?;
    let mut index = Index::load()?;
    let was_keyring = index.profiles.get(target).is_some_and(|p| p.keyring);
    profile.instance = credentials.instance.clone();
    profile.keyring = keyring("store", target, Some(credentials)).is_ok();
    if !profile.keyring {
        if was_keyring {
            return Err(Error::Failed("Cannot update the system keyring."));
        }
        lock.write(&filename(target), credentials)?;
    } else if !was_keyring
        && credentials::directory()?
            .join(filename(target))
            .try_exists()
            .map_err(|_| BAD)?
    {
        std::fs::remove_file(credentials::directory()?.join(filename(target))).map_err(|_| BAD)?;
    }
    if target == name() && index.profiles.is_empty() {
        index.active = target.into();
    }
    index.profiles.insert(target.into(), profile);
    lock.write("profiles.json", &index)
}
pub fn storage(target: &str, profile: &Profile) -> String {
    if profile.keyring {
        "system keyring".into()
    } else {
        format!(
            "~/.stravia-cli/{} (private file, 0600 on Unix)",
            filename(target)
        )
    }
}
