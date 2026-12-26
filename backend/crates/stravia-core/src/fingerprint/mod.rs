//! 供应商模型的手动指纹检测。仅保留最近一次的判定与采样状态，不保存提示或回答。
mod bank;
mod detector;
mod probe;
mod types;
use crate::{Gateway, storage::fingerprints::FingerprintRow};
use FingerprintProbeError as Error;
use bank::{Banks, LoadedBank};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
};
pub use types::*;

pub(crate) struct Runtime {
    pub(crate) banks: Banks,
    active: Mutex<HashMap<(String, String), FingerprintActiveProbe>>,
    slots: tokio::sync::Semaphore,
}
impl Runtime {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            banks: Banks::new(root),
            active: Default::default(),
            slots: tokio::sync::Semaphore::new(4),
        }
    }
}
fn normalized(id: &str) -> String {
    static SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:(?::(?:free|nitro|extended|thinking))|[-@][0-9]{8}|-[0-9]{4}-[0-9]{2}-[0-9]{2})+$",
        )
        .expect("static model suffix pattern")
    });
    let key = crate::provider_models::model_id_match_key(id);
    SUFFIX.replace(&key, "").into_owned()
}
fn resolve(
    models: &[FingerprintBankModel],
    id: &str,
    manual: Option<&str>,
) -> (Option<String>, FingerprintMatchKind) {
    use FingerprintMatchKind::*;
    let miss = (None, Unmatched);
    if let Some(m) = manual {
        return if models.iter().any(|x| x.id == m) {
            (Some(m.into()), Manual)
        } else {
            miss
        };
    }
    let mut exact = models
        .iter()
        .filter(|x| x.id.eq_ignore_ascii_case(id.trim()));
    if let Some(m) = exact.next() {
        return if exact.next().is_none() {
            (Some(m.id.clone()), Exact)
        } else {
            miss
        };
    }
    let key = normalized(id);
    if key.is_empty() {
        return miss;
    }
    let mut candidates = models.iter().filter(|x| normalized(&x.id) == key);
    match (candidates.next(), candidates.next()) {
        (Some(m), None) => (Some(m.id.clone()), Normalized),
        _ => miss,
    }
}
fn validate(k: u8, min: f64) -> Result<(), Error> {
    if (1..=5).contains(&k) && (0.0..=1.0).contains(&min) {
        Ok(())
    } else {
        Err(Error::InvalidPolicy)
    }
}
fn encode(value: impl serde::Serialize) -> anyhow::Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("invalid enum"))?
        .into())
}
fn decode<T: serde::de::DeserializeOwned>(s: String) -> anyhow::Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(s))?)
}
pub(crate) fn fresh(p: &str, m: &str) -> FingerprintRow {
    FingerprintRow {
        provider_id: p.into(),
        model_id: m.into(),
        target_mode: "auto".into(),
        manual_target_id: None,
        top_k: 1,
        min_confidence: 0.,
        reasoning_effort: "low".into(),
        last_run_id: None,
        last_checked_at_unix_ms: None,
        last_expected_target_id: None,
        last_target_match_kind: None,
        last_outcome: None,
        last_inconclusive_reason: None,
        last_top1_model_id: None,
        last_top1_confidence: None,
        last_scores_json: None,
        last_samples_json: None,
        last_bank_version: None,
        last_bank_sha256: None,
        revision: 0,
        updated_at_unix_ms: now(),
    }
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn project(
    r: FingerprintRow,
    bank: Option<&LoadedBank>,
    active_probe: Option<FingerprintActiveProbe>,
) -> anyhow::Result<FingerprintDetail> {
    use FingerprintState::*;
    let models = bank.map_or(&[][..], |b| b.models.as_slice());
    let (automatic_target_id, automatic_match_kind) = resolve(models, &r.model_id, None);
    let (resolved_target_id, target_match_kind) = if r.manual_target_id.is_none() {
        (automatic_target_id.clone(), automatic_match_kind)
    } else {
        resolve(models, &r.model_id, r.manual_target_id.as_deref())
    };
    let last_outcome = r.last_outcome.map(decode).transpose()?;
    let state = if active_probe.is_some() {
        Checking
    } else if bank.is_some() && resolved_target_id.is_none() {
        Unmatched
    } else if bank.is_some() && r.last_expected_target_id != resolved_target_id {
        Untested
    } else {
        match last_outcome {
            Some(FingerprintRunOutcome::Passed) => Matched,
            Some(FingerprintRunOutcome::Mismatch) => Mismatch,
            Some(FingerprintRunOutcome::Inconclusive) => Inconclusive,
            None => Untested,
        }
    };
    Ok(FingerprintDetail {
        model_id: r.model_id,
        target_mode: decode(r.target_mode)?,
        manual_target_id: r.manual_target_id,
        top_k: r.top_k.try_into()?,
        min_confidence: r.min_confidence,
        reasoning_effort: decode(r.reasoning_effort)?,
        revision: r.revision,
        status: FingerprintStatusProjection {
            state,
            automatic_target_id,
            automatic_match_kind,
            resolved_target_id,
            target_match_kind,
            active_probe,
            last_run_id: r.last_run_id,
            last_checked_at_unix_ms: r.last_checked_at_unix_ms,
            last_expected_target_id: r.last_expected_target_id,
            last_target_match_kind: r.last_target_match_kind.map(decode).transpose()?,
            last_outcome,
            last_inconclusive_reason: r.last_inconclusive_reason.map(decode).transpose()?,
            last_top1_model_id: r.last_top1_model_id,
            last_top1_confidence: r.last_top1_confidence,
            last_scores: serde_json::from_str(r.last_scores_json.as_deref().unwrap_or("[]"))?,
            last_samples: serde_json::from_str(r.last_samples_json.as_deref().unwrap_or("[]"))?,
            last_bank_version: r.last_bank_version,
            last_bank_sha256: r.last_bank_sha256,
        },
    })
}
impl Gateway {
    pub fn fingerprint_bank(&self) -> FingerprintBankSummary {
        self.fingerprints.banks.summary()
    }
    pub async fn refresh_fingerprint_bank(&self) -> Result<FingerprintBankSummary, Error> {
        if self.fingerprint_bank().read_only {
            return Err(Error::BankUnavailable);
        }
        use crate::outbound_proxy::{ResolvedOutboundProxy, update_proxy_mode};
        let settings = self.storage.settings();
        let selection = update_proxy_mode(settings).await?;
        let proxy = ResolvedOutboundProxy::resolve_from_store(
            &selection,
            settings,
            self.config.system_proxy_source,
        )
        .await?;
        self.fingerprints.banks.refresh(&proxy).await?;
        Ok(self.fingerprint_bank())
    }
    async fn fingerprint_row(&self, p: &str, m: &str) -> Result<FingerprintRow, Error> {
        if self.storage.providers().get(p).await?.is_none() {
            return Err(Error::ProviderNotFound);
        }
        if self.storage.provider_models().get(p, m).await?.is_none() {
            return Err(Error::ModelNotFound);
        }
        Ok(self
            .storage
            .fingerprints()
            .get(p, m)
            .await?
            .unwrap_or_else(|| fresh(p, m)))
    }
    fn detail(&self, row: FingerprintRow) -> anyhow::Result<FingerprintDetail> {
        let active = self
            .fingerprints
            .active
            .lock()
            .expect("flight lock")
            .get(&(row.provider_id.clone(), row.model_id.clone()))
            .cloned();
        project(
            row,
            self.fingerprints.banks.current.load().as_deref(),
            active,
        )
    }
    pub async fn fingerprint_statuses(
        &self,
        p: &str,
        ids: Vec<String>,
    ) -> anyhow::Result<HashMap<String, FingerprintStatusProjection>> {
        let mut rows = self
            .storage
            .fingerprints()
            .list(p)
            .await?
            .into_iter()
            .map(|r| (r.model_id.clone(), r))
            .collect::<HashMap<_, _>>();
        let bank = self.fingerprints.banks.current.load_full();
        let active = self
            .fingerprints
            .active
            .lock()
            .expect("flight lock")
            .clone();
        ids.into_iter()
            .map(|m| {
                let r = rows.remove(&m).unwrap_or_else(|| fresh(p, &m));
                let flight = active.get(&(p.into(), m.clone())).cloned();
                Ok((m, project(r, bank.as_deref(), flight)?.status))
            })
            .collect()
    }
    pub async fn list_fingerprints(
        &self,
        p: &str,
    ) -> Result<HashMap<String, FingerprintStatusProjection>, Error> {
        if self.storage.providers().get(p).await?.is_none() {
            return Err(Error::ProviderNotFound);
        }
        let ids = self
            .storage
            .provider_models()
            .list_for_provider(p)
            .await?
            .into_iter()
            .map(|m| m.model_id)
            .collect();
        Ok(self.fingerprint_statuses(p, ids).await?)
    }
    pub async fn fingerprint_detail(&self, p: &str, m: &str) -> Result<FingerprintDetail, Error> {
        Ok(self.detail(self.fingerprint_row(p, m).await?)?)
    }
    pub async fn update_fingerprint_target(
        &self,
        p: &str,
        input: FingerprintTargetUpdate,
    ) -> Result<FingerprintDetail, Error> {
        validate(input.top_k, input.min_confidence)?;
        let mut row = self.fingerprint_row(p, &input.model_id).await?;
        if input.revision.is_some_and(|v| v != row.revision) {
            return Err(Error::RevisionConflict);
        }
        row.manual_target_id = match input.target_mode {
            FingerprintTargetMode::Auto => None,
            FingerprintTargetMode::Manual => {
                let id = input.manual_target_id.ok_or(Error::InvalidTarget)?;
                if !self
                    .fingerprints
                    .banks
                    .current
                    .load()
                    .as_ref()
                    .is_some_and(|b| b.models.iter().any(|m| m.id == id))
                {
                    return Err(Error::InvalidTarget);
                }
                Some(id)
            }
        };
        row.target_mode = encode(input.target_mode)?;
        row.top_k = input.top_k.into();
        row.min_confidence = input.min_confidence;
        row.reasoning_effort = encode(input.reasoning_effort)?;
        row.updated_at_unix_ms = now();
        Ok(self.detail(
            self.storage
                .fingerprints()
                .save(row)
                .await?
                .ok_or(Error::RevisionConflict)?,
        )?)
    }
    async fn persist_result(&self, result: &FingerprintProbeOutcome) -> Result<(), Error> {
        let mut row = fresh(&result.provider_id, &result.model_id);
        row.last_run_id = Some(result.run_id.clone());
        row.last_checked_at_unix_ms = Some(result.finished_at_unix_ms);
        row.last_expected_target_id = result.expected_target_id.clone();
        row.last_target_match_kind = Some(encode(result.target_match_kind)?);
        row.last_outcome = Some(encode(result.outcome)?);
        row.last_inconclusive_reason = result.inconclusive_reason.map(encode).transpose()?;
        row.last_top1_model_id = result.scores.first().map(|s| s.model_id.clone());
        row.last_top1_confidence = result.scores.first().and_then(|s| s.probability);
        row.last_scores_json =
            Some(serde_json::to_string(&result.scores).map_err(anyhow::Error::from)?);
        row.last_samples_json =
            Some(serde_json::to_string(&result.samples).map_err(anyhow::Error::from)?);
        row.last_bank_version = result.bank_version.clone();
        row.last_bank_sha256 = result.bank_sha256.clone();
        row.updated_at_unix_ms = result.finished_at_unix_ms;
        self.storage.fingerprints().save_result(row).await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching() {
        use FingerprintMatchKind::*;
        let model = |id: &str| FingerprintBankModel {
            id: id.into(),
            family: String::new(),
            family_name: String::new(),
            display_name: id.into(),
        };
        let a = [model("m")];
        assert_eq!(resolve(&a, " M ", None).1, Exact);
        for id in [
            "ns/x/M-2025-01-02:free",
            "m@20250101",
            "m-20250101:thinking",
            "x/m:nitro",
            "m:extended",
        ] {
            assert_eq!(resolve(&a, id, None).1, Normalized);
        }
        assert_eq!(resolve(&a, "unknown", None).1, Unmatched);
        assert_eq!(resolve(&a, "m", Some("gone")).1, Unmatched);
        assert_eq!(
            resolve(&[model("m"), model("m-20250101")], "ns/m", None).1,
            Unmatched
        );
    }
}
