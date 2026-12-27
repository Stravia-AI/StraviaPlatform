use super::{Pg18DomainStore, map_sqlx_error};
use crate::storage::fingerprints::{FingerprintRow, FingerprintStore};

const COLUMNS: &str = "provider_id,model_id,target_mode,manual_target_id,top_k,min_confidence,reasoning_effort,last_run_id,
    (extract(epoch FROM last_checked_at)*1000)::bigint AS last_checked_at_unix_ms,
    last_expected_target_id,last_target_match_kind,last_outcome,last_inconclusive_reason,last_top1_model_id,
    last_top1_confidence,last_scores_json::text,last_samples_json::text,last_bank_version,last_bank_sha256,revision,
    (extract(epoch FROM updated_at)*1000)::bigint AS updated_at_unix_ms";

#[async_trait::async_trait]
impl FingerprintStore for Pg18DomainStore {
    async fn list(&self, provider: &str) -> anyhow::Result<Vec<FingerprintRow>> {
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM provider_model_fingerprints WHERE provider_id = $1"
        )))
        .bind(provider)
        .fetch_all(self.pool.primary())
        .await?)
    }
    async fn get(&self, provider: &str, model: &str) -> anyhow::Result<Option<FingerprintRow>> {
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT {COLUMNS} FROM provider_model_fingerprints WHERE provider_id = $1 AND model_id = $2"))).bind(provider).bind(model).fetch_optional(self.pool.primary()).await?)
    }
    async fn save(&self, row: FingerprintRow) -> anyhow::Result<Option<FingerprintRow>> {
        let statement = if row.revision == 0 {
            "INSERT INTO provider_model_fingerprints (provider_id, model_id, target_mode, manual_target_id, top_k, min_confidence, reasoning_effort, updated_at, revision)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,to_timestamp($8::bigint/1000.0),1)
                     ON CONFLICT (provider_id, model_id) DO UPDATE SET
                         target_mode=excluded.target_mode, manual_target_id=excluded.manual_target_id, top_k=excluded.top_k,
                         min_confidence=excluded.min_confidence, reasoning_effort=excluded.reasoning_effort,
                         updated_at=excluded.updated_at, revision=1
                     WHERE provider_model_fingerprints.revision=$9"
        } else {
            "UPDATE provider_model_fingerprints SET target_mode=$3, manual_target_id=$4, top_k=$5,
                         min_confidence=$6, reasoning_effort=$7, updated_at=to_timestamp($8::bigint/1000.0), revision=revision+1
                     WHERE provider_id=$1 AND model_id=$2 AND revision=$9"
        };
        let saved = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{statement} RETURNING {COLUMNS}"
        )))
        .bind(row.provider_id)
        .bind(row.model_id)
        .bind(row.target_mode)
        .bind(row.manual_target_id)
        .bind(row.top_k)
        .bind(row.min_confidence)
        .bind(row.reasoning_effort)
        .bind(row.updated_at_unix_ms)
        .bind(row.revision)
        .fetch_optional(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(saved)
    }
    async fn save_result(&self, row: FingerprintRow) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO provider_model_fingerprints (provider_id, model_id, last_run_id, last_checked_at,
                    last_expected_target_id, last_target_match_kind, last_outcome, last_inconclusive_reason, last_top1_model_id,
                    last_top1_confidence, last_scores_json, last_samples_json, last_bank_version, last_bank_sha256, updated_at, revision)
                    VALUES ($1,$2,$3,to_timestamp($4::bigint/1000.0),$5,$6,$7,$8,$9,$10,$11::text::jsonb,$12::text::jsonb,$13,$14,to_timestamp($15::bigint/1000.0),0)
                    ON CONFLICT (provider_id, model_id) DO UPDATE SET
                    last_run_id=excluded.last_run_id, last_checked_at=excluded.last_checked_at,
                    last_expected_target_id=excluded.last_expected_target_id, last_target_match_kind=excluded.last_target_match_kind,
                    last_outcome=excluded.last_outcome, last_inconclusive_reason=excluded.last_inconclusive_reason,
                    last_top1_model_id=excluded.last_top1_model_id, last_top1_confidence=excluded.last_top1_confidence,
                    last_scores_json=excluded.last_scores_json, last_samples_json=excluded.last_samples_json,
                    last_bank_version=excluded.last_bank_version, last_bank_sha256=excluded.last_bank_sha256,
                    updated_at=excluded.updated_at")
                    .bind(row.provider_id).bind(row.model_id)
                    .bind(row.last_run_id).bind(row.last_checked_at_unix_ms).bind(row.last_expected_target_id).bind(row.last_target_match_kind).bind(row.last_outcome)
                    .bind(row.last_inconclusive_reason).bind(row.last_top1_model_id).bind(row.last_top1_confidence).bind(row.last_scores_json).bind(row.last_samples_json)
                    .bind(row.last_bank_version).bind(row.last_bank_sha256).bind(row.updated_at_unix_ms)
                    .execute(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(())
    }
}
