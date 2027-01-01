use crate::{
    Error, Identity, Result,
    api::Api,
    profiles::{self, Index, Profile},
};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::PathBuf,
};

const UNSAFE: Error =
    Error::Failed("Cannot access private credentials. Check home directory and permissions.");

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct Credentials {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) project_key: bool,
    pub(super) instance: String,
    pub(super) access_token: String,
    // 旧版只保存访问凭据；到期后只能重新批准。
    #[serde(default)]
    pub(super) refresh_token: String,
    #[serde(default)]
    pub(super) device_id: String,
}

/// 凭据目录与项目配置查找边界共用系统用户主目录，拒绝相对路径。
pub(super) fn home() -> Result<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(unix)]
    let home = std::env::home_dir();
    home.filter(|path| path.is_absolute()).ok_or(UNSAFE)
}

/// 用户级偏好与凭据分文件存放；目录不可由工作区配置指定。
pub(super) fn directory() -> Result<PathBuf> {
    Ok(home()?.join(".stravia-cli"))
}

pub(super) fn check(path: &std::path::Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => Error::LoginRequired,
        _ => UNSAFE,
    })?;
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(UNSAFE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(UNSAFE);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(UNSAFE);
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn restrict(dir: Option<&std::path::Path>, file: &std::path::Path) -> Result<()> {
    use std::process::Command;
    let system = PathBuf::from(std::env::var_os("SystemRoot").ok_or(UNSAFE)?).join("System32");
    // 取进程用户 SID，不依赖 USERNAME 或本地代码页能否表示用户名。
    let identity = Command::new(system.join("whoami.exe"))
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .map_err(|_| UNSAFE)?;
    if !identity.status.success() {
        return Err(UNSAFE);
    }
    let user = String::from_utf8_lossy(&identity.stdout);
    let sid = user
        .trim()
        .rsplit(',')
        .next()
        .ok_or(UNSAFE)?
        .trim_matches('"');
    if !sid.starts_with("S-1-") {
        return Err(UNSAFE);
    }
    // 目录可能已存在；新临时文件也单独去除继承的 ACE，再写入任何凭据。
    for (path, rights) in dir
        .into_iter()
        .map(|path| (path, "(OI)(CI)F"))
        .chain([(file, "F")])
    {
        let acl = Command::new(system.join("icacls.exe"))
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &format!("*{sid}:{rights}")])
            .output()
            .map_err(|_| UNSAFE)?;
        if !acl.status.success() {
            return Err(UNSAFE);
        }
    }
    Ok(())
}

// 不能锁住会被原子替换的 credentials.json。所有修改都使用同一个稳定的锁文件。
pub(super) struct Locked {
    file: fs::File,
    dir: PathBuf,
}

impl Locked {
    pub(super) fn acquire() -> Result<Self> {
        let dir = directory()?;
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut private = builder;
            private.mode(0o700);
            private
        };
        match builder.create(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => check(&dir, true)?,
            Err(_) => return Err(UNSAFE),
        }
        let path = dir.join("session.lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                check(&path, false)?;
                options.create_new(false).open(path).map_err(|_| UNSAFE)?
            }
            Err(_) => return Err(UNSAFE),
        };
        file.lock().map_err(|_| UNSAFE)?;
        Ok(Self { file, dir })
    }

    fn save(&self, credentials: &Credentials) -> Result<()> {
        profiles::save(self, profiles::name(), credentials, Profile::default())
    }
    pub(super) fn write(&self, name: &str, value: &impl serde::Serialize) -> Result<()> {
        // 在同一私有目录内原子替换；失败不得破坏之前的登录。
        let file = tempfile::NamedTempFile::new_in(&self.dir).map_err(|_| UNSAFE)?;
        #[cfg(windows)]
        restrict(Some(&self.dir), file.path())?;
        serde_json::to_writer(&file, value).map_err(|_| UNSAFE)?;
        file.as_file().sync_all().map_err(|_| UNSAFE)?;
        file.persist(self.dir.join(name)).map_err(|_| UNSAFE)?;
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        profiles::remove(self)
    }
    pub(super) fn remove_file(&self) -> Result<()> {
        fs::remove_file(self.dir.join(profiles::filename(profiles::name())))
            .map_err(|_| Error::Failed("Login revoked, but could not delete local credentials."))
    }

    async fn validate(&self, api: &Api, current: Credentials) -> Result<Credentials> {
        match api.identity(&current.access_token).await {
            Ok(_) => Ok(current),
            Err(Error::LoginRequired) => self.refresh(api, &current).await,
            Err(error) => Err(error),
        }
    }

    async fn refresh(&self, api: &Api, current: &Credentials) -> Result<Credentials> {
        let result = if current.refresh_token.is_empty() {
            Err(Error::LoginRequired)
        } else {
            api.refresh(current).await
        };
        match result {
            Ok(next) => {
                // 服务端已消费旧凭据。即使随后的身份查询断线也要能继续使用新凭据。
                self.save(&next)?;
                Ok(next)
            }
            Err(Error::LoginRequired) => {
                self.remove()?;
                Err(Error::LoginRequired)
            }
            Err(error) => Err(error),
        }
    }

    fn current(&self, previous: &Credentials) -> Result<Credentials> {
        let current = Credentials::load()?;
        if previous.instance != current.instance
            || previous.device_id != current.device_id
            || (previous.device_id.is_empty() && previous.access_token != current.access_token)
        {
            return Err(Error::Failed(
                "Login changed in another terminal. Check `stravia status`.",
            ));
        }
        Ok(current)
    }
}

