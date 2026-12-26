use std::collections::HashMap;

use crate::db::models::RouteConfig;
use crate::storage::RouteStore;

pub struct RouteCache {
    models: Vec<RouteConfig>,
    model_id_index: HashMap<String, usize>,
    route_id_index: HashMap<String, usize>,
}

impl RouteCache {
    pub fn from_models(models: Vec<RouteConfig>) -> Self {
        let mut model_id_index = HashMap::with_capacity(models.len());
        let mut route_id_index = HashMap::with_capacity(models.len());
        for (index, route) in models.iter().enumerate() {
            // 与原 `Vec::iter().find(...)` 语义完全一致：重复键保留首次出现的路由索引。
            model_id_index
                .entry(route.model_id.as_str().to_owned())
                .or_insert(index);
            route_id_index
                .entry(route.id.as_str().to_owned())
                .or_insert(index);
        }
        Self {
            models,
            model_id_index,
            route_id_index,
        }
    }

    /// 以只读切片返回全部已加载路由，确保内部 O(1) 哈希索引与 `models` 严格同步。
    pub fn models(&self) -> &[RouteConfig] {
        &self.models
    }

    pub async fn load(store: &dyn RouteStore) -> anyhow::Result<Self> {
        let mut models = store.list_active().await?;
        for model in &mut models {
            model.refresh_supported_thinking_levels();
        }
        Ok(Self::from_models(models))
    }

    pub async fn reload(&mut self, store: &dyn RouteStore) -> anyhow::Result<()> {
        *self = Self::load(store).await?;
        Ok(())
    }

    pub(crate) fn match_model_indexed(&self, model: &str) -> Option<&RouteConfig> {
        self.model_id_index
            .get(model)
            .map(|&index| &self.models[index])
    }

    pub fn get_by_id(&self, route_id: &str) -> Option<&RouteConfig> {
        self.route_id_index
            .get(route_id)
            .map(|&index| &self.models[index])
    }
}

#[cfg(test)]
fn match_model<'a>(models: &'a [RouteConfig], model: &str) -> Option<&'a RouteConfig> {
    models.iter().find(|m| m.model_id == model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, model_id: &str) -> RouteConfig {
        RouteConfig {
            purpose: Some(crate::db::models::RoutePurpose::Inference),
            web_search_bound: false,
            id: id.into(),
            model_id: model_id.into(),
            display_name: None,
            balance: "traffic_equalization".into(),
            is_enabled: true,
            created_at: String::new(),
            supported_thinking_levels: Vec::new(),
            max_output_tokens: None,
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
        let cache = RouteCache::from_models(vec![
            route("route-a", "logical-a"),
            route("route-b", "route-a"),
        ]);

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

    #[test]
    fn indexed_lookup_preserves_case_sensitivity_first_match_and_large_table_parity() {
        let mut models = vec![
            route("route-first", "dup-model"),
            route("route-second", "dup-model"),
            route("dup-id", "model-1"),
            route("dup-id", "model-2"),
            route("route-case", "Exact/Case"),
        ];
        for i in 0..256 {
            models.push(route(&format!("rt-{i}"), &format!("model-{i}")));
        }
        let cache = RouteCache::from_models(models);

        // 大小写严格区分。
        assert_eq!(
            cache.match_model("Exact/Case").map(|r| r.id.as_str()),
            Some("route-case")
        );
        assert!(cache.match_model("exact/case").is_none());
        assert!(cache.resolve("exact/case").is_none());

        // 重复 model_id / route_id 均保留首个条目，与线性扫描完全等价。
        assert_eq!(
            cache.match_model("dup-model").map(|r| r.id.as_str()),
            Some("route-first")
        );
        assert_eq!(
            cache.get_by_id("dup-id").map(|r| r.model_id.as_str()),
            Some("model-1")
        );
        // 空字符串与不存在键均在 O(1) 内准确未命中。
        assert!(cache.match_model("").is_none());
        assert!(cache.get_by_id("").is_none());
        assert!(cache.resolve("").is_none());
        assert!(cache.match_model("rt-42").is_none());
        assert_eq!(cache.resolve("rt-42").map(|r| r.id.as_str()), Some("rt-42"));

        // 空缓存查询均返回 None。
        let empty = RouteCache::from_models(Vec::new());
        assert!(empty.models().is_empty());
        assert!(empty.match_model("model-0").is_none());
        assert!(empty.get_by_id("rt-0").is_none());
        assert!(empty.resolve("model-0").is_none());

        // 大路由表与线性参考结果逐条一致。
        for key in [
            "",
            "model-0",
            "model-127",
            "model-255",
            "rt-42",
            "rt-255",
            "dup-model",
            "dup-id",
            "absent",
        ] {
            let linear_match = match_model(cache.models(), key).map(|r| r.id.as_str());
            assert_eq!(cache.match_model(key).map(|r| r.id.as_str()), linear_match);
            let linear_resolve = match_model(cache.models(), key)
                .or_else(|| cache.models().iter().find(|r| r.id == key))
                .map(|r| r.id.as_str());
            assert_eq!(cache.resolve(key).map(|r| r.id.as_str()), linear_resolve);
        }
    }
}
