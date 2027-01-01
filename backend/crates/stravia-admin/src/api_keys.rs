use super::*;
use identity::{
    AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
};

/// 控制台新密钥的消费归属；不参与推理主体的解析。
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyOwnership {
    #[default]
    Personal,
    Shared,
}

impl KeyOwnership {
    pub(crate) fn of(key: &ApiKeyWithBindings) -> Self {
        if key.owner_user_id.is_some() {
            Self::Personal
        } else {
            Self::Shared
        }
    }
}

/// 仅创建时允许选择类型。所有者只从已认证的管理身份取得。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateManagedApiKey {
    #[serde(default)]
    pub ownership: KeyOwnership,
    #[serde(flatten)]
    pub input: CreateApiKey,
}

/// 项目级密钥授权。个人范围必须在分页、投影或变更前核对不可变归属。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyAccess {
    All,
    Own,
}

impl ApiKeyAccess {
    pub async fn authorize(
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        action: AdminAction,
        project: Option<&str>,
        id: Option<&str>,
    ) -> Result<Self, AuthorizationDenied> {
        if principal.user_id.trim().is_empty()
            || principal
                .project_scopes
                .as_ref()
                .is_some_and(|ids| !ids.iter().any(|p| Some(p.as_str()) == project))
        {
            return Err(AuthorizationDenied::forbidden(
                "forbidden",
                "Project access required",
            ));
        }
        let resource = AdminResourceRef {
            kind: "api_key",
            id,
            project_id: project,
        };
        if authorizer
            .authorize(principal, action.clone(), &resource)
            .await
            .is_ok()
        {
            return Ok(Self::All);
        }
        authorizer
            .authorize(
                principal,
                action,
                &AdminResourceRef {
                    kind: "own_api_key",
                    ..resource
                },
            )
            .await?;
        Ok(Self::Own)
    }

    pub fn includes(self, principal: &AdminPrincipal, owner: Option<&str>) -> bool {
        self == Self::All || owner == Some(principal.user_id.as_str())
    }
}

async fn authorize_key_write(
    principal: &AdminPrincipal,
    authorizer: &dyn AdminAuthorizer,
    action: AdminAction,
    id: Option<&str>,
    project_id: &str,
    owner: Option<&str>,
) -> anyhow::Result<ApiKeyAccess> {
    let access =
        ApiKeyAccess::authorize(principal, authorizer, action, Some(project_id), id).await?;
    if !access.includes(principal, owner) {
        if id.is_some() {
            return Err(crate::AdminError::missing_api_key().into());
        }
        return Err(key_denied());
    }
    if owner.is_none() {
        authorizer
            .authorize(
                principal,
                AdminAction::ManageSecurity,
                &AdminResourceRef::project_scoped("api_key", id, project_id),
            )
            .await?;
    }
    Ok(access)
}

async fn authorize_existing_key(
    principal: &AdminPrincipal,
    authorizer: &dyn AdminAuthorizer,
    action: AdminAction,
    scope: Option<&str>,
    key: &ApiKeyWithBindings,
) -> anyhow::Result<ApiKeyAccess> {
    // 未显式指定项目时，隐藏不可见项目的密钥；项目可见但动作被拒仍返回权限错误。
    if scope.is_none()
        && !principal
            .may_read_project(authorizer, &key.project_id)
            .await
    {
        return Err(crate::AdminError::missing_api_key().into());
    }
    authorize_key_write(
        principal,
        authorizer,
        action,
        Some(&key.id),
        &key.project_id,
        key.owner_user_id.as_deref(),
    )
    .await
}

fn key_denied() -> anyhow::Error {
    AuthorizationDenied::forbidden("forbidden", "API key management required").into()
}

pub use stravia_core::admin_seam::OperationCommitted;

/// 也覆盖非 SQL 错误（例如存储记录解码失败），与找不到密钥区分。
#[derive(Debug, thiserror::Error)]
#[error("API key storage unavailable")]
pub(crate) struct RevealReadFailed;

enum KeyRevocation {
    Disable,
    Delete,
}

impl AdminService {
    /// 读取当前管理用户的跨项目 RPM，None 表示不限；无稳定身份或存储不可用时拒绝。
    pub async fn user_rpm_limit(&self, principal: &AdminPrincipal) -> anyhow::Result<Option<i32>> {
        anyhow::ensure!(
            !principal.user_id.trim().is_empty(),
            "User identity required"
        );
        self.api_keys_store()?
            .user_rpm_limit(&principal.user_id)
            .await
    }

