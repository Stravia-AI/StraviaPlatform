use super::{Pg18DomainStore, map_sqlx_error};
use crate::storage::cli_grants::*;
use anyhow::Result;
use async_trait::async_trait;

#[async_trait]
impl CliGrantStore for Pg18DomainStore {
    async fn approve(
        &self,
        grant: &CliGrant,
        hash: &str,
        challenge: &str,
        redirect: &str,
        now: i64,
        expires: i64,
    ) -> Result<()> {
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query("DELETE FROM cli_grants WHERE expires_at <= to_timestamp($1::bigint)")
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO cli_grants (id, auth_mode, user_id, credential_revision, default_project_id, token_hash, code_challenge, redirect_uri, expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,to_timestamp($9::bigint))")
                    .bind(&grant.id).bind(&grant.auth_mode).bind(&grant.user_id)
                    .bind(grant.credential_revision).bind(&grant.default_project_id)
                    .bind(hash).bind(challenge).bind(redirect).bind(expires)
                    .execute(&mut *tx).await.map_err(map_sqlx_error)?;
        tx.commit().await?;
        Ok(())
    }

    async fn exchange(
        &self,
        code_hash: &str,
        challenge: &str,
        redirect: &str,
        issue: &CliIssue,
    ) -> Result<Option<CliGrant>> {
        let grant = sqlx::query_as("UPDATE cli_grants SET token_hash=$1, refresh_hash=$2, access_expires_at=to_timestamp($3::bigint), expires_at=to_timestamp($4::bigint), \
                    issued_at=to_timestamp($5::bigint), code_challenge=NULL, redirect_uri=NULL \
                    WHERE token_hash=$6 AND code_challenge=$7 AND redirect_uri=$8 AND expires_at>to_timestamp($5::bigint) AND revoked_at IS NULL \
                    RETURNING id, auth_mode, user_id, credential_revision, default_project_id")
                    .bind(&issue.access_hash).bind(&issue.refresh_hash).bind(issue.access_expires).bind(issue.idle_expires)
                    .bind(issue.now).bind(code_hash).bind(challenge).bind(redirect)
                    .fetch_optional(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(grant)
    }

    async fn active(&self, hash: &str, now: i64) -> Result<Option<CliAccess>> {
        Ok(sqlx::query_as("SELECT id, auth_mode, user_id, credential_revision, default_project_id, \
                    CASE WHEN refresh_hash IS NOT NULL THEN floor(extract(epoch FROM expires_at))::bigint END AS idle_expires FROM cli_grants \
                    WHERE token_hash=$1 AND code_challenge IS NULL AND COALESCE(access_expires_at,expires_at)>to_timestamp($2::bigint) AND revoked_at IS NULL")
                    .bind(hash).bind(now).fetch_optional(self.pool.primary()).await?)
    }

    async fn touch(&self, hash: &str, now: i64, idle_expires: i64) -> Result<()> {
        sqlx::query("UPDATE cli_grants SET expires_at=to_timestamp($1::bigint) WHERE token_hash=$2 AND access_expires_at>to_timestamp($3::bigint) \
                    AND expires_at<to_timestamp($1::bigint) AND revoked_at IS NULL")
                    .bind(idle_expires).bind(hash).bind(now).execute(self.pool.primary()).await?;
        Ok(())
    }

    async fn renewable(&self, hash: &str, now: i64) -> Result<Option<CliGrant>> {
        Ok(sqlx::query_as("SELECT id, auth_mode, user_id, credential_revision, default_project_id FROM cli_grants \
                    WHERE refresh_hash=$1 AND expires_at>to_timestamp($2::bigint) AND revoked_at IS NULL")
                    .bind(hash).bind(now).fetch_optional(self.pool.primary()).await?)
    }

    async fn rotate(&self, hash: &str, issue: &CliIssue) -> Result<bool> {
        let result = sqlx::query("UPDATE cli_grants SET token_hash=$1, refresh_hash=$2, access_expires_at=to_timestamp($3::bigint), \
                    expires_at=GREATEST(expires_at,to_timestamp($4::bigint)) \
                    WHERE refresh_hash=$5 AND expires_at>to_timestamp($6::bigint) AND revoked_at IS NULL")
                    .bind(&issue.access_hash).bind(&issue.refresh_hash).bind(issue.access_expires).bind(issue.idle_expires)
                    .bind(hash).bind(issue.now).execute(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn devices(
        &self,
        owner: CliOwner<'_>,
        now: i64,
        idle_seconds: i64,
    ) -> Result<Vec<CliDevice>> {
        Ok(sqlx::query_as("SELECT id, default_project_id, floor(extract(epoch FROM issued_at))::bigint AS issued_at, \
                    CASE WHEN issued_at IS NOT NULL THEN floor(extract(epoch FROM expires_at))::bigint-$5 END AS last_used_at FROM cli_grants \
                    WHERE auth_mode=$1 AND user_id=$2 AND credential_revision=$3 AND expires_at>to_timestamp($4::bigint) \
                    AND code_challenge IS NULL AND revoked_at IS NULL ORDER BY expires_at DESC, id")
                    .bind(owner.auth_mode).bind(owner.user_id).bind(owner.revision).bind(now).bind(idle_seconds)
                    .fetch_all(self.pool.primary()).await?)
    }

    async fn revoke_device(&self, owner: CliOwner<'_>, id: &str, now: i64) -> Result<bool> {
        let result = sqlx::query("UPDATE cli_grants SET revoked_at=to_timestamp($1::bigint) WHERE id=$2 AND auth_mode=$3 \
                    AND user_id=$4 AND credential_revision=$5 AND expires_at>to_timestamp($1::bigint) AND code_challenge IS NULL AND revoked_at IS NULL")
                    .bind(now).bind(id).bind(owner.auth_mode).bind(owner.user_id).bind(owner.revision)
                    .execute(self.pool.primary()).await?;
        Ok(result.rows_affected() == 1)
    }

    async fn revoke(&self, hash: &str, now: i64) -> Result<bool> {
        let result = sqlx::query("UPDATE cli_grants SET revoked_at=to_timestamp($1::bigint) WHERE token_hash=$2 \
                    AND code_challenge IS NULL AND COALESCE(access_expires_at,expires_at)>to_timestamp($1::bigint) AND revoked_at IS NULL")
                    .bind(now).bind(hash).execute(self.pool.primary()).await?;
        Ok(result.rows_affected() == 1)
    }
}
