use std::sync::Arc;

use async_trait::async_trait;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use super::{Domain, Domains, RuntimeConfig};
use crate::db::models::{
    ApiKeyWithBindings, CreateApiKey, CreateProject, ProjectWithBindings, PutRoute, RouteConfig,
    UpdateApiKey, UpdateProject,
};
use crate::pricing::CustomCurrency;
use crate::storage::traits::{
    ApiKeyAccessRecord, ApiKeySpend, ApiKeyStore, AuthAccessStore, MoneyStore, NewProviderCostPlan,
    ProjectAccessRecord, ProjectStore, ProviderCostPlan, RouteStore, UserSpend, UserSpendChange,
};

const AUTH_DOMAIN: usize = Domain::Auth as usize;

fn token_cache_key(raw_key: &str) -> [u8; 32] {
    Sha256::digest(raw_key.as_bytes()).into()
}

#[async_trait]
impl AuthAccessStore for RuntimeConfig {
    async fn find_api_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        let Some(auth) = self.source.auth() else {
            return Ok(None);
        };
        let hash = token_cache_key(raw_key);
        let generation = {
            let state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN] && state.mutations[AUTH_DOMAIN] == 0 {
                if let Some(record) = state.values.auth_by_token_hash.get(&hash) {
                    return Ok(Some(record.clone()));
                }
                Some(state.generations[AUTH_DOMAIN])
            } else {
                None
            }
        };
        let loaded = auth.find_api_key(raw_key).await?;
        // Only cache existing keys (bounded by durable key count); never cache
        // arbitrary invalid tokens so random probes cannot grow cache memory.
        if let (Some(generation), Some(record)) = (generation, loaded.as_ref()) {
            let mut state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && state.generations[AUTH_DOMAIN] == generation
            {
                state.values.auth_by_token_hash.insert(hash, record.clone());
                state
                    .values
                    .auth_by_id
                    .insert(record.id.clone(), record.clone());
            }
        }
        Ok(loaded)
    }

    async fn find_api_key_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKeyAccessRecord>> {
        let Some(auth) = self.source.auth() else {
            return Ok(None);
        };
        let generation = {
            let state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN] && state.mutations[AUTH_DOMAIN] == 0 {
                if let Some(record) = state.values.auth_by_id.get(id) {
                    return Ok(Some(record.clone()));
                }
                Some(state.generations[AUTH_DOMAIN])
            } else {
                None
            }
        };
        let loaded = auth.find_api_key_by_id(id).await?;
        if let (Some(generation), Some(record)) = (generation, loaded.as_ref()) {
            let mut state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && state.generations[AUTH_DOMAIN] == generation
            {
                state
                    .values
                    .auth_by_id
                    .insert(record.id.clone(), record.clone());
            }
        }
        Ok(loaded)
    }

    async fn find_project_by_id(&self, id: &str) -> anyhow::Result<Option<ProjectAccessRecord>> {
        let Some(auth) = self.source.auth() else {
            return Ok(None);
        };
        let generation = {
            let state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN] && state.mutations[AUTH_DOMAIN] == 0 {
                if let Some(record) = state.values.projects_by_id.get(id) {
                    return Ok(Some(record.clone()));
                }
                Some(state.generations[AUTH_DOMAIN])
            } else {
                None
            }
        };
        let loaded = auth.find_project_by_id(id).await?;
        if let (Some(generation), Some(record)) = (generation, loaded.as_ref()) {
            let mut state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && state.generations[AUTH_DOMAIN] == generation
            {
                state
                    .values
                    .projects_by_id
                    .insert(record.id.clone(), record.clone());
            }
        }
        Ok(loaded)
    }

    async fn project_model_ids(&self, project_id: &str) -> anyhow::Result<Vec<String>> {
        self.source
            .auth()
            .ok_or_else(|| anyhow::anyhow!("authorization is unavailable"))?
            .project_model_ids(project_id)
            .await
    }

    async fn model_access_allowed(&self, api_key_id: &str, model_id: &str) -> anyhow::Result<bool> {
        let Some(auth) = self.source.auth() else {
            return Ok(false);
        };
        let generation = {
            let state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN] && state.mutations[AUTH_DOMAIN] == 0 {
                if let Some(record) = state.values.auth_by_id.get(api_key_id)
                    && let Some(project) = state.values.projects_by_id.get(&record.project_id)
                {
                    if project.allow_all_models {
                        return Ok(true);
                    }
                    if let Some(bound) = state.values.bound_models.get(&project.id) {
                        return Ok(bound.iter().any(|id| id == model_id));
                    }
                }
                Some(state.generations[AUTH_DOMAIN])
            } else {
                None
            }
        };
        let Some(generation) = generation else {
            return auth.model_access_allowed(api_key_id, model_id).await;
        };
        let Some(record) = self.find_api_key_by_id(api_key_id).await? else {
            return Ok(false);
        };
        let Some(project) = self.find_project_by_id(&record.project_id).await? else {
            return Ok(false);
        };
        let (allowed, bound) = if project.allow_all_models {
            (true, None)
        } else {
            let bound = auth.list_bound_model_ids(&record.id).await?;
            (bound.iter().any(|id| id == model_id), Some(bound))
        };
        let unchanged = {
            let mut state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && state.generations[AUTH_DOMAIN] == generation
            {
                if let Some(bound) = bound {
                    state
                        .values
                        .bound_models
                        .insert(project.id, Arc::new(bound));
                }
                true
            } else {
                false
            }
        };
        if !unchanged {
            // Key rebinding or project policy changes can race with these
            // separate reads, including allow-all grants; use the atomic check.
            return auth.model_access_allowed(api_key_id, model_id).await;
        }
        Ok(allowed)
    }

    async fn list_bound_model_ids(&self, api_key_id: &str) -> anyhow::Result<Vec<String>> {
        let Some(auth) = self.source.auth() else {
            return Ok(Vec::new());
        };
        let cache_entry = {
            let state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && let Some(record) = state.values.auth_by_id.get(api_key_id)
            {
                if let Some(bound) = state.values.bound_models.get(&record.project_id) {
                    return Ok((**bound).clone());
                }
                Some((state.generations[AUTH_DOMAIN], record.project_id.clone()))
            } else {
                None
            }
        };
        let bound = auth.list_bound_model_ids(api_key_id).await?;
        if let Some((generation, project_id)) = cache_entry {
            let mut state = self.projection.0.lock();
            if state.trusted[AUTH_DOMAIN]
                && state.mutations[AUTH_DOMAIN] == 0
                && state.generations[AUTH_DOMAIN] == generation
            {
                state
                    .values
                    .bound_models
                    .insert(project_id, Arc::new(bound.clone()));
            }
        }
        Ok(bound)
    }
}