    /// 只有全局安全管理员可修改自己的入口 RPM。正整数设置上限，None 恢复不限。
    /// 认证、授权、输入检查失败时不写入；存储或通知失败向调用者返回错误。
    pub async fn set_user_rpm_limit(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        limit: Option<i32>,
    ) -> anyhow::Result<()> {
        if principal.user_id.trim().is_empty() || principal.project_scopes.is_some() {
            return Err(AuthorizationDenied::forbidden(
                "forbidden",
                "Global security management required",
            )
            .into());
        }
        authorizer
            .authorize(
                principal,
                AdminAction::ManageSecurity,
                &AdminResourceRef::new("user_quota", Some(&principal.user_id)),
            )
            .await?;
        let limit = validate_rpm_limit(limit)?;
        let expected = self.user_rpm_limit(principal).await?;
        // 与配置重载和其他写入串行，避免较早的解除操作清空新配置的窗口。
        let _write = stravia_core::rpm::CONFIG_WRITE.lock().await;
        self.api_keys_store()?
            .set_user_rpm_limit(&principal.user_id, limit, expected)
            .await?;
        if limit.is_none() {
            self.gw
                .principal_admission
                .clear_user_window(&principal.user_id);
        }
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(())
    }

    // ── API Keys ──

    pub async fn list_api_keys(&self) -> anyhow::Result<Vec<ApiKeyWithBindings>> {
        self.api_keys_store()?.list().await
    }

    /// Search key names within a project (or globally) and count before applying the requested window.
    pub async fn query_api_keys(
        &self,
        project_id: Option<&str>,
        search: Option<&str>,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        anyhow::ensure!(limit != Some(0), "limit must be positive");
        let scope = project_id.map(str::trim);
        anyhow::ensure!(scope != Some(""), "project_id must not be empty");
        self.api_keys_store()?
            .query_keys(scope, search.unwrap_or_default().trim(), limit, offset)
            .await
    }