/// 锁文件只记录最新申请的随机编号，不含身份或凭据；等待批准期间不占锁。
pub(super) struct PendingLogin([u8; 16]);

impl PendingLogin {
    /// 新申请使较早的申请失效，不影响已保存的登录。
    pub(super) fn begin() -> Result<Self> {
        let id: [u8; 16] = rand::random();
        Locked::acquire()?.file.write_all(&id).map_err(|_| UNSAFE)?;
        Ok(Self(id))
    }

    /// 仅最新申请可提交。已退出或被取代时撤销这次未使用的批准，不触碰当前登录。
    pub(super) async fn finish(self, api: &Api, credentials: &Credentials) -> Result<()> {
        let mut lock = Locked::acquire()?;
        let mut id = [0; 16];
        if lock.file.metadata().map_err(|_| UNSAFE)?.len() != 0 {
            lock.file.read_exact(&mut id).map_err(|_| UNSAFE)?;
            if id == self.0 {
                return lock.save(credentials);
            }
        }
        drop(lock);
        api.logout(&credentials.access_token).await.map_err(|_| {
            Error::Failed(
                "Login superseded. Could not confirm revocation. Check CLI devices in settings.",
            )
        })?;
        Err(Error::Failed(
            "Login superseded by another terminal. Check `stravia status`.",
        ))
    }
}

