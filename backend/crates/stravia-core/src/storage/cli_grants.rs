//! CLI 独立授权：待兑换的授权码和访问令牌互斥，数据库仅存摘要。
use super::{PostgresStorage, SqliteStorage};
use anyhow::Result;
use async_trait::async_trait;

/// 授权绑定的稳定身份与登录偏好；不固化角色、项目权限或浏览器会话。
#[derive(sqlx::FromRow)]
pub struct CliGrant {
    pub id: String,
    pub auth_mode: String,
    pub user_id: String,
    pub credential_revision: i64,
    pub default_project_id: String,
}

/// 签发或轮换时一次性写入的令牌摘要及绝对到期时间（Unix 秒）。
pub struct CliIssue {
    pub access_hash: String,
    pub refresh_hash: String,
    pub now: i64,
    pub access_expires: i64,
    pub idle_expires: i64,
}

/// 已验证访问凭据的授权；旧版不可续期授权没有闲置期限。
#[derive(sqlx::FromRow)]
pub struct CliAccess {
    #[sqlx(flatten)]
    pub grant: CliGrant,
    pub idle_expires: Option<i64>,
}

/// 可供本人核对的登录元数据，不含凭据及其摘要。0098 的旧令牌没有活动记录。
#[derive(sqlx::FromRow, serde::Serialize)]
pub struct CliDevice {
    pub id: String,
    pub default_project_id: String,
    pub issued_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

/// 控制台会话核实的授权归属；设备编号不是用户身份。
pub struct CliOwner<'a> {
    pub auth_mode: &'a str,
    pub user_id: &'a str,
    pub revision: i64,
}

/// 两种数据库共享的授权转换。时间均为 Unix 秒；存储失败返回错误。
#[async_trait]
pub trait CliGrantStore: Send + Sync {
    /// 保存明确批准的短期授权码，顺带清理过期记录。
    async fn approve(
        &self,
        grant: &CliGrant,
        hash: &str,
        challenge: &str,
        redirect: &str,
        now: i64,
        expires: i64,
    ) -> Result<()>;

    /// 仅允许一个持有正确证明的兑换方将未过期授权码变为访问令牌；不匹配返回 None。
    async fn exchange(
        &self,
        code_hash: &str,
        challenge: &str,
        redirect: &str,
        issue: &CliIssue,
    ) -> Result<Option<CliGrant>>;

    /// 仅读取未撤销、未到期且已完成兑换的访问凭据。
    async fn active(&self, hash: &str, now: i64) -> Result<Option<CliAccess>>;

    /// 访问通过身份和权限校验后延长闲置期限；不改变短期令牌的到期时间。
    async fn touch(&self, hash: &str, now: i64, idle_expires: i64) -> Result<()>;

    /// 仅查找当前可用的续期凭据；调用者须复核用户后才能轮换。
    async fn renewable(&self, hash: &str, now: i64) -> Result<Option<CliGrant>>;

    /// 比较并替换同一授权下的整对凭据，已轮换、撤销或过期时返回 false。
    async fn rotate(&self, hash: &str, issue: &CliIssue) -> Result<bool>;

    /// 列出本人未过期的登录，不把未兑换的授权码当作设备。闲置期限用于还原最近活动时间。
    async fn devices(
        &self,
        owner: CliOwner<'_>,
        now: i64,
        idle_seconds: i64,
    ) -> Result<Vec<CliDevice>>;