    /// Return one key, hiding keys outside the requested project as missing.
    pub async fn scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        self.find_scoped_api_key(id, scope)
            .await?
            .with_context(crate::AdminError::missing_api_key)
    }

    /// 缺失与越界都返回 None，保留实际存储错误，避免把暂时不可用误判为凭据失效。
    pub(super) async fn find_scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        Ok(self
            .api_keys_store()?
            .get(id)
            .await?
            .filter(|key| scope.is_none_or(|pid| pid.trim() == key.project_id)))
    }

    /// Return a key for global administration, or an error on missing key or storage failure.
    pub async fn get_api_key(&self, id: &str) -> anyhow::Result<ApiKeyWithBindings> {
        self.scoped_api_key(id, None).await
    }

    /// 按当前身份在目标项目创建密钥。共享密钥另需该项目的安全管理权限；拒绝时不写入。
    pub async fn create_scoped_api_key(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        scope: Option<&str>,
        CreateManagedApiKey {
            ownership,
            mut input,
        }: CreateManagedApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        if let Some(project_id) = scope.map(str::trim) {
            check_project_binding(project_id, input.project_id.as_deref())?;
            input.project_id = Some(project_id.to_owned());
        }
        let owner = (ownership == KeyOwnership::Personal).then_some(principal.user_id.as_str());
        let authorize = async |project: &str| {
            authorize_key_write(
                principal,
                authorizer,
                AdminAction::Write,
                None,
                project,
                owner,
            )
            .await
        };
        // 显式项目先授权再查存在性；省略时只能对解析后的默认项目授权。
        let (project_id, access) = match input
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => {
                let access = authorize(id).await?;
                (self.resolve_project_id_for_api_key(Some(id)).await?, access)
            }
            None => {
                let id = self.resolve_project_id_for_api_key(None).await?;
                let access = authorize(&id).await?;
                (id, access)
            }
        };
        if access == ApiKeyAccess::Own
            && (input.history_recall_enabled
                || input.transparent_injection_enabled
                || input.spend_reset_policy.is_some())
        {
            return Err(key_denied());
        }
        self.create_key_for(project_id, owner, input).await
    }

    /// 仅用于受信任的单管理员调用；创建默认项目或指定项目的个人密钥，失败时返回校验或存储错误。
    pub async fn create_api_key(&self, input: CreateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let project_id = self
            .resolve_project_id_for_api_key(input.project_id.as_deref())
            .await?;
        self.create_key_for(project_id, Some(identity::SINGLE_ADMIN_USER_ID), input)
            .await
    }

    async fn create_key_for(
        &self,
        project_id: String,
        owner_user_id: Option<&str>,
        input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let name = normalize_name(&input.name, "api key name")?;
        let key = normalize_api_key(input.key)?;
        if let Some(key) = key.as_deref() {
            self.ensure_api_key_unique(None, key).await?;
        }
        let rpm_limit = validate_rpm_limit(input.rpm_limit)?;
        let expires_at = normalize_api_key_expiry(input.expires_at)?;
        self.ensure_api_key_name_unique(&project_id, None, &name)
            .await?;
        let result = self
            .api_keys_store()?
            .create(
                owner_user_id,
                stravia_core::db::models::CreateApiKey {
                    key,
                    name,
                    project_id: Some(project_id),
                    rpm_limit,
                    transparent_injection_enabled: input.transparent_injection_enabled,
                    history_recall_enabled: input.history_recall_enabled,
                    expires_at,
                    spend_limit: input.spend_limit,
                    spend_reset_policy: input.spend_reset_policy,
                },
            )
            .await?;
        self.gw.principal_admission.set_limit(&result.id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(result)
    }

    /// 仅向获授权的管理会话交付当前项目中的密钥。按同一快照检查归属与权限。
    pub async fn reveal_api_key(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<String> {
        Ok(self
            .authorized_reveal(principal, authorizer, id, scope)
            .await?
            .token)
    }

    /// 审批预检只交付实际项目；消费后必须以此项目重新校验，不能跟随改绑。
    pub async fn reveal_project(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<String> {
        Ok(self
            .authorized_reveal(principal, authorizer, id, scope)
            .await?
            .project_id)
    }

    async fn authorized_reveal(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        id: &str,
        scope: Option<&str>,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let key = self
            .find_scoped_api_key(id, scope)
            .await
            .context(RevealReadFailed)?
            .with_context(crate::AdminError::missing_api_key)?;
        authorize_existing_key(
            principal,
            authorizer,
            AdminAction::RevealCredentials,
            scope,
            &key,
        )
        .await?;
        Ok(key)
    }

    /// Global edit; name collisions are checked against the destination project.
    /// 禁用提交后即使资源清理失败也不恢复 Key，此时返回清理错误。
    pub async fn update_api_key(
        &self,
        id: &str,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let current = self.get_api_key(id).await?;
        self.persist_key_update(save, current, input).await
    }

    /// 在同一写锁内校验来源和目标项目权限。项目工作台不能改绑，跨项目改绑自动撤销历史回看。
    /// 禁用提交后即使资源清理失败也不恢复 Key，此时返回清理错误。
    pub async fn update_scoped_api_key(
        &self,
        principal: &AdminPrincipal,
        authorizer: &dyn AdminAuthorizer,
        id: &str,
        scope: Option<&str>,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        let current = self.scoped_api_key(id, scope).await?;
        if scope.is_some() {
            check_project_binding(&current.project_id, input.project_id.as_deref())?;
        }
        let owner = current.owner_user_id.as_deref();
        let access =
            authorize_existing_key(principal, authorizer, AdminAction::Write, scope, &current)
                .await?;
        // 自助操作只允许重命名或轮换；其他字段即使显式清空也不能覆盖管理设置。
        if access == ApiKeyAccess::Own
            && !matches!(
                &input,
                UpdateApiKey {
                    name: _,
                    key: _,
                    project_id: None,
                    rpm_limit: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                }
            )
        {
            return Err(key_denied());
        }
        if let Some(target) = input.project_id.as_deref().map(str::trim)
            && target != current.project_id
            && !target.is_empty()
            && authorize_key_write(
                principal,
                authorizer,
                AdminAction::Write,
                Some(id),
                target,
                owner,
            )
            .await?
                != ApiKeyAccess::All
        {
            return Err(key_denied());
        }
        self.persist_key_update(save, current, input).await
    }

    async fn persist_key_update(
        &self,
        save: tokio::sync::MutexGuard<'static, ()>,
        current: ApiKeyWithBindings,
        input: UpdateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let id = current.id.as_str();
        let name = normalize_name(&input.name.unwrap_or(current.name), "api key name")?;
        let key = match input.key {
            Some(value) => {
                let key = normalize_api_key(Some(value))?.context("API key is required")?;
                self.ensure_api_key_unique(Some(id), &key).await?;
                Some(key)
            }
            None => None,
        };
        let rpm_limit = match input.rpm_limit {
            Some(value) => validate_rpm_limit(value)?,
            None => current.rpm_limit,
        };
        let is_enabled = input.is_enabled.unwrap_or(current.is_enabled);
        let transparent_injection_enabled = input
            .transparent_injection_enabled
            .unwrap_or(current.transparent_injection_enabled);
        let expires_at = match input.expires_at {
            Some(value) => Some(normalize_api_key_expiry(value)?),
            None => None,
        };
        let project_id = match input.project_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    anyhow::bail!("project_id must not be empty");
                }
                Some(self.resolve_project_id_for_api_key(Some(trimmed)).await?)
            }
            None => None,
        };
        self.ensure_api_key_name_unique(
            project_id.as_deref().unwrap_or(&current.project_id),
            Some(id),
            &name,
        )
        .await?;
        let revoke = input.is_enabled == Some(false);
        let update = UpdateApiKey {
            key,
            name: Some(name),
            project_id,
            rpm_limit: Some(rpm_limit),
            is_enabled: Some(is_enabled),
            transparent_injection_enabled: Some(transparent_injection_enabled),
            history_recall_enabled: input.history_recall_enabled,
            expires_at,
            spend_limit: input.spend_limit,
            spend_reset_policy: input.spend_reset_policy,
        };
        if revoke {
            let admin = self.clone();
            return self
                .commit_revocation(save, KeyRevocation::Disable, async move {
                    let result = admin.api_keys_store()?.update(&current.id, update).await?;
                    admin
                        .gw
                        .principal_admission
                        .set_limit(&current.id, rpm_limit);
                    Ok((current.id, result))
                })
                .await;
        }
        let result = self.api_keys_store()?.update(id, update).await?;
        self.gw.principal_admission.set_limit(id, rpm_limit);
        stravia_core::storage::bump_config_epoch(self.gw.storage.settings())
            .await
            .context(OperationCommitted)?;
        Ok(result)
    }

    // 调用方持有 CONFIG_WRITE。控制台和 CLI 操作共享密钥均额外要求项目安全管理权限。
    async fn check_key_target(
        &self,
        id: &str,
        scope: Option<&str>,
        actor: Option<(&AdminPrincipal, &dyn AdminAuthorizer)>,
        action: AdminAction,
    ) -> anyhow::Result<()> {
        let current = self.scoped_api_key(id, scope).await?;
        if let Some((principal, authorizer)) = actor {
            let reset = action == AdminAction::Write;
            let access =
                authorize_existing_key(principal, authorizer, action, scope, &current).await?;
            if reset && access == ApiKeyAccess::Own {
                return Err(key_denied());
            }
        }
        Ok(())
    }

    /// 清零指定范围内的密钥消费。HTTP 入口必须传入已认证主体与授权器；越界、拒绝或存储失败返回错误。
    pub async fn reset_scoped_api_key_spend(
        &self,
        id: &str,
        scope: Option<&str>,
        cli: Option<(&AdminPrincipal, &dyn AdminAuthorizer)>,
    ) -> anyhow::Result<stravia_core::storage::traits::ApiKeySpend> {
        let _save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        self.check_key_target(id, scope, cli, AdminAction::Write)
            .await?;
        self.reset_api_key_spend(id).await
    }

    /// Delete a key from the global management view.
    /// 删除提交后即使资源清理失败也不恢复 Key，此时返回清理错误。
    pub async fn delete_api_key(&self, id: &str) -> anyhow::Result<()> {
        self.delete_scoped_api_key(id, None, None).await
    }

    /// 删除指定范围内的密钥。HTTP 入口必须传入已认证主体与授权器；越界、拒绝或存储失败返回错误。
    /// 删除提交后即使资源清理失败也不恢复 Key，此时返回清理错误。
    pub async fn delete_scoped_api_key(
        &self,
        id: &str,
        scope: Option<&str>,
        cli: Option<(&AdminPrincipal, &dyn AdminAuthorizer)>,
    ) -> anyhow::Result<()> {
        let save = stravia_core::rpm::CONFIG_WRITE.lock().await;
        // 仅受信任的内部全局删除允许目标已不存在；HTTP 和 CLI 对缺失或越界统一返回 404。
        if cli.is_none() && scope.is_none() {
            if self.api_keys_store()?.get(id).await?.is_none() {
                return Ok(());
            }
        } else {
            self.check_key_target(id, scope, cli, AdminAction::Delete)
                .await?;
        }
        let admin = self.clone();
        let id = id.to_owned();
        self.commit_revocation(save, KeyRevocation::Delete, async move {
            admin.api_keys_store()?.delete(&id).await?;
            admin.gw.principal_admission.remove_principal(&id);
            Ok((id, ()))
        })
        .await
    }

    // 从提交到取消、通知完成都由网关持有写锁，避免管理请求断开或并发重新启用截断撤销。
    async fn commit_revocation<T: Send + 'static>(
        &self,
        save: tokio::sync::MutexGuard<'static, ()>,
        kind: KeyRevocation,
        write: impl Future<Output = anyhow::Result<(String, T)>> + Send + 'static,
    ) -> anyhow::Result<T> {
        let storage = std::sync::Arc::clone(&self.gw.storage);
        let hook = self.gw.resource_lifecycle_hook();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.gw.lifecycle.spawn(async move {
            let _save = save;
            let outcome = async {
                let (id, result) = write.await?;
                stravia_core::tool_composition::cancel_principal(
                    &stravia_runtime_contract::Principal::new(&id),
                );
                let cleanup = async {
                    let Some(hook) = hook else { return Ok(()) };
                    match kind {
                        KeyRevocation::Disable => hook.key_disabled(&id).await,
                        KeyRevocation::Delete => hook.key_deleted(&id).await,
                    }
                };
                // 一个通知失败不得跳过另一个；两者都发生在授权投影失效之后。
                let (resources, epoch) = tokio::join!(
                    cleanup,
                    stravia_core::storage::bump_config_epoch(storage.settings())
                );
                if let Err(error) = &epoch {
                    tracing::warn!(%error, "config notification failed after key revocation");
                }
                resources
                    .context("API key revoked but associated resource cleanup failed")
                    .context(OperationCommitted)?;
                epoch
                    .context("API key revoked but config notification failed")
                    .context(OperationCommitted)?;
                Ok(result)
            }
            .await;
            if let Err(Err(error)) = tx.send(outcome) {
                tracing::warn!(%error, "key revocation failed after caller disconnected");
            }
        });
        rx.await.context("key revocation interrupted")?
    }

    async fn ensure_api_key_name_unique(
        &self,
        project_id: &str,
        exclude_id: Option<&str>,
        name: &str,
    ) -> anyhow::Result<()> {
        if self
            .api_keys_store()?
            .exists_by_name(project_id, name, exclude_id)
            .await?
        {
            return Err(AdminErrorKind::Conflict.error(
                "API_KEY_NAME_CONFLICT",
                &format!("api key name already exists: {name}"),
                serde_json::json!({ "name": name }),
            ));
        }
        Ok(())
    }

    async fn ensure_api_key_unique(
        &self,
        exclude_id: Option<&str>,
        key: &str,
    ) -> anyhow::Result<()> {
        if self
            .api_keys_store()?
            .exists_by_key(key, exclude_id)
            .await?
        {
            anyhow::bail!(AdminErrorKind::Conflict.plain("API key already exists"));
        }
        Ok(())
    }
    pub(super) fn api_keys_store(
        &self,
    ) -> anyhow::Result<&dyn stravia_core::storage::traits::ApiKeyStore> {
        self.gw
            .storage
            .api_keys()
            .context("selected storage backend does not support api key management")
    }
}

