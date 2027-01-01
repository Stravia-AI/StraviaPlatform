use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use stravia_core::storage::{
    AdminIdentityRecord, AdminIdentityStore, DynStorage, NewAdminIdentity, NewAdminSession,
};

pub mod cli;

const ACCESS_LIFETIME_SECONDS: i64 = 15 * 60;
const SESSION_LIFETIME_SECONDS: i64 = 7 * 24 * 60 * 60;
const ROLE_ADMIN: &str = "admin";

#[derive(Clone)]
pub struct AdminAuth {
    storage: DynStorage,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[derive(Clone, Serialize)]
pub struct SessionTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_at: i64,
    pub session_expires_at: i64,
    pub session_id: String,
}

#[derive(Clone, Serialize)]
pub struct AdminSession {
    pub session_id: String,
    pub username: Option<String>,
    pub role: String,
}

/// Outcome returned by [`AdminAuthProvider::change_credentials`].
///
/// When `sessions_revoked` is `true` (e.g. after a password change), callers must clear session
/// cookies and require re-authentication. When `false` (username-only change), the caller's
/// current session remains active with the updated `username`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CredentialChangeResult {
    pub username: Option<String>,
    pub sessions_revoked: bool,
}

impl AdminSession {
    /// 是否允许在命中详情中查看明文。当前唯一的角色是管理员；后续 RBAC 只改这里。
    pub fn may_reveal_credentials(&self) -> bool {
        self.role == ROLE_ADMIN
    }
}

pub(crate) const SINGLE_ADMIN_USER_ID: &str = "instance-admin";

/// Authenticated management principal returned by an [`AdminAuthProvider`].
///
/// Management identities are strictly isolated from inference `Principal` / API key identities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPrincipal {
    pub user_id: String,
    pub session_id: String,
    pub username: Option<String>,
    pub roles: Vec<String>,
    pub project_scopes: Option<Vec<String>>,
}

impl AdminPrincipal {
    pub fn from_single_admin_session(session: AdminSession) -> Self {
        Self {
            user_id: SINGLE_ADMIN_USER_ID.to_string(),
            session_id: session.session_id,
            username: session.username,
            roles: vec![session.role],
            project_scopes: None,
        }
    }

    pub(crate) async fn may_read_project(
        &self,
        authorizer: &dyn AdminAuthorizer,
        id: &str,
    ) -> bool {
        self.project_scopes
            .as_ref()
            .is_none_or(|scopes| scopes.iter().any(|scope| scope == id))
            && authorizer
                .authorize(
                    self,
                    AdminAction::Read,
                    &AdminResourceRef::project_scoped("project", Some(id), id),
                )
                .await
                .is_ok()
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|candidate| candidate == role)
    }

    /// 只有未限定项目范围的管理员能管理整个实例；空的范围列表也不授权。
    pub fn is_instance_admin(&self) -> bool {
        self.has_role(ROLE_ADMIN) && self.project_scopes.is_none()
    }

    pub fn to_session(&self) -> AdminSession {
        let role = if self.is_instance_admin() {
            ROLE_ADMIN.to_string()
        } else {
            self.roles
                .iter()
                .find(|role| *role != ROLE_ADMIN)
                .cloned()
                .unwrap_or_default()
        };
        AdminSession {
            session_id: self.session_id.clone(),
            username: self.username.clone(),
            role,
        }
    }
}

/// Coarse management action evaluated by [`AdminAuthorizer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdminAction {
    Read,
    Write,
    Delete,
    ManageSecurity,
    RevealCredentials,
    ManageSystem,
    Custom(String),
}

/// Resource target evaluated by [`AdminAuthorizer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminResourceRef<'a> {
    pub kind: &'a str,
    pub id: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

impl<'a> AdminResourceRef<'a> {
    pub fn project_scoped(kind: &'a str, id: Option<&'a str>, project_id: &'a str) -> Self {
        Self {
            kind,
            id,
            project_id: Some(project_id),
        }
    }

    pub fn new(kind: &'a str, id: Option<&'a str>) -> Self {
        Self {
            kind,
            id,
            project_id: None,
        }
    }
}

/// Fail-closed authorization denial returned by [`AdminAuthorizer::authorize`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AuthorizationDenied {
    pub code: String,
    pub message: String,
}

