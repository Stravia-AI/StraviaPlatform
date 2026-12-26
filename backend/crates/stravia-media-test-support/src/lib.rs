//! 为媒体测试提供统一的取消令牌与时间预算，走生产预处理路径。

use std::time::{Duration, Instant};

use stravia_media::preprocessor::{
    ImageNormalizeOptions, MediaInputPreprocessor, MediaPreprocessError, NormalizedImage,
    PreparedMedia, normalize_image_with_options_until,
};
use stravia_runtime_contract::artifact::ArtifactId;
use stravia_runtime_contract::{CancellationToken, Principal};

const TEST_BUDGET: Duration = Duration::from_secs(24 * 60 * 60);

pub fn normalize_image(
    source: &[u8],
    declared_mime: &str,
) -> Result<NormalizedImage, MediaPreprocessError> {
    normalize_image_with_options_until(
        source,
        declared_mime,
        ImageNormalizeOptions::default(),
        &CancellationToken::new(),
        Instant::now() + TEST_BUDGET,
    )
}

pub trait MediaPreprocessorExt {
    fn preprocess(
        &self,
        principal: &Principal,
        source_ids: &[ArtifactId],
    ) -> impl Future<Output = Result<Vec<PreparedMedia>, MediaPreprocessError>>;
}

impl MediaPreprocessorExt for MediaInputPreprocessor {
    async fn preprocess(
        &self,
        principal: &Principal,
        source_ids: &[ArtifactId],
    ) -> Result<Vec<PreparedMedia>, MediaPreprocessError> {
        self.preprocess_until(
            principal,
            source_ids,
            &CancellationToken::new(),
            Instant::now() + TEST_BUDGET,
        )
        .await
    }
}
