//! 两种宿主共用的 CLI 授权。批准只信任已认证的管理用户；授权本身不保留管理会话。
use super::{
    ACCESS_LIFETIME_SECONDS, AdminAction, AdminAuthProvider, AdminAuthorizer, AdminPrincipal,
    AdminResourceRef, AuthError, Deserialize, Digest, DynStorage, Serialize, Sha256,
    URL_SAFE_NO_PAD, random_token, system_time_seconds,
};
use base64::Engine as _;
use std::sync::Arc;
use stravia_core::storage::cli_grants::{CliDevice, CliGrant, CliGrantStore, CliIssue, CliOwner};
use url::Url;

const CLIENT: &str = "stravia-cli";
const CODE_SECONDS: i64 = 60;
const IDLE_SECONDS: i64 = 30 * 24 * 3600;

pub mod device;
pub mod step_up;

/// 宿主注入当前的身份与权限提供者，不允许降级为默认管理员。
#[derive(Clone)]
pub struct CliAuth {
    storage: DynStorage,
    provider: Arc<dyn AdminAuthProvider>,
    authorizer: Arc<dyn AdminAuthorizer>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// 传输层按错误类别返回固定消息，不能回显授权码或校验串。
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("invalid_request")]
    InvalidRequest,
    #[error("invalid_grant")]
    InvalidGrant,
    #[error("invalid_token")]
    Unauthorized,
    #[error("access_denied")]
    Forbidden,
    #[error("temporarily_unavailable")]
    Unavailable(#[from] anyhow::Error),
}

impl From<AuthError> for CliError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Storage(error) => Self::Unavailable(error),
            _ => Self::Unauthorized,
        }
    }
}

/// 固定公共客户端，只接受 S256 和带显式端口的字面量回环地址。
#[derive(Deserialize)]
pub struct AuthorizationRequest {
    client_id: String,
    response_type: String,
    redirect_uri: String,
    code_challenge_method: String,
    code_challenge: String,
    state: String,
}

impl AuthorizationRequest {
    /// 验证请求后返回 S256 挑战的前八位，供桌面用户与发起登录的终端核对。
    /// 该片段不是凭据，不能替代完整的 PKCE 证明或用户批准。
    pub fn confirmation_hint(&self) -> Result<&str, CliError> {
        self.callback()?;
        Ok(&self.code_challenge[..8])
    }

    fn callback(&self) -> Result<Url, CliError> {
        let url = Url::parse(&self.redirect_uri).map_err(|_| CliError::InvalidRequest)?;
        // URL 解析会修复非规范 IP、反斜杠、默认端口和路径穿越；必须按原文匹配。
        if self.client_id != CLIENT
            || self.response_type != "code"
            || self.code_challenge_method != "S256"
            || self.code_challenge.len() != 43
            || URL_SAFE_NO_PAD.decode(&self.code_challenge).is_err()
            || !(1..=512).contains(&self.state.len())
            || self.state.chars().any(char::is_control)
            || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
            || url.port().is_none_or(|port| port == 0)
            || self.redirect_uri
                != format!(
                    "http://{}/callback",
                    &url[url::Position::BeforeHost..url::Position::AfterPort]
                )
        {
            return Err(CliError::InvalidRequest);
        }
        Ok(url)
    }
}

/// OAuth 授权码兑换表单；客户端不能在此重选用户、项目或认证方式。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeExchange {
    client_id: String,
    grant_type: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
}

/// 令牌端点只接受一种完整证明，不混用授权码和续期凭据。
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum TokenRequest {
    Code(CodeExchange),
    Refresh {
        client_id: String,
        grant_type: String,
        refresh_token: String,
    },
}

/// 仅交付给持有有效证明的申请方；有效时长以秒计。续期后整对替换。
#[derive(Serialize)]
pub struct AccessToken {
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
    token_type: &'static str,
    expires_in: i64,
}

impl AccessToken {
    // 兑换前只准备摘要；授权 ID 由原子兑换返回，不能接受客户端指定。
    fn issue(now: i64) -> (CliIssue, impl FnOnce(String) -> Self) {
        let access_token = random_token();
        let refresh_token = random_token();
        let issue = CliIssue {
            access_hash: digest(&access_token),
            refresh_hash: digest(&refresh_token),
            now,
            access_expires: now + ACCESS_LIFETIME_SECONDS,
            idle_expires: now + IDLE_SECONDS,
        };
        (issue, move |device_id| Self {
            access_token,
            refresh_token,
            device_id,
            token_type: "Bearer",
            expires_in: ACCESS_LIFETIME_SECONDS,
        })
    }
}