fn check_project_binding(scope: &str, requested: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        !scope.is_empty() && requested.is_none_or(|id| id.trim() == scope),
        "project_id must match the current project"
    );
    Ok(())
}

fn validate_rpm_limit(value: Option<i32>) -> anyhow::Result<Option<i32>> {
    if value.is_some_and(|limit| limit <= 0) {
        anyhow::bail!("RPM limit must be a positive integer");
    }
    Ok(value)
}

fn normalize_api_key(value: Option<String>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        anyhow::bail!("API key must not be empty");
    }
    Ok(Some(value.to_owned()))
}

fn normalize_api_key_expiry(value: Option<String>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let parsed = super::auth_data::parse_datetime_utc(value)
        .context("invalid API key expiration; expected RFC 3339")?;
    Ok(Some(
        parsed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    ))
}

#[cfg(test)]
mod resource_lifecycle_tests;

#[cfg(test)]
mod expiry_tests {
    use super::normalize_api_key_expiry;
    use crate::GatewayAdminExt;
    use stravia_core::Gateway;

    #[test]
    fn api_key_expiry_is_validated_and_normalized() {
        assert_eq!(
            normalize_api_key_expiry(Some("2030-01-02T03:04:05+08:00".into()))
                .expect("valid expiration")
                .as_deref(),
            Some("2030-01-01T19:04:05Z")
        );
        assert!(normalize_api_key_expiry(Some("not-a-date".into())).is_err());
        assert_eq!(
            normalize_api_key_expiry(Some("  ".into())).expect("empty clears expiration"),
            None
        );
    }

