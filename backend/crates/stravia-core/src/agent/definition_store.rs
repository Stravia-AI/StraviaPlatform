use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::{PgPool, SqlitePool};
use tokio::sync::RwLock;

use stravia_runtime_contract::agent::{
    AgentDefinitionConfig, AgentDefinitionError, AgentDefinitionId, AgentDefinitionSpec,
};

#[async_trait]
pub(crate) trait AgentDefinitionStore: Send + Sync {
    async fn media_snapshot(
        &self,
        id: &AgentDefinitionId,
        audio: Option<&dyn crate::storage::SettingsStore>,
    ) -> Result<(AgentDefinitionConfig, i64, Option<String>), AgentDefinitionError>;
    async fn replace_media(
        &self,
        id: &AgentDefinitionId,
        revision: i64,
        config: &AgentDefinitionConfig,
        audio: Option<(&str, &dyn crate::storage::traits::SettingsStore)>,
    ) -> Result<Option<i64>, AgentDefinitionError>;
    async fn synchronize_revision(
        &self,
        spec: &AgentDefinitionSpec,
        spec_hash: &str,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError>;

    async fn load_revision(
        &self,
        id: &AgentDefinitionId,
        revision: u32,
    ) -> Result<Option<(AgentDefinitionSpec, String)>, AgentDefinitionError>;

    async fn patch_config(
        &self,
        id: &AgentDefinitionId,
        config: AgentDefinitionConfig,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError>;
}
type RevisionKey = (AgentDefinitionId, u32);
type StoredRevision = (AgentDefinitionSpec, String);
type RevisionMap = HashMap<RevisionKey, StoredRevision>;
type RevisionStore = Arc<RwLock<RevisionMap>>;

#[derive(Clone, Default)]
pub(crate) struct MemoryAgentDefinitionStore {
    revisions: RevisionStore,
    configs: Arc<RwLock<HashMap<AgentDefinitionId, (AgentDefinitionConfig, i64)>>>,
}

#[async_trait]
impl AgentDefinitionStore for MemoryAgentDefinitionStore {
    async fn media_snapshot(
        &self,
        id: &AgentDefinitionId,
        audio: Option<&dyn crate::storage::SettingsStore>,
    ) -> Result<(AgentDefinitionConfig, i64, Option<String>), AgentDefinitionError> {
        let configs = self.configs.read().await;
        let (config, revision) = configs.get(id).ok_or(AgentDefinitionError::NotFound)?;
        let raw = match audio {
            Some(store) => store
                .get(crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY)
                .await
                .map_err(|e| AgentDefinitionError::Storage(e.to_string()))?,
            None => None,
        };
        Ok((config.clone(), *revision, raw))
    }
    async fn replace_media(
        &self,
        id: &AgentDefinitionId,
        revision: i64,
        config: &AgentDefinitionConfig,
        audio: Option<(&str, &dyn crate::storage::traits::SettingsStore)>,
    ) -> Result<Option<i64>, AgentDefinitionError> {
        let mut configs = self.configs.write().await;
        let (current, version) = configs.get_mut(id).ok_or(AgentDefinitionError::NotFound)?;
        if *version != revision {
            return Ok(None);
        }
        if let Some((value, settings)) = audio {
            settings
                .set(
                    crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY,
                    value,
                )
                .await
                .map_err(|e| AgentDefinitionError::Storage(e.to_string()))?;
        }
        *current = config.clone();
        *version += 1;
        Ok(Some(*version))
    }
    async fn synchronize_revision(
        &self,
        spec: &AgentDefinitionSpec,
        spec_hash: &str,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError> {
        let key = (spec.id.clone(), spec.revision);
        let mut revisions = self.revisions.write().await;
        if let Some((_, existing_hash)) = revisions.get(&key) {
            if existing_hash != spec_hash {
                return Err(AgentDefinitionError::Invalid(format!(
                    "revision {} for {} changed without a version bump",
                    spec.revision,
                    spec.id.as_str()
                )));
            }
        } else {
            revisions.insert(key, (spec.clone(), spec_hash.to_owned()));
        }
        drop(revisions);
        Ok(self
            .configs
            .write()
            .await
            .entry(spec.id.clone())
            .or_default()
            .0
            .clone())
    }

    async fn load_revision(
        &self,
        id: &AgentDefinitionId,
        revision: u32,
    ) -> Result<Option<(AgentDefinitionSpec, String)>, AgentDefinitionError> {
        Ok(self
            .revisions
            .read()
            .await
            .get(&(id.clone(), revision))
            .cloned())
    }

    async fn patch_config(
        &self,
        id: &AgentDefinitionId,
        config: AgentDefinitionConfig,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError> {
        let mut configs = self.configs.write().await;
        let current = configs.get_mut(id).ok_or(AgentDefinitionError::NotFound)?;
        current.0 = config.clone();
        current.1 += 1;
        Ok(config)
    }
}

#[derive(Clone)]
pub(crate) enum SqlAgentDefinitionStore {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl SqlAgentDefinitionStore {
    pub(crate) fn sqlite(pool: SqlitePool) -> Self {
        Self::Sqlite(pool)
    }

    pub(crate) fn postgres(pool: PgPool) -> Self {
        Self::Postgres(pool)
    }
}

fn storage_error(error: impl std::error::Error + 'static) -> AgentDefinitionError {
    AgentDefinitionError::Storage(error.to_string())
}

fn encode_spec(spec: &AgentDefinitionSpec) -> Result<String, AgentDefinitionError> {
    serde_json::to_string(spec).map_err(storage_error)
}

fn decode_spec(value: String) -> Result<AgentDefinitionSpec, AgentDefinitionError> {
    serde_json::from_str(&value).map_err(storage_error)
}

fn same_revision(
    existing_hash: &str,
    existing_json: &str,
    spec_hash: &str,
    spec_json: &str,
) -> Result<bool, AgentDefinitionError> {
    if existing_hash == spec_hash {
        return Ok(true);
    }
    // serde_json feature unification can change object key order between hosts.
    // Compare content without rewriting any previously persisted revision.
    let existing: serde_json::Value = serde_json::from_str(existing_json).map_err(storage_error)?;
    let current: serde_json::Value = serde_json::from_str(spec_json).map_err(storage_error)?;
    Ok(existing == current)
}

#[async_trait]
impl AgentDefinitionStore for SqlAgentDefinitionStore {
    async fn media_snapshot(
        &self,
        id: &AgentDefinitionId,
        audio: Option<&dyn crate::storage::SettingsStore>,
    ) -> Result<(AgentDefinitionConfig, i64, Option<String>), AgentDefinitionError> {
        // 绑定、版本和 STT 参数来自同一条语句的读快照。
        let sql = "SELECT enabled, model_id, thinking_level, updated_at, (SELECT value FROM settings WHERE name=$2) FROM agent_definition_configs WHERE definition_id = $1";
        let key = audio.map(|_| crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY);
        let (enabled, model_id, level, revision, raw): (
            bool,
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
        ) = match self {
            Self::Sqlite(pool) => {
                sqlx::query_as(sql)
                    .bind(id.as_str())
                    .bind(key)
                    .fetch_one(pool)
                    .await
            }
            Self::Postgres(pool) => {
                sqlx::query_as("SELECT enabled, model_id, thinking_level, (extract(epoch FROM updated_at)*1000)::bigint, (SELECT value FROM settings WHERE name=$2) FROM agent_definition_configs WHERE definition_id=$1")
                    .bind(id.as_str())
                    .bind(key)
                    .fetch_one(pool)
                    .await
            }
        }
        .map_err(storage_error)?;
        Ok((
            AgentDefinitionConfig {
                enabled,
                model_id,
                thinking_level: decode_thinking_level(level)?,
            },
            revision,
            raw,
        ))
    }
    async fn replace_media(
        &self,
        id: &AgentDefinitionId,
        revision: i64,
        config: &AgentDefinitionConfig,
        audio: Option<(&str, &dyn crate::storage::traits::SettingsStore)>,
    ) -> Result<Option<i64>, AgentDefinitionError> {
        // 定义行兼作同模态写入的版本栅栏，音频参数与绑定必须同时生效。
        let now = chrono::Utc::now()
            .timestamp_millis()
            .max(revision.saturating_add(1));
        macro_rules! replace {
            ($begin:expr, $timestamp:literal, $now:expr, $revision:expr) => {{
                let mut tx=$begin.await.map_err(storage_error)?;
                let matched=sqlx::query("UPDATE agent_definition_configs SET enabled=$1, model_id=$2, thinking_level=$3, updated_at=$4 WHERE definition_id=$5 AND updated_at=$6")
                .bind(config.enabled).bind(&config.model_id).bind(config.thinking_level.map(|v|v.as_str())).bind($now).bind(id.as_str()).bind($revision)
                .execute(&mut *tx).await.map_err(storage_error)?.rows_affected()==1;
                if matched && let Some((value,_))=audio {
                    sqlx::query(concat!("INSERT INTO settings (name,value) VALUES ($1,$2) ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_at=",$timestamp))
                    .bind(crate::media::stt_bridge::AUDIO_UNDERSTANDING_CONFIG_SETTINGS_KEY).bind(value).execute(&mut *tx).await.map_err(storage_error)?;
                }
                tx.commit().await.map_err(storage_error)?;
                Ok(matched.then_some(now))
            }};
        }
        match self {
            Self::Sqlite(pool) => replace!(pool.begin_write(), "datetime('now')", now, revision),
            Self::Postgres(pool) => replace!(
                pool.begin(),
                "CURRENT_TIMESTAMP",
                chrono::DateTime::from_timestamp_millis(now),
                chrono::DateTime::from_timestamp_millis(revision)
            ),
        }
    }
    async fn synchronize_revision(
        &self,
        spec: &AgentDefinitionSpec,
        spec_hash: &str,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError> {
        let spec_json = encode_spec(spec)?;
        let now = chrono::Utc::now().timestamp_millis();
        match self {
            Self::Sqlite(pool) => {
                let mut transaction = pool.begin_write().await.map_err(storage_error)?;
                sqlx::query(
                    "INSERT OR IGNORE INTO agent_definition_revisions \
                     (definition_id, slug, version, spec_hash, spec_json, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(spec.id.as_str())
                .bind(spec.slug.as_str())
                .bind(i64::from(spec.revision))
                .bind(spec_hash)
                .bind(&spec_json)
                .bind(now)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                let (existing_hash, existing_json): (String, String) = sqlx::query_as(
                    "SELECT spec_hash, spec_json FROM agent_definition_revisions \
                     WHERE definition_id = ? AND version = ?",
                )
                .bind(spec.id.as_str())
                .bind(i64::from(spec.revision))
                .fetch_one(&mut *transaction)
                .await
                .map_err(storage_error)?;
                if !same_revision(&existing_hash, &existing_json, spec_hash, &spec_json)? {
                    return Err(revision_mismatch(spec));
                }
                sqlx::query(
                    "INSERT OR IGNORE INTO agent_definition_configs \
                     (definition_id, enabled, model_id, updated_at) VALUES (?, 0, NULL, ?)",
                )
                .bind(spec.id.as_str())
                .bind(now)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                let (enabled, model_id, thinking_level): (bool, Option<String>, Option<String>) =
                    sqlx::query_as(
                        "SELECT enabled, model_id, thinking_level FROM agent_definition_configs \
                         WHERE definition_id = ?",
                    )
                    .bind(spec.id.as_str())
                    .fetch_one(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
                Ok(AgentDefinitionConfig {
                    enabled,
                    model_id,
                    thinking_level: decode_thinking_level(thinking_level)?,
                })
            }
            Self::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(storage_error)?;
                sqlx::query(
                    "INSERT INTO agent_definition_revisions \
                     (definition_id, slug, version, spec_hash, spec_json, created_at) \
                     VALUES ($1, $2, $3, $4, $5::jsonb, to_timestamp($6::bigint / 1000.0)) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(spec.id.as_str())
                .bind(spec.slug.as_str())
                .bind(i64::from(spec.revision))
                .bind(spec_hash)
                .bind(&spec_json)
                .bind(now)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                let (existing_hash, existing_json): (String, String) = sqlx::query_as(
                    "SELECT spec_hash, spec_json::text FROM agent_definition_revisions \
                     WHERE definition_id = $1 AND version = $2 FOR UPDATE",
                )
                .bind(spec.id.as_str())
                .bind(i64::from(spec.revision))
                .fetch_one(&mut *transaction)
                .await
                .map_err(storage_error)?;
                if !same_revision(&existing_hash, &existing_json, spec_hash, &spec_json)? {
                    return Err(revision_mismatch(spec));
                }
                sqlx::query(
                    "INSERT INTO agent_definition_configs \
                     (definition_id, enabled, model_id, updated_at) VALUES ($1, FALSE, NULL, to_timestamp($2::bigint / 1000.0)) \
                     ON CONFLICT (definition_id) DO NOTHING",
                )
                .bind(spec.id.as_str())
                .bind(now)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                let (enabled, model_id, thinking_level): (bool, Option<String>, Option<String>) =
                    sqlx::query_as(
                        "SELECT enabled, model_id, thinking_level FROM agent_definition_configs \
                         WHERE definition_id = $1",
                    )
                    .bind(spec.id.as_str())
                    .fetch_one(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
                Ok(AgentDefinitionConfig {
                    enabled,
                    model_id,
                    thinking_level: decode_thinking_level(thinking_level)?,
                })
            }
        }
    }

    async fn load_revision(
        &self,
        id: &AgentDefinitionId,
        revision: u32,
    ) -> Result<Option<(AgentDefinitionSpec, String)>, AgentDefinitionError> {
        let row: Option<(String, String)> = match self {
            Self::Sqlite(pool) => {
                sqlx::query_as(
                    "SELECT spec_json, spec_hash FROM agent_definition_revisions \
                 WHERE definition_id = ? AND version = ?",
                )
                .bind(id.as_str())
                .bind(i64::from(revision))
                .fetch_optional(pool)
                .await
            }
            Self::Postgres(pool) => {
                sqlx::query_as(
                    "SELECT spec_json::text, spec_hash FROM agent_definition_revisions \
                 WHERE definition_id = $1 AND version = $2",
                )
                .bind(id.as_str())
                .bind(i64::from(revision))
                .fetch_optional(pool)
                .await
            }
        }
        .map_err(storage_error)?;
        row.map(|(spec, hash)| decode_spec(spec).map(|spec| (spec, hash)))
            .transpose()
    }

    async fn patch_config(
        &self,
        id: &AgentDefinitionId,
        config: AgentDefinitionConfig,
    ) -> Result<AgentDefinitionConfig, AgentDefinitionError> {
        let now = chrono::Utc::now().timestamp_millis();
        let rows = match self {
            Self::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage_error)?;
                let result = sqlx::query(
                    "UPDATE agent_definition_configs \
                     SET enabled = ?, model_id = ?, thinking_level = ?, updated_at = max(updated_at+1, ?) \
                     WHERE definition_id = ?",
                )
                .bind(config.enabled)
                .bind(&config.model_id)
                .bind(config.thinking_level.map(|level| level.as_str()))
                .bind(now)
                .bind(id.as_str())
                .execute(&mut *connection)
                .await
                .map_err(storage_error)?;
                connection.commit().await.map_err(storage_error)?;
                Ok(result.rows_affected())
            }
            Self::Postgres(pool) => sqlx::query(
                "UPDATE agent_definition_configs \
                 SET enabled = $1, model_id = $2, thinking_level = $3, updated_at = greatest(updated_at + interval '1 millisecond', to_timestamp($4::bigint / 1000.0)) \
                 WHERE definition_id = $5",
            )
            .bind(config.enabled)
            .bind(&config.model_id)
            .bind(config.thinking_level.map(|level| level.as_str()))
            .bind(now)
            .bind(id.as_str())
            .execute(pool)
            .await
            .map(|result| result.rows_affected()),
        }
        .map_err(storage_error)?;
        if rows == 0 {
            return Err(AgentDefinitionError::NotFound);
        }
        Ok(config)
    }
}

fn decode_thinking_level(
    value: Option<String>,
) -> Result<Option<stravia_runtime_contract::thinking::ThinkingLevel>, AgentDefinitionError> {
    value
        .map(|value| {
            stravia_runtime_contract::thinking::ThinkingLevel::from_wire(&value)
                .map_err(|error| AgentDefinitionError::Storage(error.to_string()))
        })
        .transpose()
}

fn revision_mismatch(spec: &AgentDefinitionSpec) -> AgentDefinitionError {
    AgentDefinitionError::Invalid(format!(
        "revision {} for {} changed without a version bump",
        spec.revision,
        spec.id.as_str()
    ))
}
