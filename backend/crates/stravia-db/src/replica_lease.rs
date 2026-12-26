//! 基于社区版 `replica_leases` 表的统一多副本租约实现（D2）。

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use sqlx_pg as sqlx;
use stravia_runtime_contract::replica_lease::{
    LeaseError, ReplicaInfo, ReplicaLease, ReplicaLeaseRegistration,
};

use crate::extension_tx::map_sqlx_error;

const MAX_TTL_SECS: u64 = 86_400;

/// 基于 PostgreSQL 18 `replica_leases` 表的 [`ReplicaLease`] 实现。
#[derive(Clone)]
pub struct PgReplicaLease {
    pool: PgPool,
    registration: ReplicaLeaseRegistration,
}

impl PgReplicaLease {
    pub fn new(pool: PgPool, registration: ReplicaLeaseRegistration) -> Self {
        Self { pool, registration }
    }

    pub fn registration(&self) -> &ReplicaLeaseRegistration {
        &self.registration
    }

    fn validate_registration(&self) -> Result<f64, LeaseError> {
        validate_registration_fields(&self.registration)
    }

    /// 清理所有已过期的副本租约行（触发 `worker_replica_routes` 级联清理，返回清理行数）。
    pub async fn prune_expired(&self) -> Result<u64, LeaseError> {
        let done = sqlx::query("DELETE FROM replica_leases WHERE expires_at <= now()")
            .execute(&self.pool)
            .await
            .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;
        Ok(done.rows_affected())
    }
}

#[async_trait::async_trait]
impl ReplicaLease for PgReplicaLease {
    fn replica_id(&self) -> &str {
        &self.registration.replica_id
    }

    async fn acquire(&self) -> Result<ReplicaInfo, LeaseError> {
        let ttl_secs = self.validate_registration()?;
        let row = sqlx::query(
            "INSERT INTO replica_leases \
                 (replica_id, role, hostname, internal_addr, started_at, heartbeat_at, expires_at, metadata) \
             VALUES \
                 ($1, $2, $3, $4, now(), now(), now() + make_interval(secs => $5), $6) \
             ON CONFLICT (replica_id) DO UPDATE \
                 SET role          = EXCLUDED.role, \
                     hostname      = EXCLUDED.hostname, \
                     internal_addr = EXCLUDED.internal_addr, \
                     heartbeat_at  = now(), \
                     expires_at    = now() + make_interval(secs => $5), \
                     metadata      = EXCLUDED.metadata \
             RETURNING replica_id, role, hostname, internal_addr, started_at, heartbeat_at, expires_at",
        )
        .bind(&self.registration.replica_id)
        .bind(self.registration.role.as_str())
        .bind(&self.registration.hostname)
        .bind(&self.registration.internal_addr)
        .bind(ttl_secs)
        .bind(sqlx::types::Json(&self.registration.metadata))
        .fetch_one(&self.pool)
        .await
        .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;

        decode_replica_info(&row)
    }

    async fn heartbeat(&self) -> Result<ReplicaInfo, LeaseError> {
        let ttl_secs = self.validate_registration()?;
        let row = sqlx::query(
            "UPDATE replica_leases \
             SET heartbeat_at = now(), \
                 expires_at   = now() + make_interval(secs => $2) \
             WHERE replica_id = $1 \
               AND expires_at > now() \
             RETURNING replica_id, role, hostname, internal_addr, started_at, heartbeat_at, expires_at",
        )
        .bind(&self.registration.replica_id)
        .bind(ttl_secs)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;

        match row {
            Some(row) => decode_replica_info(&row),
            None => Err(LeaseError::NotHeld {
                replica_id: self.registration.replica_id.clone(),
            }),
        }
    }

    async fn release(&self) -> Result<(), LeaseError> {
        sqlx::query("DELETE FROM replica_leases WHERE replica_id = $1")
            .bind(&self.registration.replica_id)
            .execute(&self.pool)
            .await
            .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;
        Ok(())
    }

    async fn is_replica_alive(&self, replica_id: &str) -> Result<bool, LeaseError> {
        let alive: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM replica_leases \
                 WHERE replica_id = $1 AND expires_at > now() \
             )",
        )
        .bind(replica_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;
        Ok(alive)
    }

    async fn list_live_replicas(&self) -> Result<Vec<ReplicaInfo>, LeaseError> {
        let rows = sqlx::query(
            "SELECT replica_id, role, hostname, internal_addr, started_at, heartbeat_at, expires_at \
             FROM replica_leases \
             WHERE expires_at > now() \
             ORDER BY replica_id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|err| LeaseError::from(map_sqlx_error(err)))?;

        rows.iter().map(decode_replica_info).collect()
    }
}

fn decode_replica_info(row: &sqlx::postgres::PgRow) -> Result<ReplicaInfo, LeaseError> {
    let map_err = |err: sqlx::Error| LeaseError::from(map_sqlx_error(err));
    Ok(ReplicaInfo {
        replica_id: row.try_get::<String, _>("replica_id").map_err(map_err)?,
        role: row.try_get::<String, _>("role").map_err(map_err)?,
        hostname: row
            .try_get::<Option<String>, _>("hostname")
            .map_err(map_err)?,
        internal_addr: row
            .try_get::<Option<String>, _>("internal_addr")
            .map_err(map_err)?,
        started_at: row
            .try_get::<DateTime<Utc>, _>("started_at")
            .map_err(map_err)?,
        heartbeat_at: row
            .try_get::<DateTime<Utc>, _>("heartbeat_at")
            .map_err(map_err)?,
        expires_at: row
            .try_get::<DateTime<Utc>, _>("expires_at")
            .map_err(map_err)?,
    })
}

fn validate_registration_fields(reg: &ReplicaLeaseRegistration) -> Result<f64, LeaseError> {
    if reg.replica_id.trim().is_empty() {
        return Err(LeaseError::InvalidConfig(
            "replica_id must not be empty".to_owned(),
        ));
    }
    if reg.ttl_secs == 0 || reg.ttl_secs > MAX_TTL_SECS {
        return Err(LeaseError::InvalidConfig(format!(
            "ttl_secs must be in 1..={MAX_TTL_SECS}, got {}",
            reg.ttl_secs
        )));
    }
    if !reg.metadata.is_object() {
        return Err(LeaseError::InvalidConfig(
            "replica metadata must be a JSON object".to_owned(),
        ));
    }
    Ok(reg.ttl_secs as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use stravia_runtime_contract::replica_lease::ReplicaRole;

    #[test]
    fn rejects_invalid_replica_registration_configs() {
        let mut reg = ReplicaLeaseRegistration::new("node-1", ReplicaRole::Gateway);
        assert!(validate_registration_fields(&reg).is_ok());

        reg.replica_id = "   ".to_owned();
        assert!(matches!(
            validate_registration_fields(&reg),
            Err(LeaseError::InvalidConfig(_))
        ));

        let mut zero_ttl = ReplicaLeaseRegistration::new("node-1", ReplicaRole::Gateway);
        zero_ttl.ttl_secs = 0;
        assert!(matches!(
            validate_registration_fields(&zero_ttl),
            Err(LeaseError::InvalidConfig(_))
        ));

        let mut huge_ttl = ReplicaLeaseRegistration::new("node-1", ReplicaRole::Gateway);
        huge_ttl.ttl_secs = MAX_TTL_SECS + 1;
        assert!(matches!(
            validate_registration_fields(&huge_ttl),
            Err(LeaseError::InvalidConfig(_))
        ));
    }
}