    #[tokio::test]
    async fn api_key_rpm_limit_crud_uses_nullable_tri_state() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();
        let created = admin
            .create_api_key(stravia_core::db::models::CreateApiKey {
                project_id: None,
                key: None,
                name: "RPM test".into(),
                rpm_limit: None,
                expires_at: None,
                transparent_injection_enabled: false,
                history_recall_enabled: false,
                spend_limit: None,
                spend_reset_policy: None,
            })
            .await
            .expect("API key");
        assert_eq!(created.rpm_limit, None);

        let set = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: Some(Some(3)),
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("set RPM limit");
        assert_eq!(set.rpm_limit, Some(3));

        let preserved = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: None,
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("preserve RPM limit");
        assert_eq!(preserved.rpm_limit, Some(3));

        let cleared = admin
            .update_api_key(
                &created.id,
                stravia_core::db::models::UpdateApiKey {
                    project_id: None,
                    key: None,
                    name: None,
                    rpm_limit: Some(None),
                    is_enabled: None,
                    transparent_injection_enabled: None,
                    history_recall_enabled: None,
                    expires_at: None,
                    spend_limit: None,
                    spend_reset_policy: None,
                },
            )
            .await
            .expect("clear RPM limit");
        assert_eq!(cleared.rpm_limit, None);