impl AuthorizationDenied {
    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Extension seam for authenticating management users and managing sessions.
///
/// Community Edition uses [`SingleAdminAuthProvider`], preserving ADR-0040 single-admin behavior.
#[async_trait::async_trait]
pub trait AdminAuthProvider: Send + Sync {
    /// Stable identifier of the active admin authentication mode (e.g. `"single_admin"`).
    fn auth_mode(&self) -> &'static str {
        "single_admin"
    }

    /// 按声明顺序尝试额外会话 Cookie，未认证时再尝试原生会话。仅声明合法且互异的名称。
    /// 登出或凭据变更撤销会话时，服务端清除当前主机 Path=/ 的额外 Cookie；其他范围由宿主清理。
    fn session_cookie_names(&self) -> &[&str] {
        &[]
    }

    async fn authenticate(&self, access_token: &str) -> Result<AdminPrincipal, AuthError>;

    /// 按稳定 ID 读取当前有效用户及凭据代次，不缓存角色或项目权限。
    /// 批准及设备管理须核对原会话与代次；后续调用使用独立授权 ID。未接入的宿主默认拒绝。
    /// 停用用户时须拒绝访问并持久化递增代次，重新启用也不得使先前的授权复活。
    async fn cli_user(
        &self,
        _user_id: &str,
        _grant_id: &str,
        _approving_session: Option<&str>,
    ) -> Result<(AdminPrincipal, i64), AuthError> {
        Err(AuthError::Unauthorized)
    }

    async fn login(&self, username: &str, password: &str) -> Result<SessionTokens, AuthError>;

    async fn refresh(&self, refresh_token: &str) -> Result<SessionTokens, AuthError>;

    async fn logout(&self, session_id: &str) -> Result<(), AuthError>;

    /// Updates the authenticated user's username, password, or both after verifying `current_password`.
    ///
    /// At least one of `username` or `password` must be `Some`. Changing the password must revoke
    /// all active sessions and set `sessions_revoked = true`.
    async fn change_credentials(
        &self,
        principal: &AdminPrincipal,
        current_password: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<CredentialChangeResult, AuthError>;
}

/// Extension seam for authorizing management actions on resources.
///
/// Implementations MUST fail closed when an action or resource is not permitted.
#[async_trait::async_trait]
pub trait AdminAuthorizer: Send + Sync {
    /// 仅在能保证所有项目（含历史和未来项目）都没有局部拒绝时允许无筛选统计与观测。
    /// 仍需通过对应资源和路由授权；受限主体不能使用此能力。
    fn allows_unfiltered_reports(&self, _principal: &AdminPrincipal) -> bool {
        false
    }
    async fn authorize(
        &self,
        principal: &AdminPrincipal,
        action: AdminAction,
        resource: &AdminResourceRef<'_>,
    ) -> Result<(), AuthorizationDenied>;
}

/// Default Community Edition [`AdminAuthProvider`] backed by single-instance [`AdminAuth`].
#[derive(Clone)]
pub struct SingleAdminAuthProvider {
    auth: AdminAuth,
}

impl SingleAdminAuthProvider {
    pub fn new(auth: AdminAuth) -> Self {
        Self { auth }
    }

    pub fn inner(&self) -> &AdminAuth {
        &self.auth
    }
}

#[async_trait::async_trait]
impl AdminAuthProvider for SingleAdminAuthProvider {
    async fn authenticate(&self, access_token: &str) -> Result<AdminPrincipal, AuthError> {
        self.auth
            .authenticate(access_token)
            .await
            .map(AdminPrincipal::from_single_admin_session)
    }

    async fn cli_user(
        &self,
        user_id: &str,
        grant_id: &str,
        approving_session: Option<&str>,
    ) -> Result<(AdminPrincipal, i64), AuthError> {
        if user_id != SINGLE_ADMIN_USER_ID {
            return Err(AuthError::Unauthorized);
        }
        let store = self.auth.store()?;
        let identity = store
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        if let Some(id) = approving_session {
            let session = store
                .load_session_by_id(id)
                .await
                .map_err(storage_error)?
                .ok_or(AuthError::Unauthorized)?;
            if session.revoked
                || session.expires_at <= (self.auth.clock)()
                || session.credential_revision != identity.credential_revision
            {
                return Err(AuthError::Unauthorized);
            }
        }
        Ok((
            AdminPrincipal::from_single_admin_session(AdminSession {
                session_id: grant_id.to_owned(),
                username: identity.username,
                role: ROLE_ADMIN.to_owned(),
            }),
            identity.credential_revision,
        ))
    }

