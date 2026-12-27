use super::AdminService;
use stravia_core::media_generation::{
    self, EligibleGenerationRoute, GenerationError, MediaGenerationConfig,
    MediaGenerationConfigView, MediaGenerationKind,
};

impl AdminService {
    pub async fn get_media_generation_config(
        &self,
    ) -> Result<MediaGenerationConfigView, GenerationError> {
        media_generation::config::admin_view(&self.gw).await
    }

    pub async fn update_media_generation_config(
        &self,
        config: MediaGenerationConfig,
    ) -> Result<MediaGenerationConfigView, GenerationError> {
        let _guard = self.gw.route_media_mutation.lock().await;
        media_generation::config::save(&self.gw, config).await
    }

    pub async fn compare_media_generation(
        &self,
        config: MediaGenerationConfig,
        revision: u64,
    ) -> Result<MediaGenerationConfigView, GenerationError> {
        let _guard = self.gw.route_media_mutation.lock().await;
        media_generation::config::compare_and_save(&self.gw, config, revision).await
    }

    pub async fn list_eligible_media_generation_routes(
        &self,
        kind: MediaGenerationKind,
    ) -> Result<Vec<EligibleGenerationRoute>, GenerationError> {
        media_generation::config::eligible_routes(&self.gw, kind).await
    }
}
