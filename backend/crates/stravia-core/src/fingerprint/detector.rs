//! 唯一的 SDK 接缝。只给 SDK 一个绝对本地路径，网络与缓存均由宿主管理。
use super::*;
use lmfpd::{Decision, Detector, LoadOptions, Output};
use std::path::Path;

pub(super) struct OfflineDetector(Detector);
impl OfflineDetector {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let source = path
            .canonicalize()?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid bank path"))?;
        anyhow::ensure!(Path::new(&source).is_absolute());
        Ok(Self(Detector::load(&LoadOptions {
            sources: vec![source],
            cache: Default::default(),
            ttl: 0.0,
        })?))
    }
    pub fn version(&self) -> &str {
        self.0.built_at()
    }
    pub fn analyze(
        &self,
        answers: Vec<Answer>,
        result: &mut FingerprintProbeOutcome,
        input: &FingerprintProbeRequest,
        base: &str,
    ) -> anyhow::Result<()> {
        let outputs = answers
            .into_iter()
            .map(|(text, expected_count)| Output {
                text,
                expected_count,
            })
            .collect::<Vec<_>>();
        let analysis = self.0.analyze(&outputs, true)?;
        anyhow::ensure!(
            analysis.model_version.base_sha256 == base,
            "detector base mismatch"
        );
        for (sample, diagnostic) in result.samples.iter_mut().zip(&analysis.diagnostics) {
            sample.valid = diagnostic.accepted;
        }
        let scores = analysis
            .results
            .into_iter()
            .take(5)
            .map(|r| FingerprintScore {
                model_id: r.model,
                score: r.score,
                probability: r.probability,
            })
            .collect::<Vec<_>>();
        let verdict = decide(
            analysis.decision,
            analysis.used_outputs,
            &scores,
            result.expected_target_id.as_deref().unwrap_or_default(),
            input.top_k,
            input.min_confidence,
        );
        result.scores = scores;
        result.outcome = verdict.unwrap_or(FingerprintRunOutcome::Inconclusive);
        result.inconclusive_reason = verdict.err();
        Ok(())
    }
}
pub(super) type Answer = (String, u64);
pub(super) fn challenges() -> anyhow::Result<Vec<Answer>> {
    Ok(lmfpd::generate_challenges(3)?
        .into_iter()
        .map(|c| (c.prompt, c.expected_count))
        .collect())
}
fn decide(
    decision: Decision,
    used: usize,
    scores: &[FingerprintScore],
    target: &str,
    k: u8,
    min: f64,
) -> Result<FingerprintRunOutcome, FingerprintInconclusiveReason> {
    use FingerprintInconclusiveReason::*;
    use FingerprintRunOutcome::*;
    if used != 3 {
        return Err(Unscorable);
    }
    match decision {
        Decision::NotModel => Ok(Mismatch),
        Decision::Scored if !scores.is_empty() => {
            if min > 0.0 && scores.iter().any(|s| s.probability.is_none()) {
                return Err(Uncalibrated);
            }
            if scores.iter().any(|s| {
                !s.score.is_finite() || s.probability.is_some_and(|p| !(0.0..=1.0).contains(&p))
            }) {
                return Err(Unscorable);
            }
            Ok(
                if scores.iter().take(k.into()).any(|s| {
                    s.model_id == target && (min == 0.0 || s.probability.is_some_and(|p| p >= min))
                }) {
                    Passed
                } else {
                    Mismatch
                },
            )
        }
        _ => Err(Unscorable),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_verdict() {
        use FingerprintRunOutcome::*;
        let score = |id: &str, p| FingerprintScore {
            model_id: id.into(),
            score: 3.,
            probability: p,
        };
        let s = [score("a", Some(0.7)), score("b", Some(0.3))];
        assert_eq!(decide(Decision::Scored, 3, &s, "b", 2, 0.3), Ok(Passed));
        assert_eq!(decide(Decision::Scored, 3, &s, "b", 1, 0.), Ok(Mismatch));
        assert_eq!(decide(Decision::Scored, 3, &s, "b", 2, 0.4), Ok(Mismatch));
        assert_eq!(
            decide(Decision::Scored, 3, &[score("a", None)], "b", 1, 0.1),
            Err(FingerprintInconclusiveReason::Uncalibrated)
        );
        assert_eq!(decide(Decision::NotModel, 3, &[], "b", 1, 0.), Ok(Mismatch));
        assert!(decide(Decision::NotModel, 2, &[], "b", 1, 0.).is_err());
        assert!(decide(Decision::Unscorable, 3, &[], "b", 1, 0.).is_err());
        assert_eq!(challenges().unwrap().len(), 3);
    }
}