#[async_trait]
impl ProjectStore for RuntimeConfig {
    async fn list(&self) -> anyhow::Result<Vec<ProjectWithBindings>> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        store.list().await
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ProjectWithBindings>> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        store.get(id).await
    }

    async fn get_default(&self) -> anyhow::Result<Option<ProjectWithBindings>> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        store.get_default().await
    }

    async fn create(&self, input: CreateProject) -> anyhow::Result<ProjectWithBindings> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.create(input).await;
        mutation.finish();
        result
    }

    async fn update(&self, id: &str, input: UpdateProject) -> anyhow::Result<ProjectWithBindings> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.update(id, input).await;
        mutation.finish();
        result
    }

    async fn update_feature_overrides(
        &self,
        id: &str,
        feature_overrides: serde_json::Value,
    ) -> anyhow::Result<ProjectWithBindings> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.update_feature_overrides(id, feature_overrides).await;
        mutation.finish();
        result
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.delete(id).await;
        mutation.finish();
        result
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        store.exists_by_name(name, exclude_id).await
    }

    async fn list_api_key_ids_and_names(
        &self,
        project_id: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let Some(store) = self.source.projects() else {
            anyhow::bail!("project store is unavailable");
        };
        store.list_api_key_ids_and_names(project_id).await
    }
}

#[async_trait]
impl ApiKeyStore for RuntimeConfig {
    async fn user_rpm_limit(&self, user_id: &str) -> anyhow::Result<Option<i32>> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        store.user_rpm_limit(user_id).await
    }

    async fn set_user_rpm_limit(
        &self,
        user_id: &str,
        limit: Option<i32>,
        expected: Option<i32>,
    ) -> anyhow::Result<()> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.set_user_rpm_limit(user_id, limit, expected).await;
        mutation.finish();
        result
    }

    async fn query_keys(
        &self,
        project_id: Option<&str>,
        search: &str,
        limit: Option<u32>,
        offset: u32,
    ) -> anyhow::Result<(Vec<ApiKeyWithBindings>, i64)> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        store.query_keys(project_id, search, limit, offset).await
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<ApiKeyWithBindings>> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        store.get(id).await
    }

    async fn create(
        &self,
        owner_user_id: Option<&str>,
        input: CreateApiKey,
    ) -> anyhow::Result<ApiKeyWithBindings> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.create(owner_user_id, input).await;
        mutation.finish();
        result
    }

    async fn update(&self, id: &str, input: UpdateApiKey) -> anyhow::Result<ApiKeyWithBindings> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.update(id, input).await;
        mutation.finish();
        result
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = store.delete(id).await;
        mutation.finish();
        result
    }

    async fn exists_by_name(
        &self,
        project_id: &str,
        name: &str,
        exclude_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        store.exists_by_name(project_id, name, exclude_id).await
    }

    async fn exists_by_key(&self, key: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let Some(store) = self.source.api_keys() else {
            anyhow::bail!("API key store is unavailable");
        };
        store.exists_by_key(key, exclude_id).await
    }
}