/// 当前请求的管理身份；登录默认项目不代表任何附加权限。
pub struct CliSession {
    pub user: AdminPrincipal,
    pub default_project_id: String,
}

/// 仅暴露项目选择所需的信息，不返回密钥、能力配置或费用。
#[derive(Serialize)]
pub struct CliProject {
    id: String,
    name: String,
}

fn digest(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

impl CliAuth {
    /// 使用当前宿主的持久化存储、身份和授权策略。无存储支持时请求失败。
    pub fn new(
        storage: DynStorage,
        provider: Arc<dyn AdminAuthProvider>,
        authorizer: Arc<dyn AdminAuthorizer>,
    ) -> Self {
        Self {
            storage,
            provider,
            authorizer,
            clock: Arc::new(system_time_seconds),
        }
    }

    fn grants(&self) -> Result<&dyn CliGrantStore, CliError> {
        self.storage
            .cli_grants()
            .ok_or_else(|| CliError::Unavailable(anyhow::anyhow!("CLI grants unavailable")))
    }

    /// 按当前权限及项目存在性检查，不依据默认值回退，也不因额度或停用阻断管理。
    pub async fn require_project(&self, user: &AdminPrincipal, id: &str) -> Result<(), CliError> {
        if !user.may_read_project(self.authorizer.as_ref(), id).await
            || self.projects()?.get(id).await?.is_none()
        {
            return Err(CliError::Forbidden);
        }
        Ok(())
    }

    /// 每次发现或执行前核对项目范围及宿主授予的工具权限，不将项目只读权当作执行权。
    pub async fn require_tools(
        &self,
        user: &AdminPrincipal,
        project_id: &str,
    ) -> Result<(), CliError> {
        self.require_project(user, project_id).await?;
        self.check_execute_tools(user, project_id).await
    }

    async fn check_execute_tools(
        &self,
        user: &AdminPrincipal,
        project_id: &str,
    ) -> Result<(), CliError> {
        self.authorizer
            .authorize(
                user,
                AdminAction::Custom("execute_tools".into()),
                &AdminResourceRef {
                    kind: "project_tools",
                    id: None,
                    project_id: Some(project_id),
                },
            )
            .await
            .map_err(|_| CliError::Forbidden)
    }

    /// 技能目录本身不是工具执行。项目读取权是前提，管理资源和工具执行分别授权。
    pub async fn skill_access(
        &self,
        user: &AdminPrincipal,
        project_id: &str,
    ) -> Result<stravia_core::gateway::OAuthSkillAccess, CliError> {
        self.require_project(user, project_id).await?;
        let mut access = stravia_core::gateway::OAuthSkillAccess {
            has_execute_tools: self.check_execute_tools(user, project_id).await.is_ok(),
            is_instance_admin: user.is_instance_admin(),
            authorized_scopes: ["project"].into(),
        };
        for kind in ["project_feature", "stats"] {
            let resource = AdminResourceRef {
                kind,
                id: None,
                project_id: Some(project_id),
            };
            if self
                .authorizer
                .authorize(user, AdminAction::Read, &resource)
                .await
                .is_ok()
            {
                access.authorized_scopes.insert(kind);
            }
        }
        if access.is_instance_admin {
            let allows = |kind| async move {
                self.authorizer
                    .authorize(user, AdminAction::Read, &AdminResourceRef::new(kind, None))
                    .await
                    .is_ok()
            };
            if allows("provider").await {
                access.authorized_scopes.insert("provider");
            }
            if allows("performance").await && allows("observation").await {
                access.authorized_scopes.insert("performance");
            }
        }
        Ok(access)
    }

    /// 已通过 `require_tools` 的当前请求还需项目观测、目录和正文读取权，缺一即隐藏历史。
    pub async fn may_read_history(&self, user: &AdminPrincipal, project_id: &str) -> bool {
        for resource in [
            AdminResourceRef {
                kind: "observation",
                id: None,
                project_id: Some(project_id),
            },
            AdminResourceRef::new("http_route", Some("/observations/interactions")),
            AdminResourceRef::new("http_route", Some("/observations/contents")),
        ] {
            if self
                .authorizer
                .authorize(user, AdminAction::Read, &resource)
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    fn projects(&self) -> Result<&dyn stravia_core::storage::traits::ProjectStore, CliError> {
        self.storage
            .projects()
            .ok_or_else(|| CliError::Unavailable(anyhow::anyhow!("project storage unavailable")))
    }

    /// 显示确认界面前验证 OAuth 参数。无效请求不得向目标地址发送错误或授权码。
    pub async fn consent_projects(
        &self,
        user: &AdminPrincipal,
        request: &AuthorizationRequest,
    ) -> Result<Vec<CliProject>, CliError> {
        request.callback()?;
        self.accessible_projects(user).await
    }

    /// 只列出当前账号可读的项目；已停用项目仍可管理、查询已有结果。
    pub async fn accessible_projects(
        &self,
        user: &AdminPrincipal,
    ) -> Result<Vec<CliProject>, CliError> {
        let mut projects = Vec::new();
        for project in self.projects()?.list().await? {
            if user
                .may_read_project(self.authorizer.as_ref(), &project.id)
                .await
            {
                projects.push(CliProject {
                    id: project.id,
                    name: project.name,
                });
            }
        }
        Ok(projects)
    }

    /// 每次请求读取令牌撤销状态、账号及权限，拒绝授权码和失效凭据。
    pub async fn authenticate(&self, token: &str) -> Result<CliSession, CliError> {
        let now = (self.clock)();
        let hash = digest(token);
        let grants = self.grants()?;
        let access = grants
            .active(&hash, now)
            .await?
            .ok_or(CliError::Unauthorized)?;
        let user = self.current_user(&access.grant).await?;
        let expires = now + IDLE_SECONDS;
        if access.idle_expires.is_some_and(|old| old < expires) {
            grants.touch(&hash, now, expires).await?;
        }
        Ok(CliSession {
            user,
            default_project_id: access.grant.default_project_id,
        })
    }

    async fn owner<'a>(
        &self,
        user: &'a AdminPrincipal,
        id: &str,
    ) -> Result<CliOwner<'a>, CliError> {
        let (current, revision) = self
            .provider
            .cli_user(&user.user_id, id, Some(&user.session_id))
            .await?;
        if user.user_id != current.user_id {
            return Err(CliError::Unauthorized);
        }
        Ok(CliOwner {
            auth_mode: self.provider.auth_mode(),
            user_id: &user.user_id,
            revision,
        })
    }

    /// 仅限有效控制台会话，返回当前用户可撤销的设备，不暴露访问或续期凭据。
    pub async fn devices(&self, user: &AdminPrincipal) -> Result<Vec<CliDevice>, CliError> {
        let owner = self.owner(user, &user.session_id).await?;
        Ok(self
            .grants()?
            .devices(owner, (self.clock)(), IDLE_SECONDS)
            .await?)
    }

    /// 撤销控制台用户本人的一次登录。无效、已撤销与他人的编号统一拒绝。
    pub async fn revoke_device(&self, user: &AdminPrincipal, id: &str) -> Result<(), CliError> {
        let owner = self.owner(user, id).await?;
        if !self
            .grants()?
            .revoke_device(owner, id, (self.clock)())
            .await?
        {
            return Err(CliError::InvalidGrant);
        }
        Ok(())
    }

    /// 退出只撤销当前 CLI 授权；未知或已失效的令牌不报告退出成功。
    pub async fn logout(&self, token: &str) -> Result<(), CliError> {
        if self
            .grants()?
            .revoke(&digest(token), (self.clock)())
            .await?
        {
            Ok(())
        } else {
            Err(CliError::Unauthorized)
        }
    }

    async fn current_user(&self, grant: &CliGrant) -> Result<AdminPrincipal, CliError> {
        if grant.auth_mode != self.provider.auth_mode() {
            return Err(CliError::Unauthorized);
        }
        let (user, revision) = self
            .provider
            .cli_user(&grant.user_id, &grant.id, None)
            .await?;
        if user.user_id != grant.user_id || revision != grant.credential_revision {
            return Err(CliError::Unauthorized);
        }
        self.authorizer
            .authorize(
                &user,
                AdminAction::Read,
                &AdminResourceRef::new("cli_grant", Some(&grant.id)),
            )
            .await
            .map_err(|_| CliError::Forbidden)?;
        Ok(user)
    }

    /// 用户在可信界面明确确认后调用。拒绝时仅回传 OAuth 错误；非法请求不回跳。
    pub async fn decide(
        &self,
        user: &AdminPrincipal,
        request: AuthorizationRequest,
        approved: bool,
        project_id: Option<String>,
    ) -> Result<Url, CliError> {
        let mut callback = request.callback()?;
        callback
            .query_pairs_mut()
            .append_pair("state", &request.state);
        if !approved {
            callback
                .query_pairs_mut()
                .append_pair("error", "access_denied");
            return Ok(callback);
        }
        let grant = self.approved_grant(user, project_id).await?;
        let code = self
            .save_code(&grant, &request.code_challenge, &request.redirect_uri)
            .await?;
        callback.query_pairs_mut().append_pair("code", &code);
        Ok(callback)
    }

    async fn approved_grant(
        &self,
        user: &AdminPrincipal,
        project_id: Option<String>,
    ) -> Result<CliGrant, CliError> {
        let project_id = project_id.ok_or(CliError::InvalidRequest)?;
        self.require_project(user, &project_id).await?;
        let id = random_token();
        let owner = self.owner(user, &id).await?;
        Ok(CliGrant {
            id,
            user_id: owner.user_id.to_owned(),
            auth_mode: owner.auth_mode.to_owned(),
            credential_revision: owner.revision,
            default_project_id: project_id,
        })
    }

    async fn save_code(
        &self,
        grant: &CliGrant,
        challenge: &str,
        redirect: &str,
    ) -> Result<String, CliError> {
        let code = random_token();
        let now = (self.clock)();
        self.grants()?
            .approve(
                grant,
                &digest(&code),
                challenge,
                redirect,
                now,
                now + CODE_SECONDS,
            )
            .await?;
        Ok(code)
    }

    /// 验证公共客户端及授权类型，按证明兑换或续期。无效表单不消耗凭据。
    pub async fn token(&self, request: TokenRequest) -> Result<AccessToken, CliError> {
        match request {
            TokenRequest::Code(input) => self.exchange(input).await,
            TokenRequest::Refresh {
                client_id,
                grant_type,
                refresh_token,
            } if client_id == CLIENT
                && grant_type == "refresh_token"
                && refresh_token.len() == 43 =>
            {
                self.refresh(&refresh_token).await
            }
            _ => Err(CliError::InvalidRequest),
        }
    }

    // 默认项目失权不阻止全局操作。先核对当前用户，再做单次消费，避免暂时故障吞掉续期凭据。
    async fn refresh(&self, token: &str) -> Result<AccessToken, CliError> {
        let hash = digest(token);
        let grants = self.grants()?;
        let grant = grants
            .renewable(&hash, (self.clock)())
            .await?
            .ok_or(CliError::InvalidGrant)?;
        self.current_user(&grant).await?;
        let (issue, deliver) = AccessToken::issue((self.clock)());
        if !grants.rotate(&hash, &issue).await? {
            return Err(CliError::InvalidGrant);
        }
        Ok(deliver(grant.id))
    }

    /// 以原始回跳地址和 PKCE 证明原子兑换。兑换后重新核对用户与所选项目，再交付令牌。
    pub async fn exchange(&self, input: CodeExchange) -> Result<AccessToken, CliError> {
        if input.client_id != CLIENT
            || input.grant_type != "authorization_code"
            || input.code.len() != 43
            || !(43..=128).contains(&input.code_verifier.len())
            || !input
                .code_verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        {
            return Err(CliError::InvalidRequest);
        }
        self.exchange_code(
            &input.code,
            &digest(&input.code_verifier),
            &input.redirect_uri,
        )
        .await
    }

    async fn exchange_code(
        &self,
        code: &str,
        challenge: &str,
        redirect: &str,
    ) -> Result<AccessToken, CliError> {
        let (issue, deliver) = AccessToken::issue((self.clock)());
        let grant = self
            .grants()?
            .exchange(&digest(code), challenge, redirect, &issue)
            .await?
            .ok_or(CliError::InvalidGrant)?;
        let user = self.current_user(&grant).await?;
        self.require_project(&user, &grant.default_project_id)
            .await?;
        Ok(deliver(grant.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{
        AdminAuth, CredentialChangeResult, SessionTokens, SingleAdminAuthProvider,
        SingleAdminAuthorizer,
    };
    use std::sync::atomic::{AtomicI64, Ordering};
    use stravia_core::storage::SqliteStorage;

    // 社区版没有用户停用操作。宿主在启动时装入持久化的账号状态，停用时不返回有效用户。
    struct HostAccounts {
        admin: Arc<dyn AdminAuthProvider>,
        generation: Option<i64>,
    }

    #[async_trait::async_trait]
    impl AdminAuthProvider for HostAccounts {
        async fn cli_user(
            &self,
            id: &str,
            grant: &str,
            session: Option<&str>,
        ) -> Result<(AdminPrincipal, i64), AuthError> {
            let generation = self.generation.ok_or(AuthError::Unauthorized)?;
            let (user, revision) = self.admin.cli_user(id, grant, session).await?;
            Ok((user, revision + generation))
        }

        async fn authenticate(&self, token: &str) -> Result<AdminPrincipal, AuthError> {
            self.admin.authenticate(token).await
        }
        async fn login(&self, name: &str, password: &str) -> Result<SessionTokens, AuthError> {
            self.admin.login(name, password).await
        }
        async fn refresh(&self, token: &str) -> Result<SessionTokens, AuthError> {
            self.admin.refresh(token).await
        }
        async fn logout(&self, id: &str) -> Result<(), AuthError> {
            self.admin.logout(id).await
        }
        async fn change_credentials(
            &self,
            user: &AdminPrincipal,
            current: &str,
            name: Option<&str>,
            password: Option<&str>,
        ) -> Result<CredentialChangeResult, AuthError> {
            self.admin
                .change_credentials(user, current, name, password)
                .await
        }
    }

    fn renewal(token: &str) -> TokenRequest {
        TokenRequest::Refresh {
            client_id: CLIENT.into(),
            grant_type: "refresh_token".into(),
            refresh_token: token.into(),
        }
    }

    async fn login() -> (CliAuth, AdminPrincipal, Arc<AtomicI64>) {
        let pool = stravia_core::test_support::migrated_sqlite_pool_unleased()
            .await
            .unwrap();
        let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool));
        let now = Arc::new(AtomicI64::new(1_900_000_000));
        let time = now.clone();
        let clock = Arc::new(move || time.load(Ordering::SeqCst));
        let admin = AdminAuth::with_clock(storage.clone(), clock.clone());
        admin.ensure_native_admin().await.unwrap();
        let tokens = admin.login_native().await.unwrap();
        let provider = Arc::new(SingleAdminAuthProvider::new(admin));
        let user = provider.authenticate(&tokens.access_token).await.unwrap();
        let cli = CliAuth {
            storage,
            provider,
            authorizer: Arc::new(SingleAdminAuthorizer),
            clock,
        };
        (cli, user, now)
    }

    #[tokio::test]
    async fn device_deadline_invalidates_both_pending_consent_and_unclaimed_approval() {
        use super::device::{DeviceError, DeviceFlow};

        let (cli, user, now) = login().await;
        let flow = DeviceFlow::new(cli);
        let start = || {
            flow.start("stravia-cli", "https://instance.example")
                .unwrap()
        };
        let pending = start();
        let approved = start();
        let poll = || {
            flow.poll(
                "stravia-cli",
                "urn:ietf:params:oauth:grant-type:device_code",
                &pending.device_code,
            )
        };
        assert!(matches!(poll().await, Err(DeviceError::Pending)));
        assert!(matches!(poll().await, Err(DeviceError::SlowDown)));
        now.fetch_add(599, Ordering::SeqCst);
        let stale = flow.verify(&user, &pending.user_code).await.unwrap();
        let valid = flow.verify(&user, &approved.user_code).await.unwrap();
        flow.decide(
            &user,
            &valid.user_code,
            &valid.request_id,
            true,
            Some("default".into()),
        )
        .await
        .unwrap();
        now.fetch_add(1, Ordering::SeqCst);
        assert!(matches!(
            flow.verify(&user, &pending.user_code).await,
            Err(CliError::InvalidGrant)
        ));
        assert!(matches!(
            flow.decide(
                &user,
                &stale.user_code,
                &stale.request_id,
                true,
                Some("default".into())
            )
            .await,
            Err(CliError::InvalidGrant)
        ));
        for request in [pending, approved] {
            assert!(matches!(
                flow.poll(
                    "stravia-cli",
                    "urn:ietf:params:oauth:grant-type:device_code",
                    &request.device_code
                )
                .await,
                Err(DeviceError::Expired)
            ));
        }
    }

    #[tokio::test]
    async fn skill_catalog_receives_only_granted_project_and_instance_reads() {
        use crate::identity::AuthorizationDenied;
        use stravia_core::{
            gateway::{
                OAuthSkillAccess, SkillCallerAccess, SkillCatalogProvider, SystemSkillDirectory,
            },
            public_tools::{ToolContext, ToolError},
        };

        struct Policy {
            observation: bool,
            execute: bool,
        }
        #[async_trait::async_trait]
        impl AdminAuthorizer for Policy {
            async fn authorize(
                &self,
                user: &AdminPrincipal,
                action: AdminAction,
                resource: &AdminResourceRef<'_>,
            ) -> Result<(), AuthorizationDenied> {
                assert!(!user.user_id.is_empty());
                let allowed = match resource.kind {
                    "project_tools" => {
                        assert_eq!(action, AdminAction::Custom("execute_tools".into()));
                        assert_eq!(resource.project_id, Some("default"));
                        self.execute
                    }
                    "project" | "project_feature" | "stats" => {
                        assert_eq!(action, AdminAction::Read);
                        assert_eq!(resource.project_id, Some("default"));
                        resource.kind != "stats" || user.is_instance_admin()
                    }
                    "provider" | "performance" | "observation" => {
                        assert_eq!(action, AdminAction::Read);
                        assert_eq!(resource.project_id, None);
                        resource.kind != "observation" || self.observation
                    }
                    _ => false,
                };
                allowed
                    .then_some(())
                    .ok_or_else(|| AuthorizationDenied::forbidden("denied", "Denied"))
            }
        }
        #[derive(Default)]
        struct Catalog(std::sync::Mutex<Option<OAuthSkillAccess>>);
        #[async_trait::async_trait]
        impl SkillCatalogProvider for Catalog {
            async fn catalog(
                &self,
                context: &ToolContext,
                access: SkillCallerAccess<'_>,
                _: Option<&str>,
            ) -> Result<SystemSkillDirectory, ToolError> {
                assert_eq!(context.project_id, "default");
                let SkillCallerAccess::OAuth(grants) = access else {
                    panic!("expected OAuth")
                };
                *self.0.lock().unwrap() = Some(grants.clone());
                Ok(Default::default())
            }
        }
        let (mut cli, mut user, _) = login().await;
        let catalog = Arc::new(Catalog::default());
        let dir = tempfile::tempdir().unwrap();
        let config = stravia_core::config::GatewayConfig {
            data_dir: dir.path().to_owned(),
            ..Default::default()
        };
        let gateway = stravia_core::Gateway::builder(config)
            .storage(cli.storage.clone())
            .skill_catalog_provider(catalog.clone())
            .build()
            .await
            .unwrap();
        for (instance, observation, execute, scopes) in [
            (false, true, false, vec!["project", "project_feature"]),
            (
                true,
                true,
                false,
                vec![
                    "project",
                    "project_feature",
                    "stats",
                    "provider",
                    "performance",
                ],
            ),
            (
                true,
                false,
                true,
                vec!["project", "project_feature", "stats", "provider"],
            ),
        ] {
            user.project_scopes = (!instance).then(|| vec!["default".into()]);
            cli.authorizer = Arc::new(Policy {
                observation,
                execute,
            });
            let access = cli.skill_access(&user, "default").await.unwrap();
            let context = ToolContext::cli(user.user_id.clone(), "default".into())
                .with_oauth_skill_access(access);
            let tools = gateway.authorize_tools(context, "unified").await.unwrap();
            tools.skills(None).await.unwrap().unwrap();
            assert_eq!(
                catalog.0.lock().unwrap().take(),
                Some(OAuthSkillAccess {
                    has_execute_tools: execute,
                    is_instance_admin: instance,
                    authorized_scopes: scopes.into_iter().collect()
                })
            );
        }
        user.project_scopes = Some(vec!["other".into()]);
        assert!(matches!(
            cli.skill_access(&user, "default").await,
            Err(CliError::Forbidden)
        ));
    }

    #[tokio::test]
    async fn project_scope_and_expiration_are_checked_at_the_exact_boundaries() {
        let (cli, user, now) = login().await;
        let request = || AuthorizationRequest {
            client_id: "stravia-cli".into(),
            response_type: "code".into(),
            redirect_uri: "http://127.0.0.1:8888/callback".into(),
            state: "login".into(),
            code_challenge_method: "S256".into(),
            code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        };
        let mut scoped = user.clone();
        scoped.project_scopes = Some(vec![]);
        cli.require_tools(&user, "default").await.unwrap();
        assert!(matches!(
            cli.require_tools(&scoped, "default").await,
            Err(CliError::Forbidden)
        ));
        assert!(
            cli.consent_projects(&scoped, &request())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            cli.decide(&scoped, request(), true, Some("default".into()))
                .await,
            Err(CliError::Forbidden)
        ));
        let approve = || async {
            let callback = cli
                .decide(&user, request(), true, Some("default".into()))
                .await
                .unwrap();
            CodeExchange {
                client_id: "stravia-cli".into(),
                grant_type: "authorization_code".into(),
                code: callback
                    .query_pairs()
                    .find(|(key, _)| key == "code")
                    .unwrap()
                    .1
                    .into_owned(),
                redirect_uri: request().redirect_uri,
                code_verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
            }
        };
        let old = cli.exchange(approve().await).await.unwrap();
        for generation in [None, Some(1)] {
            let restarted = CliAuth {
                provider: Arc::new(HostAccounts {
                    admin: cli.provider.clone(),
                    generation,
                }),
                ..cli.clone()
            };
            assert!(matches!(
                restarted.authenticate(&old.access_token).await,
                Err(CliError::Unauthorized)
            ));
            assert!(matches!(
                restarted.token(renewal(&old.refresh_token)).await,
                Err(CliError::Unauthorized)
            ));
        }
        let mut other = user.clone();
        other.user_id = "other".into();
        assert!(matches!(
            cli.devices(&other).await,
            Err(CliError::Unauthorized)
        ));
        assert!(matches!(
            cli.revoke_device(&other, &old.device_id).await,
            Err(CliError::Unauthorized)
        ));
        assert!(cli.authenticate(&old.access_token).await.is_ok());
        let first = approve().await;
        let second = approve().await;
        now.fetch_add(59, Ordering::SeqCst);
        let first = cli.exchange(first).await.unwrap();
        let token = first.access_token;
        now.fetch_add(1, Ordering::SeqCst);
        assert!(matches!(
            cli.exchange(second).await,
            Err(CliError::InvalidGrant)
        ));
        now.fetch_add(898, Ordering::SeqCst);
        assert_eq!(
            cli.authenticate(&token).await.unwrap().user.user_id,
            user.user_id
        );
        now.fetch_add(1, Ordering::SeqCst);
        assert!(matches!(
            cli.authenticate(&token).await,
            Err(CliError::Unauthorized)
        ));

        // 末次访问而非签发决定闲置起点；同一批准可持续活跃超过 30 天。
        const MONTH: i64 = 30 * 24 * 3600;
        now.fetch_add(MONTH - 2, Ordering::SeqCst);
        let mut refresh = first.refresh_token;
        for _ in 0..3 {
            let issued = cli.token(renewal(&refresh)).await.unwrap();
            assert_ne!(issued.refresh_token, refresh);
            assert!(matches!(
                cli.token(renewal(&refresh)).await,
                Err(CliError::InvalidGrant)
            ));
            assert_eq!(
                cli.authenticate(&issued.access_token)
                    .await
                    .unwrap()
                    .user
                    .user_id,
                user.user_id
            );
            refresh = issued.refresh_token;
            now.fetch_add(MONTH - 1, Ordering::SeqCst);
        }
        now.fetch_add(1, Ordering::SeqCst);
        assert!(matches!(
            cli.token(renewal(&refresh)).await,
            Err(CliError::InvalidGrant)
        ));
    }
}
