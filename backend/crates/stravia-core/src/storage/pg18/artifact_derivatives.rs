//! 衍生物仅在两端均 ready 且未过期时可用。基线没有独立状态或 GC 列，
//! 缓存随任一 artifact 的生命周期级联删除，显式失效按旧目标做 CAS。
//! content_digest 去重可能让多个引用共享同一对象。发布落败、替换或失效均不删除
//! artifacts 行或 backend_key；由 artifact 过期回收流程统一清理对象。
use super::{AudioTranscriptDerivativeStore, Pg18DomainStore};
use stravia_media::store::{MediaMappings, MediaStoreError};
#[async_trait::async_trait]
impl MediaMappings for Pg18DomainStore {
    async fn publish(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
        target: &str,
    ) -> Result<bool, MediaStoreError> {
        self.publish_at(
            principal,
            source,
            Derivative::Media { profile },
            target,
            None,
            None,
        )
        .await
        .map_err(|e| MediaStoreError::Storage(e.to_string()))
    }
    async fn lookup(
        &self,
        principal: &str,
        source: &str,
        profile: &str,
    ) -> Result<Option<String>, MediaStoreError> {
        self.live_derivative(principal, source, "media", Some(profile))
            .await
            .map(|row| row.map(|r| r.derivative_artifact_id))
            .map_err(|e| MediaStoreError::Storage(e.to_string()))
    }
    async fn expires_at(&self, principal: &str, source: &str) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT (extract(epoch FROM expires_at)*1000)::bigint FROM artifacts WHERE principal=$1 AND id=$2 AND state='ready'").bind(principal).bind(source).fetch_optional(self.pool.primary()).await
    }
}
use anyhow::Context;
use anyhow::ensure;
use stravia_runtime_contract::principal::PrincipalScope;
use stravia_worker::{AudioTranscriptDerivativeRecord, UpsertAudioTranscriptDerivative};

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
        self.publish_at(
            &scope.canonical_storage_key(),
            source,
            kind,
            target,
            duration_ms,
            None,
        )
        .await
    }

    async fn publish_at(
        &self,
        principal: &str,
        source: &str,
        kind: Derivative<'_>,
        target: &str,
        duration_ms: Option<i64>,
        created_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<bool> {
        let (name, key) = kind.key();
        let (route, hash) = match kind {
            Derivative::Media { .. } => (None, None),
            Derivative::AudioTranscript { route, params_hash } => (Some(route), Some(params_hash)),
        };
        let mut tx = self.pool.primary().begin().await?;
        let ready = sqlx::query(
            "SELECT id FROM artifacts WHERE principal=$1 AND id IN ($2,$3) AND state='ready'
            AND expires_at>clock_timestamp() ORDER BY id FOR SHARE",
        )
        .bind(principal)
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
            derivative_key,derivative_artifact_id,stt_route_id,params_hash,audio_duration_ms,created_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,coalesce($9,clock_timestamp()))
            ON CONFLICT(source_artifact_id,derivative_kind,scope_principal,derivative_key)
            DO UPDATE SET derivative_artifact_id=excluded.derivative_artifact_id,
                audio_duration_ms=excluded.audio_duration_ms,created_at=excluded.created_at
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
        .bind(created_at)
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
        self.live_derivative(&scope.canonical_storage_key(), source, name, Some(&key))
            .await
    }

    /// 不限定 STT 路由或参数时，取同主体、同源最新的有效转录。
    pub async fn find_latest_for_source(
        &self,
        scope: &PrincipalScope,
        source: &str,
    ) -> sqlx::Result<Option<CachedDerivative>> {
        self.live_derivative(
            &scope.canonical_storage_key(),
            source,
            "audio_transcript",
            None,
        )
        .await
    }

    async fn live_derivative(
        &self,
        principal: &str,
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
            .bind(source).bind(name).bind(principal).bind(key).fetch_optional(self.pool.primary()).await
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

// STT 与 artifacts 共用 continuation_key，按原值匹配，不转换为项目作用域键。
fn artifact_principal(principal: &str) -> anyhow::Result<&str> {
    ensure!(!principal.trim().is_empty(), "invalid artifact principal");
    Ok(principal)
}

impl CachedDerivative {
    fn transcript(
        self,
        principal: &str,
        source: &str,
    ) -> anyhow::Result<AudioTranscriptDerivativeRecord> {
        Ok(AudioTranscriptDerivativeRecord {
            source_artifact_id: source.into(),
            principal: principal.into(),
            stt_route_id: self.stt_route_id.context("missing transcript route")?,
            params_hash: self.params_hash.context("missing transcript parameters")?,
            derivative_artifact_id: self.derivative_artifact_id,
            audio_duration_ms: self.audio_duration_ms.map(u64::try_from).transpose()?,
            created_at: self.created_at.timestamp_millis(),
        })
    }
}

#[async_trait::async_trait]
impl AudioTranscriptDerivativeStore for Pg18DomainStore {
    async fn find_derivative(
        &self,
        principal: &str,
        source: &str,
        route: &str,
        params_hash: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        let (name, key) = Derivative::AudioTranscript { route, params_hash }.key();
        self.live_derivative(artifact_principal(principal)?, source, name, Some(&key))
            .await?
            .map(|row| row.transcript(principal, source))
            .transpose()
    }
    async fn find_latest_for_source(
        &self,
        principal: &str,
        source: &str,
    ) -> anyhow::Result<Option<AudioTranscriptDerivativeRecord>> {
        self.live_derivative(
            artifact_principal(principal)?,
            source,
            "audio_transcript",
            None,
        )
        .await?
        .map(|row| row.transcript(principal, source))
        .transpose()
    }
    async fn insert_ignore(&self, input: UpsertAudioTranscriptDerivative) -> anyhow::Result<bool> {
        self.publish_at(
            artifact_principal(&input.principal)?,
            &input.source_artifact_id,
            Derivative::AudioTranscript {
                route: &input.stt_route_id,
                params_hash: &input.params_hash,
            },
            &input.derivative_artifact_id,
            input.audio_duration_ms.map(i64::try_from).transpose()?,
            Some(
                chrono::DateTime::from_timestamp_millis(input.created_at)
                    .context("invalid transcript timestamp")?,
            ),
        )
        .await
    }
    async fn delete_by_artifact(&self, id: &str) -> anyhow::Result<u64> {
        Ok(sqlx::query("DELETE FROM artifact_derivatives WHERE derivative_kind='audio_transcript' AND (source_artifact_id=$1 OR derivative_artifact_id=$1)").bind(id).execute(self.pool.primary()).await?.rows_affected())
    }
    async fn purge_principal(&self, principal: &str) -> anyhow::Result<u64> {
        Ok(sqlx::query("DELETE FROM artifact_derivatives WHERE derivative_kind='audio_transcript' AND scope_principal=$1").bind(artifact_principal(principal)?).execute(self.pool.primary()).await?.rows_affected())
    }
}
