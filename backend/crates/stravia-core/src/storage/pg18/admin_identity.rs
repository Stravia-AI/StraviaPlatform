use super::*;
use crate::storage::traits::{
    AdminIdentityRecord, AdminIdentityStore, AdminSessionRecord, NewAdminIdentity, NewAdminSession,
};

#[async_trait]
impl AdminIdentityStore for Pg18DomainStore {
    async fn load_identity(&self) -> anyhow::Result<Option<AdminIdentityRecord>> {
        let row = sqlx::query_as::<_, (Option<String>, Option<String>, String, i64)>(
            "SELECT username, password_hash, jwt_secret, credential_revision \
     FROM admin_identity WHERE singleton_id = 1",
        )
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(row.map(
            |(username, password_hash, jwt_secret, credential_revision)| AdminIdentityRecord {
                username,
                password_hash,
                jwt_secret,
                credential_revision,
            },
        ))
    }

    async fn create_identity(&self, identity: NewAdminIdentity<'_>) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "INSERT INTO admin_identity \
     (singleton_id, username, password_hash, jwt_secret, credential_revision) \
     VALUES (1, $1, $2, $3, 1) ON CONFLICT DO NOTHING",
        )
        .bind(identity.username)
        .bind(identity.password_hash)
        .bind(identity.jwt_secret)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn create_session(&self, session: NewAdminSession<'_>) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "INSERT INTO admin_sessions \
     (id, identity_id, credential_revision, refresh_hash, expires_at, revoked) \
     SELECT $1, 1, credential_revision, $2, to_timestamp($3::bigint), FALSE FROM admin_identity \
     WHERE singleton_id = 1 AND credential_revision = $4 FOR SHARE",
        )
        .bind(session.id)
        .bind(session.refresh_hash)
        .bind(session.expires_at)
        .bind(session.credential_revision)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn load_session_by_id(&self, id: &str) -> anyhow::Result<Option<AdminSessionRecord>> {
        load_session(
            &self.pool,
            "SELECT id, credential_revision, refresh_hash, floor(extract(epoch FROM expires_at))::bigint, revoked \
     FROM admin_sessions WHERE id = $1",
            id,
        )
        .await
    }

    async fn load_session_by_refresh_hash(
        &self,
        refresh_hash: &str,
    ) -> anyhow::Result<Option<AdminSessionRecord>> {
        load_session(
            &self.pool,
            "SELECT id, credential_revision, refresh_hash, floor(extract(epoch FROM expires_at))::bigint, revoked \
     FROM admin_sessions WHERE refresh_hash = $1",
            refresh_hash,
        )
        .await
    }

    async fn rotate_refresh(
        &self,
        id: &str,
        expected_refresh_hash: &str,
        new_refresh_hash: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
    "UPDATE admin_sessions SET refresh_hash = $1 \
     WHERE id = $2 AND refresh_hash = $3 AND revoked = FALSE \
     AND credential_revision = (SELECT credential_revision FROM admin_identity WHERE singleton_id = 1)",
            )
            .bind(new_refresh_hash)
            .bind(id)
            .bind(expected_refresh_hash)
            .execute(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn revoke_session(&self, id: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE admin_sessions SET revoked = TRUE WHERE id = $1")
            .bind(id)
            .execute(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn update_username(
        &self,
        expected_revision: i64,
        username: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE admin_identity SET username = $1 \
     WHERE singleton_id = 1 AND credential_revision = $2",
        )
        .bind(username)
        .bind(expected_revision)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn update_credentials_and_revoke_all(
        &self,
        expected_revision: i64,
        username: Option<&str>,
        password_hash: &str,
    ) -> anyhow::Result<Option<Option<String>>> {
        let mut transaction = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let updated = sqlx::query_as::<_, (Option<String>,)>(
            "UPDATE admin_identity SET username = COALESCE($1, username), password_hash = $2, \
     credential_revision = credential_revision + 1 \
     WHERE singleton_id = 1 AND credential_revision = $3 \
     RETURNING username",
        )
        .bind(username)
        .bind(password_hash)
        .bind(expected_revision)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_sqlx_error)?;
        let Some((committed_username,)) = updated else {
            transaction.rollback().await.map_err(map_sqlx_error)?;
            return Ok(None);
        };
        sqlx::query("UPDATE admin_sessions SET revoked = TRUE WHERE revoked = FALSE")
            .execute(&mut *transaction)
            .await
            .map_err(map_sqlx_error)?;
        transaction.commit().await.map_err(map_sqlx_error)?;
        Ok(Some(committed_username))
    }

    async fn recover_credentials_and_revoke_all(
        &self,
        username: &str,
        password_hash: &str,
    ) -> anyhow::Result<bool> {
        let mut transaction = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
            "UPDATE admin_identity SET username = $1, password_hash = $2, \
     credential_revision = credential_revision + 1 WHERE singleton_id = 1",
        )
        .bind(username)
        .bind(password_hash)
        .execute(&mut *transaction)
        .await
        .map_err(map_sqlx_error)?;
        if result.rows_affected() == 0 {
            transaction.rollback().await.map_err(map_sqlx_error)?;
            return Ok(false);
        }
        sqlx::query("UPDATE admin_sessions SET revoked = TRUE WHERE revoked = FALSE")
            .execute(&mut *transaction)
            .await
            .map_err(map_sqlx_error)?;
        transaction.commit().await.map_err(map_sqlx_error)?;
        Ok(true)
    }
}

async fn load_session(
    pool: &DbPool,
    query: &'static str,
    value: &str,
) -> anyhow::Result<Option<AdminSessionRecord>> {
    let row = sqlx::query_as::<_, (String, i64, String, i64, bool)>(query)
        .bind(value)
        .fetch_optional(pool.primary())
        .await
        .map_err(map_sqlx_error)?;
    Ok(row.map(
        |(id, credential_revision, refresh_hash, expires_at, revoked)| AdminSessionRecord {
            id,
            credential_revision,
            refresh_hash,
            expires_at,
            revoked,
        },
    ))
}
