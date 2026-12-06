use crate::db::models::RouteConfig;
use crate::storage::RouteStore;

pub struct RouteCache {
    pub models: Vec<RouteConfig>,
}

impl RouteCache {
    pub async fn load(store: &dyn RouteStore) -> anyhow::Result<Self> {
        let mut models = store.list_active().await?;
        for model in &mut models {
            model.refresh_supported_thinking_levels();
        }
        Ok(Self { models })
    }

    pub async fn reload(&mut self, store: &dyn RouteStore) -> anyhow::Result<()> {
        *self = Self::load(store).await?;
        Ok(())
    }
}

pub fn match_model<'a>(models: &'a [RouteConfig], model: &str) -> Option<&'a RouteConfig> {
    models.iter().find(|m| m.model_id == model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, model_id: &str) -> RouteConfig {
        RouteConfig {
            purpose: Some(crate::db::models::RoutePurpose::Inference),
            image_generation_bound: false,
            speech_generation_bound: false,
            web_search_bound: false,
            id: id.into(),
            model_id: model_id.into(),
            display_name: None,
            balance: "traffic_equalization".into(),
            is_enabled: true,
            created_at: String::new(),
            supported_thinking_levels: Vec::new(),
            context_window: None,
            supports_image_input: false,
            supports_remote_compaction: false,
            targets: Vec::new(),
            default_thinking_level: None,
            billing: None,
        }
    }

    #[test]
    fn resolve_matches_model_id_before_falling_back_to_route_id() {
        let cache = RouteCache {
            models: vec![route("route-a", "logical-a"), route("route-b", "route-a")],
        };

        assert_eq!(
            cache.resolve("logical-a").map(|route| route.id.as_str()),
            Some("route-a")
        );
        assert_eq!(
            cache.resolve("route-b").map(|route| route.id.as_str()),
            Some("route-b")
        );
        // A model_id hit wins over another Route's id.
        assert_eq!(
            cache.resolve("route-a").map(|route| route.id.as_str()),
            Some("route-b")
        );
        assert!(cache.resolve("missing").is_none());
    }
}