impl Credentials {
    fn load() -> Result<Self> {
        let dir = directory()?;
        check(&dir, true)?;
        if Index::current()?.keyring {
            return profiles::lookup();
        }
        let path = dir.join(profiles::filename(profiles::name()));
        check(&path, false)?;
        let bytes = fs::read(path).map_err(|_| UNSAFE)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::Failed("Invalid credentials. Run `stravia login`."))
    }

    pub(super) fn key(instance: String, access_token: String) -> Self {
        Self {
            project_key: true,
            instance,
            access_token,
            device_id: String::new(),
            refresh_token: String::new(),
        }
    }
    pub(super) fn is_key(&self) -> bool {
        self.project_key
    }
    pub(super) async fn resume(
        explicit: Option<&str>,
        workspace: bool,
    ) -> Result<(Api, Self, Identity)> {
        Self::resolve(explicit, workspace, true).await
    }

    pub(super) async fn resolve(
        explicit: Option<&str>,
        workspace: bool,
        refresh: bool,
    ) -> Result<(Api, Self, Identity)> {
        let profile = Index::current()?;
        let env = std::env::var_os("STRAVIA_API_KEY")
            .map(|s| {
                s.into_string()
                    .map_err(|_| Error::Usage("Invalid STRAVIA_API_KEY."))
            })
            .transpose()?;
        let config = crate::project::DirectoryConfig::nearest()?;
        let binding = config
            .binding
            .as_ref()
            .filter(|b| b.profile == profiles::name());
        let check_instance = |instance: &str| {
            if workspace && explicit.is_none() && binding.is_some_and(|b| b.instance != instance) {
                return Err(Error::Usage(
                    "The workspace profile changed instance. Rebind with stravia init.",
                ));
            }
            Ok(())
        };
        if env.is_some() || profile.project_id.is_some() {
            let project = explicit
                .or_else(|| binding.map(|b| b.project_id.as_str()))
                .or(profile.project_id.as_deref())
                .ok_or(Error::ProjectRequired)?;
            let saved = if let Some(key) = env {
                if key.is_empty() || key.chars().any(char::is_whitespace) {
                    return Err(Error::Usage("Invalid STRAVIA_API_KEY."));
                }
                let instance = std::env::var("STRAVIA_INSTANCE").unwrap_or_else(|_| {
                    if profile.instance.is_empty() {
                        crate::browser::DEFAULT_INSTANCE.into()
                    } else {
                        profile.instance.clone()
                    }
                });
                if explicit.is_none()
                    && !profile.instance.is_empty()
                    && profile.instance != instance
                {
                    return Err(Error::Usage(
                        "Different STRAVIA_INSTANCE. Specify --project ID explicitly.",
                    ));
                }
                Self::key(instance, key)
            } else {
                if profile.project_id.as_deref() != Some(project) {
                    return Err(Error::ProjectDenied);
                }
                let saved = Self::load()?;
                if !saved.project_key || saved.instance != profile.instance {
                    return Err(UNSAFE);
                }
                saved
            };
            check_instance(&saved.instance)?;
            let api = Api::new(&saved.instance)?;
            let me = Identity {
                user: crate::User {
                    id: profiles::name().into(),
                    username: None,
                },
                default_project_id: project.into(),
                projects: vec![crate::Project {
                    id: project.into(),
                    name: project.into(),
                }],
            };
            return Ok((api, saved, me));
        }
        let saved = Self::load()?;
        if saved.project_key {
            return Err(UNSAFE);
        }
        check_instance(&saved.instance)?;
        let api = Api::new(&saved.instance)?;
        if !refresh {
            let me = api.identity(&saved.access_token).await?;
            return Ok((api, saved, me));
        }
        let (current, me) = saved.identify(&api).await?;
        Ok((api, current, me))
    }

    async fn identify(self, api: &Api) -> Result<(Self, Identity)> {
        match api.identity(&self.access_token).await {
            Ok(me) => return Ok((self, me)),
            Err(Error::LoginRequired) => (),
            Err(error) => return Err(error),
        }
        let lock = Locked::acquire()?;
        let mut current = lock.current(&self)?;
        if current.access_token == self.access_token {
            current = lock.refresh(api, &current).await?;
        }
        drop(lock);
        let me = api.identity(&current.access_token).await?;
        Ok((current, me))
    }

    /// 后续取件只接受原设备的续期，按启动时的用户及项目复验，不重新选择目录项目。
    pub(super) async fn retrieval_token(
        &self,
        api: &Api,
        user: &str,
        project: &str,
    ) -> Result<String> {
        if self.is_key() {
            return Ok(self.access_token.clone());
        }
        let current = Locked::acquire()?.current(self)?;
        let (current, me) = current.identify(api).await?;
        if me.user.id != user {
            return Err(Error::Failed(
                "Login identity changed. Check `stravia status`.",
            ));
        }
        crate::project::DirectoryConfig::default().select(&me, Some(project))?;
        Ok(current.access_token)
    }

    /// 交互期间登录可能已轮换或被替换；只允许继续原设备的操作。
    pub(super) async fn confirmed_token(&self, api: &Api, interactive: bool) -> Result<String> {
        let lock = Locked::acquire()?;
        let current = lock.current(self)?;
        if interactive {
            return Ok(lock.validate(api, current).await?.access_token);
        }
        Ok(current.access_token)
    }

    /// 退出也终止先前待批准的登录。只提交一次撤销，未确认时保留本机凭据。
    pub(super) async fn logout() -> Result<String> {
        let lock = Locked::acquire()?;
        lock.file.set_len(0).map_err(|_| UNSAFE)?;
        let current = Self::load()?;
        if Index::current()?.project_id.is_some() {
            lock.remove()?;
            return Ok(current.instance);
        }
        let api = Api::new(&current.instance)?;
        let current = lock.validate(&api, current).await?;
        api.logout(&current.access_token).await?;
        lock.remove()?;
        Ok(current.instance)
    }
}
