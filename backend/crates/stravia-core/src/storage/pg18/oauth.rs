use super::*;
use crate::db::models::{OAuthCredential, UpsertOAuthCredential};
use serde_json::{Value, json};
use std::time::Duration;

// CredentialBundle.raw 缺省为 null。插件按 meta.raw 优先、否则 meta 本身读取。
fn metadata(input: Option<&str>) -> anyhow::Result<String> {
    let Some(raw) = input.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("{}".into());
    };
    let value = serde_json::from_str::<Value>(raw)
        .map_err(|_| anyhow::anyhow!("invalid OAuth metadata"))?;
    Ok(match value {
        Value::Null => "{}".into(),
        Value::Object(_) => raw.to_owned(),
        other => json!({"raw":other}).to_string(),
    })
}

fn scopes(input: Option<&str>) -> anyhow::Result<String> {
    let raw = input.unwrap_or_default().trim();
    let split = |s: &str| json!(s.split_whitespace().collect::<Vec<_>>()).to_string();
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Null) => Ok("[]".into()),
        Ok(Value::Array(values)) if values.iter().all(Value::is_string) => Ok(raw.to_owned()),
        Ok(Value::String(s)) => Ok(split(&s)),
        Err(_) if !raw.starts_with(['[', '{', '"']) => Ok(split(raw)),
        _ => anyhow::bail!("invalid OAuth scopes"),
    }
}

pub(super) async fn write_oauth(
    connection: &mut Connection,
    provider_id: &str,
    input: UpsertOAuthCredential,
) -> anyhow::Result<()> {
    let connection_id = stravia_runtime_contract::identifier::new_type_id(
        stravia_runtime_contract::identifier::prefix::OAU,
    );
    sqlx::query(
    "INSERT INTO provider_oauth_credentials (provider_id, connection_id, driver_key, scheme, access_token, refresh_token, expires_at, resource_url, subject_id, scopes, meta, status, status_version, last_error) VALUES ($1, $2, $3, $4, $5, $6, NULLIF($7, '')::timestamptz, $8, $9, $10::text::jsonb, $11::text::jsonb, 'connected', 0, NULL) ON CONFLICT(provider_id) DO UPDATE SET connection_id=EXCLUDED.connection_id, driver_key=EXCLUDED.driver_key, scheme=EXCLUDED.scheme, access_token=EXCLUDED.access_token, refresh_token=EXCLUDED.refresh_token, expires_at=EXCLUDED.expires_at, resource_url=EXCLUDED.resource_url, subject_id=EXCLUDED.subject_id, scopes=EXCLUDED.scopes, meta=EXCLUDED.meta, status='connected', status_version=provider_oauth_credentials.status_version+1, last_error=NULL, updated_at=CURRENT_TIMESTAMP",
            )
            .bind(provider_id)
            .bind(&connection_id)
            .bind(&input.driver_key)
            .bind(&input.scheme)
            .bind(&input.access_token)
            .bind(&input.refresh_token)
            .bind(bindable_timestamptz(input.expires_at.as_deref()))
            .bind(&input.resource_url)
            .bind(&input.subject_id)
            .bind(scopes(input.scopes.as_deref())?)
            .bind(metadata(input.meta.as_deref())?)
            .execute(&mut *connection)
            .await.map_err(map_sqlx_error)?;
    Ok(())
}

async fn read_credential(
    connection: &mut Connection,
    provider_id: &str,
) -> anyhow::Result<Option<OAuthCredential>> {
    Ok(sqlx::query_as::<_, OAuthCredential>(
    "SELECT provider_id, connection_id, driver_key, scheme, access_token, refresh_token, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, resource_url, subject_id, scopes::text AS scopes, meta::text AS meta, status, status_version, last_error, to_char(last_refresh_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS last_refresh_at, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at FROM provider_oauth_credentials WHERE provider_id = $1",
            )
            .bind(provider_id)
            .fetch_optional(connection)
            .await.map_err(map_sqlx_error)?)
}

#[async_trait]
impl OAuthCredentialStore for Pg18DomainStore {
    async fn get(&self, provider_id: &str) -> anyhow::Result<Option<OAuthCredential>> {
        let mut conn = self
            .pool
            .primary()
            .acquire()
            .await
            .map_err(map_sqlx_error)?;
        read_credential(&mut conn, provider_id).await
    }