    async fn login(&self, username: &str, password: &str) -> Result<SessionTokens, AuthError> {
        self.auth.login(username, password).await
    }

    async fn refresh(&self, refresh_token: &str) -> Result<SessionTokens, AuthError> {
        self.auth.refresh(refresh_token).await
    }

    async fn logout(&self, session_id: &str) -> Result<(), AuthError> {
        self.auth.logout(session_id).await
    }

    async fn change_credentials(
        &self,
        principal: &AdminPrincipal,
        current_password: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<CredentialChangeResult, AuthError> {
        let session = principal.to_session();
        self.auth
            .change_credentials(&session, current_password, username, password)
            .await
    }
}

/// Default Community Edition [`AdminAuthorizer`] permitting only the sole `"admin"` role.
#[derive(Clone, Copy, Debug, Default)]
pub struct SingleAdminAuthorizer;

#[async_trait::async_trait]
impl AdminAuthorizer for SingleAdminAuthorizer {
    fn allows_unfiltered_reports(&self, principal: &AdminPrincipal) -> bool {
        principal.is_instance_admin()
    }
    async fn authorize(
        &self,
        principal: &AdminPrincipal,
        _action: AdminAction,
        _resource: &AdminResourceRef<'_>,
    ) -> Result<(), AuthorizationDenied> {
        if principal.is_instance_admin() {
            Ok(())
        } else {
            Err(AuthorizationDenied::forbidden(
                "forbidden",
                "Administrator role required",
            ))
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid administrator credentials")]
    InvalidCredentials,
    #[error("administrator authorization required")]
    Unauthorized,
    #[error("an administrator already exists")]
    Conflict,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("administrator storage failure")]
    Storage(#[source] anyhow::Error),
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum TokenType {
    Access,
}

#[derive(Serialize, Deserialize)]
struct AccessClaims {
    typ: TokenType,
    sid: String,
    rev: i64,
    iat: i64,
    exp: i64,
}

impl AdminAuth {
    pub fn new(storage: DynStorage) -> Self {
        Self {
            storage,
            clock: Arc::new(system_time_seconds),
        }
    }

    #[cfg(test)]
    fn with_clock(storage: DynStorage, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self { storage, clock }
    }

    pub async fn has_admin(&self) -> Result<bool, AuthError> {
        Ok(self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .is_some())
    }

    pub async fn create_admin(&self, username: &str, password: &str) -> Result<(), AuthError> {
        let username = validate_username(username)?;
        validate_password(password)?;
        let password_hash = hash_password(password).await?;
        let jwt_secret = random_token();
        let created = self
            .store()?
            .create_identity(NewAdminIdentity {
                username: Some(username),
                password_hash: Some(&password_hash),
                jwt_secret: &jwt_secret,
            })
            .await
            .map_err(storage_error)?;
        if !created {
            return Err(AuthError::Conflict);
        }
        Ok(())
    }

    pub async fn ensure_native_admin(&self) -> Result<(), AuthError> {
        if self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .is_some()
        {
            return Ok(());
        }
        let jwt_secret = random_token();
        self.store()?
            .create_identity(NewAdminIdentity {
                username: None,
                password_hash: None,
                jwt_secret: &jwt_secret,
            })
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<SessionTokens, AuthError> {
        let identity = self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::InvalidCredentials)?;
        let (stored_username, password_hash) = match (&identity.username, &identity.password_hash) {
            (Some(username), Some(password_hash)) => (username, password_hash),
            _ => return Err(AuthError::InvalidCredentials),
        };
        let password_valid = verify_password(password, password_hash.clone()).await?;
        if stored_username != username || !password_valid {
            return Err(AuthError::InvalidCredentials);
        }
        self.create_session(&identity).await
    }

    pub async fn login_native(&self) -> Result<SessionTokens, AuthError> {
        let identity = self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        self.create_session(&identity).await
    }

    pub async fn refresh(&self, refresh_token: &str) -> Result<SessionTokens, AuthError> {
        if refresh_token.is_empty() {
            return Err(AuthError::Unauthorized);
        }
        let current_hash = hash_refresh_token(refresh_token);
        let session = self
            .store()?
            .load_session_by_refresh_hash(&current_hash)
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        let now = (self.clock)();
        if session.revoked || session.expires_at <= now {
            return Err(AuthError::Unauthorized);
        }
        let identity = self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        if identity.credential_revision != session.credential_revision {
            return Err(AuthError::Unauthorized);
        }

        let new_refresh_token = random_token();
        let new_refresh_hash = hash_refresh_token(&new_refresh_token);
        let rotated = self
            .store()?
            .rotate_refresh(&session.id, &current_hash, &new_refresh_hash)
            .await
            .map_err(storage_error)?;
        if !rotated {
            return Err(AuthError::Unauthorized);
        }
        self.tokens_for_session(
            &identity,
            &session.id,
            session.expires_at,
            new_refresh_token,
            now,
        )
    }

    pub async fn authenticate(&self, access_token: &str) -> Result<AdminSession, AuthError> {
        let identity = self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        validation.leeway = 0;
        validation.set_required_spec_claims(&["exp"]);
        let decoding_key = DecodingKey::from_secret(identity.jwt_secret.as_bytes())
            .map_err(|_| AuthError::Unauthorized)?;
        let claims = decode::<AccessClaims>(access_token, &decoding_key, &validation)
            .map_err(|_| AuthError::Unauthorized)?
            .claims;
        let now = (self.clock)();
        if claims.typ != TokenType::Access || claims.exp <= now || claims.iat > now {
            return Err(AuthError::Unauthorized);
        }
        let session = self
            .store()?
            .load_session_by_id(&claims.sid)
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        if session.revoked
            || session.expires_at <= now
            || session.credential_revision != claims.rev
            || identity.credential_revision != claims.rev
        {
            return Err(AuthError::Unauthorized);
        }
        Ok(AdminSession {
            session_id: session.id,
            username: identity.username,
            role: ROLE_ADMIN.to_string(),
        })
    }

    pub async fn logout(&self, session_id: &str) -> Result<(), AuthError> {
        self.store()?
            .revoke_session(session_id)
            .await
            .map_err(storage_error)
    }

    /// Updates the current account's username, password, or both.
    ///
    /// Password updates always increment `credential_revision` and revoke all active sessions.
    /// Username-only updates preserve active sessions while checking `credential_revision` to
    /// guard against concurrent password changes or recovery.
    pub async fn change_credentials(
        &self,
        session: &AdminSession,
        current_password: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<CredentialChangeResult, AuthError> {
        let next_username = username.map(validate_username).transpose()?;
        if let Some(password) = password {
            validate_password(password)?;
        }
        if next_username.is_none() && password.is_none() {
            return Err(AuthError::InvalidInput(
                "username or password change is required".to_string(),
            ));
        }
        let stored_session = self
            .store()?
            .load_session_by_id(&session.session_id)
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        let now = (self.clock)();
        if stored_session.revoked || stored_session.expires_at <= now {
            return Err(AuthError::Unauthorized);
        }
        let identity = self
            .store()?
            .load_identity()
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::Unauthorized)?;
        if identity.credential_revision != stored_session.credential_revision {
            return Err(AuthError::Unauthorized);
        }
        let password_hash = identity
            .password_hash
            .ok_or(AuthError::InvalidCredentials)?;
        if !verify_password(current_password, password_hash).await? {
            return Err(AuthError::InvalidCredentials);
        }
        if identity.username.is_none() {
            return Err(AuthError::InvalidCredentials);
        }
        if let Some(password) = password {
            let new_password_hash = hash_password(password).await?;
            let committed_username = self
                .store()?
                .update_credentials_and_revoke_all(
                    identity.credential_revision,
                    next_username,
                    &new_password_hash,
                )
                .await
                .map_err(storage_error)?
                .ok_or(AuthError::Unauthorized)?;
            Ok(CredentialChangeResult {
                username: committed_username,
                sessions_revoked: true,
            })
        } else {
            let target_username = next_username.ok_or_else(|| {
                AuthError::InvalidInput("username or password change is required".to_string())
            })?;
            let updated = self
                .store()?
                .update_username(identity.credential_revision, target_username)
                .await
                .map_err(storage_error)?;
            if !updated {
                return Err(AuthError::Unauthorized);
            }
            Ok(CredentialChangeResult {
                username: Some(target_username.to_string()),
                sessions_revoked: false,
            })
        }
    }

    pub async fn recover_credentials(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(), AuthError> {
        let username = validate_username(username)?;
        validate_password(password)?;
        let password_hash = hash_password(password).await?;
        let updated = self
            .store()?
            .recover_credentials_and_revoke_all(username, &password_hash)
            .await
            .map_err(storage_error)?;
        if !updated {
            return Err(AuthError::Conflict);
        }
        Ok(())
    }

    async fn create_session(
        &self,
        identity: &AdminIdentityRecord,
    ) -> Result<SessionTokens, AuthError> {
        let now = (self.clock)();
        let session_expires_at = now
            .checked_add(SESSION_LIFETIME_SECONDS)
            .ok_or_else(|| AuthError::Storage(anyhow::anyhow!("system clock is out of range")))?;
        let session_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::ADM,
        );
        let refresh_token = random_token();
        let refresh_hash = hash_refresh_token(&refresh_token);
        let created = self
            .store()?
            .create_session(NewAdminSession {
                id: &session_id,
                credential_revision: identity.credential_revision,
                refresh_hash: &refresh_hash,
                expires_at: session_expires_at,
            })
            .await
            .map_err(storage_error)?;
        if !created {
            return Err(AuthError::Unauthorized);
        }
        self.tokens_for_session(
            identity,
            &session_id,
            session_expires_at,
            refresh_token,
            now,
        )
    }

    fn tokens_for_session(
        &self,
        identity: &AdminIdentityRecord,
        session_id: &str,
        session_expires_at: i64,
        refresh_token: String,
        now: i64,
    ) -> Result<SessionTokens, AuthError> {
        let access_expires_at = now
            .checked_add(ACCESS_LIFETIME_SECONDS)
            .map(|expiry| expiry.min(session_expires_at))
            .ok_or_else(|| AuthError::Storage(anyhow::anyhow!("system clock is out of range")))?;
        if access_expires_at <= now {
            return Err(AuthError::Unauthorized);
        }
        let claims = AccessClaims {
            typ: TokenType::Access,
            sid: session_id.to_string(),
            rev: identity.credential_revision,
            iat: now,
            exp: access_expires_at,
        };
        let encoding_key =
            EncodingKey::from_secret(identity.jwt_secret.as_bytes()).map_err(|error| {
                AuthError::Storage(
                    anyhow::Error::new(error).context("failed to sign administrator access token"),
                )
            })?;
        let access_token =
            encode(&Header::new(Algorithm::HS256), &claims, &encoding_key).map_err(|error| {
                AuthError::Storage(
                    anyhow::Error::new(error).context("failed to sign administrator access token"),
                )
            })?;
        Ok(SessionTokens {
            access_token,
            refresh_token,
            access_expires_at,
            session_expires_at,
            session_id: session_id.to_string(),
        })
    }

    fn store(&self) -> Result<&dyn AdminIdentityStore, AuthError> {
        self.storage.admin_identity().ok_or_else(|| {
            AuthError::Storage(anyhow::anyhow!(
                "selected storage backend does not support administrator identity"
            ))
        })
    }
}

fn storage_error(error: anyhow::Error) -> AuthError {
    AuthError::Storage(error)
}

fn validate_username(username: &str) -> Result<&str, AuthError> {
    let username = username.trim();
    if username.is_empty() {
        return Err(AuthError::InvalidInput(
            "username must not be empty".to_string(),
        ));
    }
    if username.len() > 256 {
        return Err(AuthError::InvalidInput("username is too long".to_string()));
    }
    Ok(username)
}

fn validate_password(password: &str) -> Result<(), AuthError> {
    if password.is_empty() {
        return Err(AuthError::InvalidInput(
            "password must not be empty".to_string(),
        ));
    }
    if password.len() > 4096 {
        return Err(AuthError::InvalidInput("password is too long".to_string()));
    }
    Ok(())
}

async fn hash_password(password: &str) -> Result<String, AuthError> {
    let password = password.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(&password)
            .map(|hash| hash.to_string())
            .map_err(|error| anyhow::anyhow!("failed to hash administrator password: {error}"))
    })
    .await
    .map_err(|error| AuthError::Storage(anyhow::Error::new(error)))?
    .map_err(AuthError::Storage)
}

async fn verify_password(password: &str, password_hash: String) -> Result<bool, AuthError> {
    let password = password.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        let parsed = PasswordHash::new(&password_hash).map_err(|error| {
            anyhow::anyhow!("invalid stored administrator password hash: {error}")
        })?;
        Ok(Argon2::default()
            .verify_password(&password, &parsed)
            .is_ok())
    })
    .await
    .map_err(|error| AuthError::Storage(anyhow::Error::new(error)))?
    .map_err(AuthError::Storage)
}

fn random_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn hash_refresh_token(refresh_token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(refresh_token.as_bytes()))
}

