use super::AdminService;
use std::sync::Arc;
use stravia_web_search::{
    WebSearchConfig,
    admin::{ExternalSearchRoute, SearchAdmin, WebSearchConfigError},
};

impl AdminService {
    pub(crate) fn search_admin(&self) -> SearchAdmin {
        SearchAdmin::new(Arc::new(stravia_core::web_search::host::SearchHost(
            self.gw.clone(),
        )))
    }

    pub async fn get_web_search_config(&self) -> Result<WebSearchConfig, WebSearchConfigError> {
        self.search_admin().get_web_search_config().await
    }

    pub async fn list_external_search_routes(
        &self,
    ) -> Result<Vec<ExternalSearchRoute>, WebSearchConfigError> {
        self.search_admin().list_external_search_routes().await
    }

    pub async fn update_web_search_config(
        &self,
        config: WebSearchConfig,
    ) -> Result<WebSearchConfig, WebSearchConfigError> {
        self.search_admin().update_web_search_config(config).await
    }
}
