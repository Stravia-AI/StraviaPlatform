//! 临时认证流。公开申请编号与消费凭据独立；数据库只接收凭据及短码的摘要。
//! 0001 没有 consumed_at，唯一可消费前态是 approved，终态 consumed 不可逆。
use super::{Pg18DomainStore, map_sqlx_error};
use crate::storage::cli_grants::CliGrant;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use stravia_runtime_contract::db::DbError;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    #[error("invalid authentication flow kind")]
    InvalidKind,
    #[error("invalid authentication flow lifetime")]
    InvalidLifetime,
    #[error("missing authentication flow credential or binding")]
    InvalidBinding,
    #[error("authentication flow queue full")]
    Capacity,
    #[error(transparent)]
    Database(#[from] DbError),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlowKind {
    StepUp,
    Device,
}

impl std::str::FromStr for FlowKind {
    type Err = FlowError;
    fn from_str(value: &str) -> Result<Self, FlowError> {
        match value {
            "cli_step_up" => Ok(Self::StepUp),
            "cli_device_flow" => Ok(Self::Device),
            _ => Err(FlowError::InvalidKind),
        }
    }
}

impl FlowKind {
    fn name(self) -> &'static str {
        match self {
            Self::StepUp => "cli_step_up",
            Self::Device => "cli_device_flow",
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct StepUpBinding {
    pub user_id: String,
    pub grant_id: String,
    pub operation_id: String,
    pub target_key: String,
    pub project_id: String,
    pub canonical_body_hash: String,
}

pub enum NewFlow<'a> {
    StepUp(&'a StepUpBinding),
    Device { user_code: &'a str },
}

#[derive(sqlx::FromRow)]
pub struct FlowStatus {
    pub id: Uuid,
    pub state: String,
    pub expires_at: DateTime<Utc>,
}

pub enum DevicePoll {
    Pending,
    SlowDown,
    Denied,
    Expired,
    Approved(CliGrant),
}

fn digest(value: &str) -> Result<String, FlowError> {
    if value.trim().is_empty() {
        return Err(FlowError::InvalidBinding);
    }
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes())))
}

fn code_digest(code: &str) -> Result<String, FlowError> {
    digest(&code.trim().to_ascii_uppercase())
}