        for (name, rpm_limit) in [
            ("Invalid zero RPM", Some(0)),
            ("Invalid negative RPM", Some(-1)),
        ] {
            assert!(
                admin
                    .create_api_key(stravia_core::db::models::CreateApiKey {
                        project_id: None,
                        key: None,
                        name: name.into(),
                        rpm_limit,
                        expires_at: None,
                        transparent_injection_enabled: false,
                        history_recall_enabled: false,
                        spend_limit: None,
                        spend_reset_policy: None,
                    })
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn api_key_crud_accepts_custom_and_replacement_keys() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();

        let created = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "key": " custom-client-key ",
                    "name": "Custom key"
                }))
                .expect("custom API key input"),
            )
            .await
            .expect("create custom API key");
        assert_eq!(created.token, "custom-client-key");
        let preview = admin.api_key_json(&created).await.unwrap();
        assert!(preview.get("key").is_none());
        assert!(!preview.to_string().contains(&created.token));
        assert_eq!(
            preview
                .get("key_preview")
                .and_then(serde_json::Value::as_str),
            Some("custom••••••••-key")
        );

        let updated = admin
            .update_api_key(
                &created.id,
                serde_json::from_value(serde_json::json!({
                    "key": "replacement-client-key"
                }))
                .expect("replacement API key input"),
            )
            .await
            .expect("replace API key");
        assert_eq!(updated.token, "replacement-client-key");

        let duplicate = admin
            .create_api_key(
                serde_json::from_value(serde_json::json!({
                    "key": "replacement-client-key",
                    "name": "Duplicate key"
                }))
                .expect("duplicate API key input"),
            )
            .await
            .expect_err("duplicate API key must be rejected");
        assert!(duplicate.to_string().contains("API key already exists"));
    }

    #[tokio::test]
    async fn history_recall_grant_never_follows_a_key_to_another_project() -> anyhow::Result<()> {
        use stravia_core::db::models::{CreateApiKey, CreateProject, UpdateApiKey};

        let data_dir = tempfile::tempdir()?;
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await?;
        let admin = gateway.admin();
        let project = admin
            .create_project(CreateProject {
                name: "Other project".into(),
                ..Default::default()
            })
            .await?;
        let key = admin
            .create_api_key(CreateApiKey {
                name: "Recall".into(),
                history_recall_enabled: true,
                ..Default::default()
            })
            .await?;
        assert!(key.history_recall_enabled);
        let auth = admin.gw.storage.auth().expect("auth store");
        let access = auth.find_api_key(&key.token).await?.expect("key by token");
        assert!(access.history_recall_enabled);

        for project_id in [None, Some(key.project_id.clone())] {
            let updated = admin
                .update_api_key(
                    &key.id,
                    UpdateApiKey {
                        project_id,
                        rpm_limit: Some(Some(10)),
                        ..Default::default()
                    },
                )
                .await?;
            assert!(updated.history_recall_enabled);
        }

        for (target, requested) in [(project.id, Some(true)), (key.project_id, None)] {
            let moved = admin
                .update_api_key(
                    &key.id,
                    UpdateApiKey {
                        project_id: Some(target.clone()),
                        history_recall_enabled: requested,
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(moved.project_id, target);
            assert!(!moved.history_recall_enabled);
            let access = auth.find_api_key_by_id(&key.id).await?.expect("key by id");
            assert_eq!(access.project_id, target);
            assert!(!access.history_recall_enabled);

            for enabled in [true, false, true] {
                let updated = admin
                    .update_api_key(
                        &key.id,
                        UpdateApiKey {
                            history_recall_enabled: Some(enabled),
                            ..Default::default()
                        },
                    )
                    .await?;
                assert_eq!(updated.history_recall_enabled, enabled);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn api_key_crud_uses_transparent_injection_without_capability_grants() {
        let data_dir = tempfile::tempdir().expect("temporary data dir");
        let gateway = Gateway::new(stravia_core::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("gateway");
        let admin = gateway.admin();

        let empty = admin
            .create_api_key(serde_json::from_value(serde_json::json!({ "name": "Empty" })).unwrap())
            .await
            .expect("create without injections");
        assert!(!empty.transparent_injection_enabled);
        assert!(!empty.history_recall_enabled);
        assert_eq!(
            empty.project_id,
            stravia_core::db::models::DEFAULT_PROJECT_ID
        );

        let project = admin
            .create_project(stravia_core::db::models::CreateProject {
                name: "Injection project".into(),
                ..Default::default()
            })
            .await
            .expect("project");
        let create = serde_json::from_value(serde_json::json!({
            "name": "Transparent injection",
            "project_id": project.id,
            "transparent_injection_enabled": true
        }))
        .expect("new API key contract");
        let created = admin.create_api_key(create).await.expect("API key");
        let created_json = serde_json::to_value(&created).expect("API key JSON");
        assert_eq!(created_json["transparent_injection_enabled"], true);
        assert_eq!(created_json["project_id"], project.id);

        for enabled in [false, true] {
            let updated = admin
                .update_api_key(
                    &created.id,
                    serde_json::from_value(serde_json::json!({
                        "transparent_injection_enabled": enabled
                    }))
                    .unwrap(),
                )
                .await
                .expect("toggle injection without changing project");
            assert_eq!(updated.project_id, project.id);
            assert_eq!(updated.transparent_injection_enabled, enabled);
            let stored = admin.get_api_key(&created.id).await.expect("stored key");
            assert_eq!(stored.transparent_injection_enabled, enabled);
        }

        for invalid in [serde_json::json!(["web_search"]), serde_json::json!("true")] {
            assert!(
                serde_json::from_value::<stravia_core::db::models::CreateApiKey>(
                    serde_json::json!({
                        "name": "Invalid", "transparent_injection_enabled": invalid
                    })
                )
                .is_err()
            );
            assert!(
                serde_json::from_value::<stravia_core::db::models::UpdateApiKey>(
                    serde_json::json!({
                        "transparent_injection_enabled": invalid
                    })
                )
                .is_err()
            );
        }

        for legacy_field in [
            "transparent_injections",
            "model_ids",
            "allow_all_models",
            "allow_web_research",
            "allow_media_understanding",
            "web_search_injection_enabled",
            "inject_web_search",
            "inject_media_understanding",
            "inject_media_generation",
        ] {
            assert!(created_json.get(legacy_field).is_none());
            assert!(
                serde_json::from_value::<stravia_core::db::models::CreateApiKey>(
                    serde_json::json!({ "name": "Legacy", legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the create contract"
            );
            assert!(
                serde_json::from_value::<stravia_core::db::models::UpdateApiKey>(
                    serde_json::json!({ legacy_field: true })
                )
                .is_err(),
                "{legacy_field} must not remain in the update contract"
            );
        }
    }
}