fn system_time_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;
    use stravia_core::storage::SqliteStorage;

    async fn auth_at(now: i64) -> (AdminAuth, Arc<AtomicI64>) {
        let pool = stravia_core::test_support::migrated_sqlite_pool_unleased()
            .await
            .expect("in-memory SQLite");
        let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool));
        let now = Arc::new(AtomicI64::new(now));
        let clock_now = Arc::clone(&now);
        let clock = Arc::new(move || clock_now.load(Ordering::SeqCst));
        (AdminAuth::with_clock(storage, clock), now)
    }

    #[tokio::test]
    async fn access_and_session_expire_at_the_exact_contract_boundaries() {
        let start = 1_900_000_000;
        let (auth, now) = auth_at(start).await;
        auth.create_admin("admin", "correct horse battery staple")
            .await
            .expect("create administrator");
        let first = auth
            .login("admin", "correct horse battery staple")
            .await
            .expect("login");

        now.store(start + ACCESS_LIFETIME_SECONDS - 1, Ordering::SeqCst);
        auth.authenticate(&first.access_token)
            .await
            .expect("access valid immediately before expiry");
        now.store(start + ACCESS_LIFETIME_SECONDS, Ordering::SeqCst);
        assert!(matches!(
            auth.authenticate(&first.access_token).await,
            Err(AuthError::Unauthorized)
        ));

        now.store(start + SESSION_LIFETIME_SECONDS - 1, Ordering::SeqCst);
        let final_tokens = auth
            .refresh(&first.refresh_token)
            .await
            .expect("refresh immediately before session expiry");
        assert_eq!(
            final_tokens.access_expires_at,
            start + SESSION_LIFETIME_SECONDS
        );
        now.store(start + SESSION_LIFETIME_SECONDS, Ordering::SeqCst);
        assert!(matches!(
            auth.authenticate(&final_tokens.access_token).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(matches!(
            auth.refresh(&final_tokens.refresh_token).await,
            Err(AuthError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn concurrent_refresh_has_one_winner_without_revoking_its_session() {
        let (auth, _now) = auth_at(1_900_000_000).await;
        auth.create_admin("admin", "correct horse battery staple")
            .await
            .expect("create administrator");
        let initial = auth
            .login("admin", "correct horse battery staple")
            .await
            .expect("login");

        let left_auth = auth.clone();
        let left_token = initial.refresh_token.clone();
        let right_auth = auth.clone();
        let right_token = initial.refresh_token;
        let (left, right) = tokio::join!(
            left_auth.refresh(&left_token),
            right_auth.refresh(&right_token)
        );
        let winner = match (left, right) {
            (Ok(tokens), Err(AuthError::Unauthorized))
            | (Err(AuthError::Unauthorized), Ok(tokens)) => tokens,
            _ => panic!("exactly one concurrent refresh must succeed"),
        };

        auth.authenticate(&winner.access_token)
            .await
            .expect("winning refresh keeps session valid");
        auth.refresh(&winner.refresh_token)
            .await
            .expect("winning refresh token remains usable");
    }

    #[tokio::test]
    async fn concurrent_creation_preserves_the_single_administrator() {
        let (auth, _now) = auth_at(1_900_000_000).await;
        let left = auth.clone();
        let right = auth.clone();
        let (left, right) = tokio::join!(
            left.create_admin("left", "left-password"),
            right.create_admin("right", "right-password")
        );
        assert!(matches!(
            (&left, &right),
            (Ok(()), Err(AuthError::Conflict)) | (Err(AuthError::Conflict), Ok(()))
        ));
        let left_login = auth.login("left", "left-password").await;
        let right_login = auth.login("right", "right-password").await;
        assert!(left_login.is_ok() ^ right_login.is_ok());
    }

    #[tokio::test]
    async fn single_admin_provider_and_authorizer_preserve_adr_0040_and_fail_closed() {
        let (auth, _now) = auth_at(1_900_000_000).await;
        auth.create_admin("rootadmin", "strong-password")
            .await
            .expect("create admin");
        let provider = SingleAdminAuthProvider::new(auth);
        assert_eq!(provider.auth_mode(), "single_admin");
        assert!(provider.session_cookie_names().is_empty());

        let tokens = provider
            .login("rootadmin", "strong-password")
            .await
            .expect("login");
        let principal = provider
            .authenticate(&tokens.access_token)
            .await
            .expect("authenticate");
        assert_eq!(principal.username.as_deref(), Some("rootadmin"));
        assert!(principal.has_role(ROLE_ADMIN));
        assert!(principal.to_session().may_reveal_credentials());
        assert!(principal.is_instance_admin());
        let mut scoped = principal.clone();
        scoped.project_scopes = Some(Vec::new());
        assert!(!scoped.is_instance_admin());
        assert!(!scoped.to_session().may_reveal_credentials());

        let authorizer = SingleAdminAuthorizer;
        let resource = AdminResourceRef::new("settings", Some("proxy"));
        assert!(
            authorizer
                .authorize(&principal, AdminAction::Write, &resource)
                .await
                .is_ok()
        );

        for scopes in [vec![], vec!["proj_a".to_owned()]] {
            scoped.project_scopes = Some(scopes);
            assert!(
                authorizer
                    .authorize(&scoped, AdminAction::Write, &resource)
                    .await
                    .is_err()
            );
        }

        let non_admin = AdminPrincipal {
            user_id: "viewer-1".to_string(),
            session_id: "sess-1".to_string(),
            username: Some("viewer".to_string()),
            roles: vec!["viewer".to_string()],
            project_scopes: Some(vec!["proj-a".to_string()]),
        };
        assert!(!non_admin.to_session().may_reveal_credentials());
        assert!(!non_admin.is_instance_admin());
        assert!(
            authorizer
                .authorize(&non_admin, AdminAction::Read, &resource)
                .await
                .is_err()
        );

        provider
            .logout(&principal.session_id)
            .await
            .expect("logout");
        assert!(matches!(
            provider.authenticate(&tokens.access_token).await,
            Err(AuthError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn change_credentials_supports_independent_username_and_password_updates() {
        let (auth, _now) = auth_at(1_900_000_000).await;
        auth.create_admin("alice", "initial-password")
            .await
            .expect("create admin");
        let tokens = auth
            .login("alice", "initial-password")
            .await
            .expect("login");
        let session = auth
            .authenticate(&tokens.access_token)
            .await
            .expect("authenticate");

        // Reject missing changes and empty values.
        assert!(matches!(
            auth.change_credentials(&session, "initial-password", None, None)
                .await,
            Err(AuthError::InvalidInput(_))
        ));
        assert!(matches!(
            auth.change_credentials(&session, "initial-password", Some("   "), None)
                .await,
            Err(AuthError::InvalidInput(_))
        ));
        assert!(matches!(
            auth.change_credentials(&session, "initial-password", None, Some(""))
                .await,
            Err(AuthError::InvalidInput(_))
        ));
        assert!(matches!(
            auth.change_credentials(&session, "wrong-password", Some("bob"), None)
                .await,
            Err(AuthError::InvalidCredentials)
        ));

        // Username-only update trims whitespace, preserves session, and switches login username.
        let rename = auth
            .change_credentials(&session, "initial-password", Some("  bob  "), None)
            .await
            .expect("rename username");
        assert_eq!(
            rename,
            CredentialChangeResult {
                username: Some("bob".to_string()),
                sessions_revoked: false,
            }
        );
        let after_rename = auth
            .authenticate(&tokens.access_token)
            .await
            .expect("session remains valid after username-only change");
        assert_eq!(after_rename.username.as_deref(), Some("bob"));
        assert!(matches!(
            auth.login("alice", "initial-password").await,
            Err(AuthError::InvalidCredentials)
        ));
        auth.login("bob", "initial-password")
            .await
            .expect("login with new username and unchanged password");

        // Password-only update preserves username and revokes all active sessions.
        let password_change = auth
            .change_credentials(
                &after_rename,
                "initial-password",
                None,
                Some("next-password"),
            )
            .await
            .expect("change password");
        assert_eq!(
            password_change,
            CredentialChangeResult {
                username: Some("bob".to_string()),
                sessions_revoked: true,
            }
        );
        assert!(matches!(
            auth.authenticate(&tokens.access_token).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(matches!(
            auth.login("bob", "initial-password").await,
            Err(AuthError::InvalidCredentials)
        ));
        auth.login("bob", "next-password")
            .await
            .expect("login with preserved username and updated password");
    }
}