impl Pg18DomainStore {
    pub async fn start_auth_flow(
        &self,
        flow: NewFlow<'_>,
        credential: &str,
        ttl_seconds: i32,
    ) -> Result<FlowStatus, FlowError> {
        let (kind, max_ttl, code, payload) = match flow {
            NewFlow::StepUp(binding) => {
                if [
                    &binding.user_id,
                    &binding.grant_id,
                    &binding.operation_id,
                    &binding.project_id,
                    &binding.target_key,
                    &binding.canonical_body_hash,
                ]
                .iter()
                .any(|s| s.trim().is_empty())
                {
                    return Err(FlowError::InvalidBinding);
                }
                (FlowKind::StepUp, 300, None, json!(binding))
            }
            NewFlow::Device { user_code } => (
                FlowKind::Device,
                600,
                Some(code_digest(user_code)?),
                json!({"interval":5}),
            ),
        };
        if !(1..=max_ttl).contains(&ttl_seconds) {
            return Err(FlowError::InvalidLifetime);
        }
        let key = digest(credential)?;
        // 仅重试数据库已中止的事务，重新读取容量和淘汰条件；提交结果未知时不得重放。
        const MAX_RETRIES: u8 = 8;
        let mut retries = 0;
        loop {
            let result = self
                .try_start_auth_flow(kind, &key, code.as_deref(), &payload, ttl_seconds)
                .await;
            match result {
                Ok(status) => return status.ok_or(FlowError::Capacity),
                // 公共映射会把 40P01 死锁合并到 SerializationConflict，必须先检查原始 SQLSTATE。
                Err(error)
                    if retries < MAX_RETRIES
                        && error.as_database_error().and_then(|e| e.code()).as_deref()
                            == Some("40001") =>
                {
                    let cap_ms = 2_u64 << retries.min(4);
                    retries += 1;
                    let delay = std::time::Duration::from_millis(rand::random_range(1..=cap_ms));
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(map_sqlx_error(error).into()),
            }
        }
    }

    async fn try_start_auth_flow(
        &self,
        kind: FlowKind,
        key: &str,
        code: Option<&str>,
        payload: &serde_json::Value,
        ttl_seconds: i32,
    ) -> Result<Option<FlowStatus>, sqlx::Error> {
        let mut tx = self.pool.primary().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
            .execute(&mut *tx)
            .await?;
        if let Some(code) = code {
            sqlx::query("UPDATE ephemeral_auth_flows SET state='expired',updated_at=clock_timestamp()
                WHERE user_code=$1 AND flow_kind='cli_device_flow' AND state='pending' AND expires_at<=clock_timestamp()")
                .bind(code).execute(&mut *tx).await?;
        }
        let (total, user_active): (i64,i64) = sqlx::query_as(
            "SELECT count(*),count(*) FILTER (WHERE state IN ('pending','approved') AND payload_json->>'user_id'=$2)
             FROM ephemeral_auth_flows WHERE flow_kind=$1 AND expires_at>clock_timestamp()
               AND (flow_kind='cli_step_up' OR state<>'consumed')",
        ).bind(kind.name()).bind(payload["user_id"].as_str()).fetch_one(&mut *tx).await?;
        if user_active >= 8 {
            return Ok(None);
        }
        if total >= 1024 {
            if kind == FlowKind::Device {
                return Ok(None);
            }
            let removed = sqlx::query("DELETE FROM ephemeral_auth_flows WHERE id=(SELECT id FROM ephemeral_auth_flows
                WHERE flow_kind='cli_step_up' AND state IN ('denied','consumed') AND expires_at>clock_timestamp()
                ORDER BY updated_at,id LIMIT 1)")
                .execute(&mut *tx).await?;
            if removed.rows_affected() == 0 {
                return Ok(None);
            }
        }
        let status = sqlx::query_as("WITH t AS (SELECT clock_timestamp() AS ts)
            INSERT INTO ephemeral_auth_flows(flow_kind,lookup_key_hash,user_code,state,payload_json,expires_at,created_at,updated_at)
            SELECT $1,$2,$3,'pending',$4,ts+make_interval(secs=>$5::int),ts,ts FROM t
            RETURNING id,state,expires_at")
            .bind(kind.name()).bind(key).bind(code).bind(payload).bind(ttl_seconds)
            .fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(status))
    }

    pub async fn auth_flow_status(
        &self,
        kind: FlowKind,
        credential: &str,
    ) -> Result<Option<FlowStatus>, FlowError> {
        Ok(sqlx::query_as(
            "SELECT id,state,expires_at FROM ephemeral_auth_flows
            WHERE flow_kind=$1 AND lookup_key_hash=$2 AND expires_at>clock_timestamp()",
        )
        .bind(kind.name())
        .bind(digest(credential)?)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?)
    }

    pub async fn step_up_status(
        &self,
        id: Uuid,
        user_id: &str,
        grant_id: &str,
    ) -> Result<Option<FlowStatus>, FlowError> {
        Ok(sqlx::query_as("SELECT id,state,expires_at FROM ephemeral_auth_flows WHERE flow_kind='cli_step_up'
            AND id=$1 AND payload_json->>'user_id'=$2 AND payload_json->>'grant_id'=$3 AND expires_at>clock_timestamp()")
            .bind(id).bind(user_id).bind(grant_id).fetch_optional(self.pool.primary()).await.map_err(map_sqlx_error)?)
    }

    pub async fn step_up_prompt(
        &self,
        id: Option<Uuid>,
        user_id: &str,
    ) -> Result<Option<(FlowStatus, StepUpBinding)>, FlowError> {
        type PromptRow = (
            Uuid,
            String,
            DateTime<Utc>,
            sqlx::types::Json<StepUpBinding>,
        );
        let row: Option<PromptRow> = sqlx::query_as(
            "SELECT id,state,expires_at,payload_json FROM ephemeral_auth_flows WHERE flow_kind='cli_step_up'
             AND (id=$1 OR ($1 IS NULL AND state='pending')) AND payload_json->>'user_id'=$2
             AND expires_at>clock_timestamp() ORDER BY expires_at,id LIMIT 1")
            .bind(id).bind(user_id).fetch_optional(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(row.map(|(id, state, expires_at, binding)| {
            (
                FlowStatus {
                    id,
                    state,
                    expires_at,
                },
                binding.0,
            )
        }))
    }

    pub async fn decide_step_up(
        &self,
        id: Uuid,
        user_id: &str,
        approved: bool,
    ) -> Result<bool, FlowError> {
        Ok(sqlx::query(
            "UPDATE ephemeral_auth_flows SET state=$3,updated_at=clock_timestamp()
            WHERE flow_kind='cli_step_up' AND id=$1 AND payload_json->>'user_id'=$2
            AND state='pending' AND expires_at>clock_timestamp()",
        )
        .bind(id)
        .bind(user_id)
        .bind(if approved { "approved" } else { "denied" })
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        .rows_affected()
            == 1)
    }

    pub async fn consume_step_up(
        &self,
        credential: &str,
        binding: &StepUpBinding,
    ) -> Result<bool, FlowError> {
        let consumed: Option<Uuid> = sqlx::query_scalar(
            "UPDATE ephemeral_auth_flows SET state='consumed',updated_at=clock_timestamp()
            WHERE flow_kind='cli_step_up' AND lookup_key_hash=$1 AND payload_json=$2
            AND state='approved' AND expires_at>clock_timestamp() RETURNING id",
        )
        .bind(digest(credential)?)
        .bind(json!(binding))
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(consumed.is_some())
    }

    /// 宿主将此编号绑定到已验证的用户和会话后再提交决定，避免短码重用造成 ABA。
    pub async fn pending_device(&self, user_code: &str) -> Result<Option<Uuid>, FlowError> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM ephemeral_auth_flows WHERE flow_kind='cli_device_flow'
            AND user_code=$1 AND state='pending' AND expires_at>clock_timestamp()",
        )
        .bind(code_digest(user_code)?)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?)
    }

    pub async fn decide_device(
        &self,
        id: Uuid,
        user_code: &str,
        grant: Option<&CliGrant>,
    ) -> Result<bool, FlowError> {
        let payload = grant.map(|g| {
            json!({
                "id": g.id,
                "auth_mode": g.auth_mode,
                "user_id": g.user_id,
                "credential_revision": g.credential_revision,
                "default_project_id": g.default_project_id,
            })
        });
        let decision = if grant.is_some() {
            "approved"
        } else {
            "denied"
        };
        let result = sqlx::query(
            "UPDATE ephemeral_auth_flows SET state=$3,payload_json=coalesce($4,payload_json),updated_at=clock_timestamp()
             WHERE flow_kind='cli_device_flow' AND id=$1 AND user_code=$2
               AND state='pending' AND expires_at>clock_timestamp()",
        )
        .bind(id)
        .bind(code_digest(user_code)?)
        .bind(decision)
        .bind(payload)
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    /// 轮询节流与批准结果领取共用行锁；拿到锁后再由数据库判断过期时间。
    pub async fn poll_device(&self, credential: &str) -> Result<DevicePoll, FlowError> {
        let key = digest(credential)?;
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let row: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT id,state FROM ephemeral_auth_flows
             WHERE flow_kind='cli_device_flow' AND lookup_key_hash=$1 AND expires_at>clock_timestamp() FOR UPDATE",
        )
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let result = match row.as_ref().map(|(id, state)| (id, state.as_str())) {
            Some((id, "approved")) => {
                let grant = sqlx::query_as("UPDATE ephemeral_auth_flows SET state='consumed',updated_at=clock_timestamp()
                    WHERE id=$1 AND state='approved' AND expires_at>clock_timestamp()
                    RETURNING payload_json->>'id' AS id,payload_json->>'auth_mode' AS auth_mode,
                    payload_json->>'user_id' AS user_id,(payload_json->>'credential_revision')::bigint AS credential_revision,
                    payload_json->>'default_project_id' AS default_project_id")
                    .bind(id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
                grant.map_or(DevicePoll::Expired, DevicePoll::Approved)
            }
            Some((id, "pending")) => {
                let slowed: Option<bool> = sqlx::query_scalar("WITH t AS (SELECT clock_timestamp() AS ts),
                    poll AS (SELECT ts,LEAST(600,(payload_json->>'interval')::int +
                        CASE WHEN (payload_json->>'next_poll')::timestamptz>ts THEN 5 ELSE 0 END) AS seconds
                        FROM ephemeral_auth_flows,t WHERE id=$1)
                    UPDATE ephemeral_auth_flows SET updated_at=ts,
                        payload_json=jsonb_build_object('interval',seconds,'next_poll',ts+make_interval(secs=>seconds))
                    FROM poll WHERE id=$1 AND state='pending' AND expires_at>ts
                    RETURNING coalesce((OLD.payload_json->>'next_poll')::timestamptz>ts,false)")
                    .bind(id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
                match slowed {
                    Some(true) => DevicePoll::SlowDown,
                    Some(false) => DevicePoll::Pending,
                    None => DevicePoll::Expired,
                }
            }
            Some((_, "denied")) => DevicePoll::Denied,
            _ => DevicePoll::Expired,
        };
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(result)
    }

    pub async fn prune_auth_flows(&self, batch: u32) -> Result<u64, FlowError> {
        Ok(sqlx::query(
            "DELETE FROM ephemeral_auth_flows WHERE id IN (
            SELECT id FROM ephemeral_auth_flows WHERE expires_at<=clock_timestamp()
            ORDER BY expires_at LIMIT $1 FOR UPDATE SKIP LOCKED)",
        )
        .bind(i64::from(batch))
        .execute(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        .rows_affected())
    }
}