#[async_trait]
impl RouteStore for RuntimeConfig {
    async fn list(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.source.routes().list().await
    }

    async fn list_active(&self) -> anyhow::Result<Vec<RouteConfig>> {
        self.source.routes().list_active().await
    }

    async fn get(&self, route_id: &str) -> anyhow::Result<Option<RouteConfig>> {
        self.source.routes().get(route_id).await
    }

    async fn text_space_id(&self, route_key: &str) -> anyhow::Result<Option<String>> {
        self.source.routes().text_space_id(route_key).await
    }

    async fn put(&self, route: PutRoute) -> anyhow::Result<RouteConfig> {
        self.source.routes().put(route).await
    }

    async fn put_batch(
        &self,
        routes: Vec<PutRoute>,
        changes: crate::storage::traits::BindingChanges,
    ) -> anyhow::Result<()> {
        let mut domains = Domains::SETTINGS;
        if changes.connection.is_some() {
            domains = domains.union(Domains::PROVIDERS);
        }
        if !changes.models.is_empty() {
            domains = domains.union(Domains::MODELS);
        }
        let mutation = self.projection.begin_domains(domains);
        let result = self.source.routes().put_batch(routes, changes).await;
        mutation.finish();
        result
    }
    async fn delete(&self, route_id: &str) -> anyhow::Result<()> {
        // Deleting a route cascades into `project_models`; clear cached
        // project bindings atomically with the delete.
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = self.source.routes().delete(route_id).await;
        mutation.finish();
        result
    }
}

#[async_trait]
impl MoneyStore for RuntimeConfig {
    async fn custom_currency(&self) -> anyhow::Result<Option<CustomCurrency>> {
        self.source.money().custom_currency().await
    }

    async fn save_custom_currency(
        &self,
        symbol: &str,
        usd_rate: Decimal,
        expected: Option<&CustomCurrency>,
    ) -> anyhow::Result<CustomCurrency> {
        // Initial currency configuration converts key and project spend limits
        // in the same transaction; invalidate their cached access records.
        let mutation = self.projection.begin_domains(Domains::AUTH);
        let result = self
            .source
            .money()
            .save_custom_currency(symbol, usd_rate, expected)
            .await;
        mutation.finish();
        result
    }

    async fn provider_cost_plans(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Vec<ProviderCostPlan>> {
        self.source.money().provider_cost_plans(provider_id).await
    }

    async fn all_provider_cost_plans(&self) -> anyhow::Result<Vec<ProviderCostPlan>> {
        self.source.money().all_provider_cost_plans().await
    }

    async fn append_provider_cost_plan(
        &self,
        provider_id: &str,
        input: NewProviderCostPlan,
    ) -> anyhow::Result<ProviderCostPlan> {
        let mutation = self
            .projection
            .begin_provider(Domains::PROVIDERS, provider_id);
        let result = self
            .source
            .money()
            .append_provider_cost_plan(provider_id, input)
            .await;
        mutation.finish();
        result
    }

    async fn user_spend(&self, user_id: &str) -> anyhow::Result<UserSpend> {
        self.source.money().user_spend(user_id).await
    }

    async fn change_user_spend(
        &self,
        user_id: &str,
        change: UserSpendChange,
        expected: &UserSpend,
    ) -> anyhow::Result<UserSpend> {
        self.source
            .money()
            .change_user_spend(user_id, change, expected)
            .await
    }

    async fn api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        self.source.money().api_key_spend(api_key_id).await
    }

    async fn reset_api_key_spend(&self, api_key_id: &str) -> anyhow::Result<ApiKeySpend> {
        self.source.money().reset_api_key_spend(api_key_id).await
    }

    async fn project_spend(
        &self,
        project_id: &str,
    ) -> anyhow::Result<crate::storage::traits::ProjectSpend> {
        self.source.money().project_spend(project_id).await
    }

    async fn reset_project_spend(
        &self,
        project_id: &str,
    ) -> anyhow::Result<crate::storage::traits::ProjectSpend> {
        self.source.money().reset_project_spend(project_id).await
    }
}