    /// 按稳定编号撤销本人设备，不依赖可能正在轮换的凭据。找不到有效授权时返回 false。
    async fn revoke_device(&self, owner: CliOwner<'_>, id: &str, now: i64) -> Result<bool>;

    /// 按令牌摘要撤销一台设备；不存在或已撤销时返回 false。
    async fn revoke(&self, hash: &str, now: i64) -> Result<bool>;
}

macro_rules! store {
    ($storage:ty, $begin:ident) => {
        #[async_trait]
        impl CliGrantStore for $storage {
            async fn approve(&self, grant: &CliGrant, hash: &str, challenge: &str, redirect: &str, now: i64, expires: i64) -> Result<()> {
                let mut tx = self.pool().$begin().await?;
                sqlx::query("DELETE FROM cli_grants WHERE expires_at <= $1")
                    .bind(now).execute(&mut *tx).await?;
                sqlx::query("INSERT INTO cli_grants (id, auth_mode, user_id, credential_revision, default_project_id, token_hash, code_challenge, redirect_uri, expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
                    .bind(&grant.id).bind(&grant.auth_mode).bind(&grant.user_id)
                    .bind(grant.credential_revision).bind(&grant.default_project_id)
                    .bind(hash).bind(challenge).bind(redirect).bind(expires)
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(())
            }

            async fn exchange(&self, code_hash: &str, challenge: &str, redirect: &str, issue: &CliIssue) -> Result<Option<CliGrant>> {
                let mut tx = self.pool().$begin().await?;
                let grant = sqlx::query_as("UPDATE cli_grants SET token_hash=$1, refresh_hash=$2, access_expires_at=$3, expires_at=$4, \
                    issued_at=$5, code_challenge=NULL, redirect_uri=NULL \
                    WHERE token_hash=$6 AND code_challenge=$7 AND redirect_uri=$8 AND expires_at>$5 AND revoked_at IS NULL \
                    RETURNING id, auth_mode, user_id, credential_revision, default_project_id")
                    .bind(&issue.access_hash).bind(&issue.refresh_hash).bind(issue.access_expires).bind(issue.idle_expires)
                    .bind(issue.now).bind(code_hash).bind(challenge).bind(redirect)
                    .fetch_optional(&mut *tx).await?;
                tx.commit().await?;
                Ok(grant)
            }

            async fn active(&self, hash: &str, now: i64) -> Result<Option<CliAccess>> {
                Ok(sqlx::query_as("SELECT id, auth_mode, user_id, credential_revision, default_project_id, \
                    CASE WHEN refresh_hash IS NOT NULL THEN expires_at END AS idle_expires FROM cli_grants \
                    WHERE token_hash=$1 AND code_challenge IS NULL AND COALESCE(access_expires_at,expires_at)>$2 AND revoked_at IS NULL")
                    .bind(hash).bind(now).fetch_optional(self.pool()).await?)
            }

            async fn touch(&self, hash: &str, now: i64, idle_expires: i64) -> Result<()> {
                let mut tx = self.pool().$begin().await?;
                sqlx::query("UPDATE cli_grants SET expires_at=$1 WHERE token_hash=$2 AND access_expires_at>$3 \
                    AND expires_at<$1 AND revoked_at IS NULL")
                    .bind(idle_expires).bind(hash).bind(now).execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(())
            }

            async fn renewable(&self, hash: &str, now: i64) -> Result<Option<CliGrant>> {
                Ok(sqlx::query_as("SELECT id, auth_mode, user_id, credential_revision, default_project_id FROM cli_grants \
                    WHERE refresh_hash=$1 AND expires_at>$2 AND revoked_at IS NULL")
                    .bind(hash).bind(now).fetch_optional(self.pool()).await?)
            }

            async fn rotate(&self, hash: &str, issue: &CliIssue) -> Result<bool> {
                let mut tx = self.pool().$begin().await?;
                let result = sqlx::query("UPDATE cli_grants SET token_hash=$1, refresh_hash=$2, access_expires_at=$3, \
                    expires_at=CASE WHEN expires_at>$4 THEN expires_at ELSE $4 END \
                    WHERE refresh_hash=$5 AND expires_at>$6 AND revoked_at IS NULL")
                    .bind(&issue.access_hash).bind(&issue.refresh_hash).bind(issue.access_expires).bind(issue.idle_expires)
                    .bind(hash).bind(issue.now).execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(result.rows_affected() == 1)
            }

            async fn devices(&self, owner: CliOwner<'_>, now: i64, idle_seconds: i64) -> Result<Vec<CliDevice>> {
                Ok(sqlx::query_as("SELECT id, default_project_id, issued_at, \
                    CASE WHEN issued_at IS NOT NULL THEN expires_at-$5 END AS last_used_at FROM cli_grants \
                    WHERE auth_mode=$1 AND user_id=$2 AND credential_revision=$3 AND expires_at>$4 \
                    AND code_challenge IS NULL AND revoked_at IS NULL ORDER BY expires_at DESC, id")
                    .bind(owner.auth_mode).bind(owner.user_id).bind(owner.revision).bind(now).bind(idle_seconds)
                    .fetch_all(self.pool()).await?)
            }

            async fn revoke_device(&self, owner: CliOwner<'_>, id: &str, now: i64) -> Result<bool> {
                let mut tx = self.pool().$begin().await?;
                let result = sqlx::query("UPDATE cli_grants SET revoked_at=$1 WHERE id=$2 AND auth_mode=$3 \
                    AND user_id=$4 AND credential_revision=$5 AND expires_at>$1 AND code_challenge IS NULL AND revoked_at IS NULL")
                    .bind(now).bind(id).bind(owner.auth_mode).bind(owner.user_id).bind(owner.revision)
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(result.rows_affected() == 1)
            }

            async fn revoke(&self, hash: &str, now: i64) -> Result<bool> {
                let mut tx = self.pool().$begin().await?;
                let result = sqlx::query("UPDATE cli_grants SET revoked_at=$1 WHERE token_hash=$2 \
                    AND code_challenge IS NULL AND COALESCE(access_expires_at,expires_at)>$1 AND revoked_at IS NULL")
                    .bind(now).bind(hash).execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(result.rows_affected() == 1)
            }
        }
    };
}

store!(SqliteStorage, begin_write);
store!(PostgresStorage, begin);
