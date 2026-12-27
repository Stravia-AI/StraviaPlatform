use super::AdminService;
use stravia_core::platform_llm::{
    self, ConversationTitleInput, ConversationTitleResult, GenerateProviderConfigGroupInput,
    GenerateProviderConfigGroupResult, PlatformLlmConfigView, PlatformLlmError,
    UpdatePlatformLlmConfig,
};

impl AdminService {
    pub async fn get_platform_llm_config(&self) -> Result<PlatformLlmConfigView, PlatformLlmError> {
        platform_llm::config::admin_view(&self.gw).await
    }

    pub async fn update_platform_llm_config(
        &self,
        update: UpdatePlatformLlmConfig,
    ) -> Result<PlatformLlmConfigView, PlatformLlmError> {
        let _guard = self.gw.route_media_mutation.lock().await;
        platform_llm::config::save(&self.gw, update).await
    }

    pub async fn compare_platform_llm(
        &self,
        update: UpdatePlatformLlmConfig,
        revision: u64,
    ) -> Result<PlatformLlmConfigView, PlatformLlmError> {
        let _guard = self.gw.route_media_mutation.lock().await;
        platform_llm::config::compare_and_save(&self.gw, update, revision).await
    }

    pub async fn generate_conversation_title(
        &self,
        input: ConversationTitleInput,
    ) -> Result<ConversationTitleResult, PlatformLlmError> {
        platform_llm::service::generate_conversation_title(&self.gw, input).await
    }

    pub async fn generate_provider_config_group(
        &self,
        input: GenerateProviderConfigGroupInput,
    ) -> Result<GenerateProviderConfigGroupResult, PlatformLlmError> {
        platform_llm::service::generate_provider_config_group(&self.gw, input).await
    }
}
