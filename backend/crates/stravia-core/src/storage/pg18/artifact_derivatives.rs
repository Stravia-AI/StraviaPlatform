//! 衍生物仅在两端均 ready 且未过期时可用。基线没有独立状态或 GC 列，
//! 缓存随任一 artifact 的生命周期级联删除，显式失效按旧目标做 CAS。
//! content_digest 去重可能让多个引用共享同一对象。发布落败、替换或失效均不删除
//! artifacts 行或 backend_key；由 artifact 过期回收流程统一清理对象。
use super::Pg18DomainStore;
use anyhow::ensure;
use stravia_runtime_contract::principal::PrincipalScope;

#[derive(Clone, Copy)]
pub enum Derivative<'a> {
    Media {
        profile: &'a str,
    },
    AudioTranscript {
        route: &'a str,
        params_hash: &'a str,
    },
}

impl Derivative<'_> {
    fn key(&self) -> (&'static str, String) {
        match self {
            Self::Media { profile } => ("media", profile.to_string()),
            Self::AudioTranscript { route, params_hash } => (
                "audio_transcript",
                serde_json::json!([route, params_hash]).to_string(),
            ),
        }
    }
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
pub struct CachedDerivative {
    pub derivative_artifact_id: String,
    pub audio_duration_ms: Option<i64>,
    pub stt_route_id: Option<String>,
    pub params_hash: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl Pg18DomainStore {
    /// 保留首次有效发布，允许替换仍未级联删除的过期目标。
    pub async fn publish_derivative(
        &self,
        scope: &PrincipalScope,
        source: &str,
        kind: Derivative<'_>,
        target: &str,
        duration_ms: Option<i64>,
    ) -> anyhow::Result<bool> {
        let (name, key) = kind.key();
        let (route, hash) = match kind {
            Derivative::Media { .. } => (None, None),
            Derivative::AudioTranscript { route, params_hash } => (Some(route), Some(params_hash)),
        };
        let principal = scope.canonical_storage_key();
        let mut tx = self.pool.primary().begin().await?;
        let ready = sqlx::query(
            "SELECT id FROM artifacts WHERE principal=$1 AND id IN ($2,$3) AND state='ready'
            AND expires_at>clock_timestamp() ORDER BY id FOR SHARE",
        )
        .bind(&principal)
        .bind(source)
        .bind(target)
        .fetch_all(&mut *tx)
        .await?;
        let keep_original = matches!(kind, Derivative::Media { .. }) && source == target;
        ensure!(
            ready.len() == if keep_original { 1 } else { 2 },
            "live artifacts required"
        );
        // 正向确认旧目标已失效，不把语句快照中尚不可见的并发赢家当成过期记录。
        let inserted = sqlx::query_scalar::<_, bool>(
            "INSERT INTO artifact_derivatives(source_artifact_id,derivative_kind,scope_principal,
            derivative_key,derivative_artifact_id,stt_route_id,params_hash,audio_duration_ms)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8)
            ON CONFLICT(source_artifact_id,derivative_kind,scope_principal,derivative_key)
            DO UPDATE SET derivative_artifact_id=excluded.derivative_artifact_id,
                audio_duration_ms=excluded.audio_duration_ms,created_at=clock_timestamp()
            WHERE EXISTS (SELECT FROM artifacts t WHERE t.id=artifact_derivatives.derivative_artifact_id
                AND (t.state<>'ready' OR t.principal<>excluded.scope_principal OR t.expires_at<=clock_timestamp()))
            RETURNING NEW.derivative_artifact_id=$5 AND OLD.derivative_artifact_id IS DISTINCT FROM $5",
        )
        .bind(source)
        .bind(name)
        .bind(principal)
        .bind(key)
        .bind(target)
        .bind(route)
        .bind(hash)
        .bind(duration_ms)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(inserted.unwrap_or(false))
    }

    pub async fn derivative(
        &self,
        scope: &PrincipalScope,
        source: &str,
        kind: Derivative<'_>,
    ) -> sqlx::Result<Option<CachedDerivative>> {
        let (name, key) = kind.key();
        self.live_derivative(scope, source, name, Some(&key)).await
    }

    /// 不限定 STT 路由或参数时，取同主体、同源最新的有效转录。
    pub async fn find_latest_for_source(
        &self,
        scope: &PrincipalScope,
        source: &str,
    ) -> sqlx::Result<Option<CachedDerivative>> {
        self.live_derivative(scope, source, "audio_transcript", None)
            .await
    }

    async fn live_derivative(
        &self,
        scope: &PrincipalScope,
        source: &str,
        name: &str,
        key: Option<&str>,
    ) -> sqlx::Result<Option<CachedDerivative>> {
        sqlx::query_as("SELECT d.derivative_artifact_id,d.audio_duration_ms,d.stt_route_id,d.params_hash,d.created_at
            FROM artifact_derivatives d
            JOIN artifacts s ON s.id=d.source_artifact_id JOIN artifacts t ON t.id=d.derivative_artifact_id
            WHERE d.source_artifact_id=$1 AND d.derivative_kind=$2 AND d.scope_principal=$3
            AND ($4::text IS NULL OR d.derivative_key=$4)
            AND s.principal=$3 AND t.principal=$3 AND s.state='ready' AND t.state='ready'
            AND least(s.expires_at,t.expires_at)>clock_timestamp()
            ORDER BY d.created_at DESC,d.derivative_key DESC LIMIT 1")
            .bind(source).bind(name).bind(scope.canonical_storage_key()).bind(key).fetch_optional(self.pool.primary()).await
    }

    pub async fn invalidate_derivative(
        &self,
        scope: &PrincipalScope,
        source: &str,
        kind: Derivative<'_>,
        expected: &str,
    ) -> sqlx::Result<bool> {
        let (name, key) = kind.key();
        Ok(sqlx::query(
            "DELETE FROM artifact_derivatives WHERE source_artifact_id=$1 AND derivative_kind=$2
            AND scope_principal=$3 AND derivative_key=$4 AND derivative_artifact_id=$5",
        )
        .bind(source)
        .bind(name)
        .bind(scope.canonical_storage_key())
        .bind(key)
        .bind(expected)
        .execute(self.pool.primary())
        .await?
        .rows_affected()
            == 1)
    }
}