    async fn list_for_providers(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, OAuthCredential>> {
        if provider_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sqlx::query_as::<_,OAuthCredential>("SELECT provider_id, connection_id, driver_key, scheme, access_token, refresh_token, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, resource_url, subject_id, scopes::text AS scopes, meta::text AS meta, status, status_version, last_error, to_char(last_refresh_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS last_refresh_at, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at FROM provider_oauth_credentials WHERE provider_id = ANY($1)").bind(provider_ids).fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.provider_id.clone(), row))
            .collect())
    }

    async fn upsert(
        &self,
        provider_id: &str,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<OAuthCredential> {
        let mut connection = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        write_oauth(&mut connection, provider_id, input).await?;
        let saved = read_credential(&mut connection, provider_id)
            .await?
            .context("credential not found after upsert")?;
        connection.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn delete(&self, provider_id: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM provider_oauth_credentials WHERE provider_id = $1")
            .bind(provider_id)
            .execute(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn try_begin_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
    ) -> anyhow::Result<Option<OAuthCredential>> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
            "UPDATE provider_oauth_credentials SET status='refreshing', status_version=status_version+1,
             updated_at=CURRENT_TIMESTAMP WHERE provider_id=$1 AND status IN ('connected', 'error') AND status_version=$2",
        )
        .bind(provider_id)
        .bind(expected_version)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        // 不能读到并发重绑后的新凭证并误将其视为本次租约。
        let lease = if result.rows_affected() > 0 {
            read_credential(&mut tx, provider_id).await?
        } else {
            None
        };
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(lease)
    }

    async fn cancel_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
    "UPDATE provider_oauth_credentials SET status='connected', status_version=status_version+1, updated_at=CURRENT_TIMESTAMP WHERE provider_id=$1 AND status='refreshing' AND status_version=$2",
            )
            .bind(provider_id)
            .bind(expected_version)
            .execute(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() > 0)
    }

    async fn complete_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<OAuthCredential> {
        let mut connection = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
    "UPDATE provider_oauth_credentials SET driver_key=$1, scheme=$2, access_token=$3, refresh_token=$4, expires_at=NULLIF($5, '')::timestamptz, resource_url=$6, subject_id=$7, scopes=$8::text::jsonb, meta=$9::text::jsonb, status='connected', status_version=status_version+1, last_error=NULL, last_refresh_at=CURRENT_TIMESTAMP, updated_at=CURRENT_TIMESTAMP WHERE provider_id=$10 AND status='refreshing' AND status_version=$11",
            )
            .bind(&input.driver_key)
            .bind(&input.scheme)
            .bind(&input.access_token)
            .bind(&input.refresh_token)
            .bind(bindable_timestamptz(input.expires_at.as_deref()))
            .bind(&input.resource_url)
            .bind(&input.subject_id)
            .bind(scopes(input.scopes.as_deref())?)
            .bind(metadata(input.meta.as_deref())?)
            .bind(provider_id)
            .bind(expected_version)
            .execute(&mut *connection)
            .await.map_err(map_sqlx_error)?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "credential refresh lease is no longer current"
        );
        let saved = read_credential(&mut connection, provider_id)
            .await?
            .context("credential not found after complete_refresh")?;
        connection.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn fail_refresh(
        &self,
        provider_id: &str,
        expected_version: i32,
        error_message: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
    "UPDATE provider_oauth_credentials SET status='error', last_error=$1, status_version=status_version+1, updated_at=CURRENT_TIMESTAMP WHERE provider_id=$2 AND status='refreshing' AND status_version=$3",
            )
            .bind(error_message)
            .bind(provider_id)
            .bind(expected_version)
            .execute(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() > 0)
    }

    async fn list_expiring(&self, before: Duration) -> anyhow::Result<Vec<OAuthCredential>> {
        let seconds = before.as_secs() as i64;
        Ok(sqlx::query_as::<_, OAuthCredential>(
    "SELECT provider_id, connection_id, driver_key, scheme, access_token, refresh_token, to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS expires_at, resource_url, subject_id, scopes::text AS scopes, meta::text AS meta, status, status_version, last_error, to_char(last_refresh_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS last_refresh_at, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at, to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at FROM provider_oauth_credentials WHERE status IN ('connected', 'error') AND expires_at IS NOT NULL AND expires_at <= CURRENT_TIMESTAMP + ($1::bigint * INTERVAL '1 second')",
            )
            .bind(seconds)
            .fetch_all(self.pool.primary())
            .await.map_err(map_sqlx_error)?)
    }

    async fn recover_stale_refreshing(&self, timeout: Duration) -> anyhow::Result<u64> {
        let seconds = timeout.as_secs() as i64;
        let result = sqlx::query(
    "UPDATE provider_oauth_credentials SET status='connected', last_error='refresh lease expired; retrying is allowed', status_version=status_version+1, updated_at=CURRENT_TIMESTAMP WHERE status='refreshing' AND updated_at + ($1::bigint * INTERVAL '1 second') < CURRENT_TIMESTAMP",
            )
            .bind(seconds)
            .execute(self.pool.primary())
            .await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected())
    }
}

// expires_at 以 text 参数进入（RFC3339 或读回格式 `YYYY-MM-DD HH24:MI:SS`）。
// timestamptz 列不接受 text 赋值，先归一化为带偏移的 RFC3339 再显式转换；
// naive 格式按 UTC 解释，与读取侧 `AT TIME ZONE 'UTC'` 对称。
pub(super) fn bindable_timestamptz(value: Option<&str>) -> String {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return String::new();
    };
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|parsed| {
                    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(parsed, chrono::Utc)
                })
        })
        .map(|parsed| parsed.to_rfc3339())
        .unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindable_timestamptz_normalizes_to_rfc3339() {
        assert_eq!(bindable_timestamptz(None), "");
        assert_eq!(bindable_timestamptz(Some("  ")), "");
        assert_eq!(
            bindable_timestamptz(Some("2025-01-02 03:04:05")),
            "2025-01-02T03:04:05+00:00"
        );
        assert_eq!(
            bindable_timestamptz(Some("2025-01-02T03:04:05+08:00")),
            "2025-01-01T19:04:05+00:00"
        );
        // 无法解析的值原样下传，由数据库拒绝而非静默改写
        assert_eq!(bindable_timestamptz(Some("garbage")), "garbage");
    }
}
