use async_trait::async_trait;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct FingerprintRow {
    pub provider_id: String,
    pub model_id: String,
    pub target_mode: String,
    pub manual_target_id: Option<String>,
    pub top_k: i32,
    pub min_confidence: f64,
    pub reasoning_effort: String,
    pub last_run_id: Option<String>,
    pub last_checked_at_unix_ms: Option<i64>,
    pub last_expected_target_id: Option<String>,
    pub last_target_match_kind: Option<String>,
    pub last_outcome: Option<String>,
    pub last_inconclusive_reason: Option<String>,
    pub last_top1_model_id: Option<String>,
    pub last_top1_confidence: Option<f64>,
    pub last_scores_json: Option<String>,
    pub last_samples_json: Option<String>,
    pub last_bank_version: Option<String>,
    pub last_bank_sha256: Option<String>,
    pub revision: i64,
    pub updated_at_unix_ms: i64,
}

#[async_trait]
pub trait FingerprintStore: Send + Sync {
    async fn list(&self, provider: &str) -> anyhow::Result<Vec<FingerprintRow>>;
    async fn get(&self, provider: &str, model: &str) -> anyhow::Result<Option<FingerprintRow>>;
    /// 仅保存配置，revision 0 也可命中只有探测结果的行；冲突返回 None。
    async fn save(&self, row: FingerprintRow) -> anyhow::Result<Option<FingerprintRow>>;
    /// 只写最近一次结果，不改变配置或其版本。
    async fn save_result(&self, row: FingerprintRow) -> anyhow::Result<()>;
}

// SQLite 与 PostgreSQL 均支持按出现顺序编号的 $N 占位符。
macro_rules! impl_fingerprint_store {
    ($storage:ty) => {
        use crate::storage::fingerprints::{FingerprintRow, FingerprintStore};
        #[async_trait::async_trait]
        impl FingerprintStore for $storage {
            async fn list(&self, provider: &str) -> anyhow::Result<Vec<FingerprintRow>> {
                Ok(sqlx::query_as("SELECT * FROM provider_model_fingerprints WHERE provider_id = $1").bind(provider).fetch_all(self.pool()).await?)
            }
            async fn get(&self, provider: &str, model: &str) -> anyhow::Result<Option<FingerprintRow>> {
                Ok(sqlx::query_as("SELECT * FROM provider_model_fingerprints WHERE provider_id = $1 AND model_id = $2").bind(provider).bind(model).fetch_optional(self.pool()).await?)
            }
            async fn save(&self, row: FingerprintRow) -> anyhow::Result<Option<FingerprintRow>> {
                let statement = if row.revision == 0 {
                    "INSERT INTO provider_model_fingerprints (provider_id, model_id, target_mode, manual_target_id, top_k, min_confidence, reasoning_effort, updated_at_unix_ms, revision)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,1)
                     ON CONFLICT (provider_id, model_id) DO UPDATE SET
                         target_mode=excluded.target_mode, manual_target_id=excluded.manual_target_id, top_k=excluded.top_k,
                         min_confidence=excluded.min_confidence, reasoning_effort=excluded.reasoning_effort,
                         updated_at_unix_ms=excluded.updated_at_unix_ms, revision=1
                     WHERE provider_model_fingerprints.revision=$9 RETURNING *"
                } else {
                    "UPDATE provider_model_fingerprints SET target_mode=$1, manual_target_id=$2, top_k=$3,
                         min_confidence=$4, reasoning_effort=$5, updated_at_unix_ms=$6, revision=revision+1
                     WHERE provider_id=$7 AND model_id=$8 AND revision=$9 RETURNING *"
                };
                let mut query = sqlx::query_as(statement);
                if row.revision == 0 { query = query.bind(&row.provider_id).bind(&row.model_id); }
                query = query.bind(row.target_mode).bind(row.manual_target_id).bind(row.top_k)
                    .bind(row.min_confidence).bind(row.reasoning_effort).bind(row.updated_at_unix_ms);
                if row.revision != 0 { query = query.bind(&row.provider_id).bind(&row.model_id); }
                let mut tx = self.pool().begin_write().await?;
                let saved = query.bind(row.revision).fetch_optional(&mut *tx).await?;
                tx.commit().await?;
                Ok(saved)
            }
            async fn save_result(&self, row: FingerprintRow) -> anyhow::Result<()> {
                let mut tx = self.pool().begin_write().await?;
                sqlx::query("INSERT INTO provider_model_fingerprints (provider_id, model_id, last_run_id, last_checked_at_unix_ms,
                    last_expected_target_id, last_target_match_kind, last_outcome, last_inconclusive_reason, last_top1_model_id,
                    last_top1_confidence, last_scores_json, last_samples_json, last_bank_version, last_bank_sha256, updated_at_unix_ms, revision)
                    VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,0)
                    ON CONFLICT (provider_id, model_id) DO UPDATE SET
                    last_run_id=excluded.last_run_id, last_checked_at_unix_ms=excluded.last_checked_at_unix_ms,
                    last_expected_target_id=excluded.last_expected_target_id, last_target_match_kind=excluded.last_target_match_kind,
                    last_outcome=excluded.last_outcome, last_inconclusive_reason=excluded.last_inconclusive_reason,
                    last_top1_model_id=excluded.last_top1_model_id, last_top1_confidence=excluded.last_top1_confidence,
                    last_scores_json=excluded.last_scores_json, last_samples_json=excluded.last_samples_json,
                    last_bank_version=excluded.last_bank_version, last_bank_sha256=excluded.last_bank_sha256,
                    updated_at_unix_ms=excluded.updated_at_unix_ms")
                    .bind(row.provider_id).bind(row.model_id)
                    .bind(row.last_run_id).bind(row.last_checked_at_unix_ms).bind(row.last_expected_target_id).bind(row.last_target_match_kind).bind(row.last_outcome)
                    .bind(row.last_inconclusive_reason).bind(row.last_top1_model_id).bind(row.last_top1_confidence).bind(row.last_scores_json).bind(row.last_samples_json)
                    .bind(row.last_bank_version).bind(row.last_bank_sha256).bind(row.updated_at_unix_ms)
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(())
            }
        }
    };
}
pub(super) use impl_fingerprint_store;
