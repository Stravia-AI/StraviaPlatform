//! 常驻配置投影；集中处理预加载、负查询、写入代际与取消后的权威读取。
//! SQL 仍拥有事实和事务，OAuth、历史与执行状态不进入本投影；单实例 SQLite
//! 下的 API Key 认证投影仅以令牌 SHA-256 摘要索引并在所有变更入口同步失效。

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

use parking_lot::Mutex;

use crate::{
    db::models::Provider,
    plugin::PluginStore,
    storage::{DynStorage, traits::*},
};

mod auth;
#[cfg(test)]
mod concurrency_tests;
mod models;
mod providers;
mod settings;
#[cfg(test)]
mod tests;

pub use models::ModelIndex;

pub(crate) struct RuntimeConfig {
    source: DynStorage,
    projection: Arc<Projection>,
    plugins: PluginStore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Domain {
    Providers = 0,
    Models = 1,
    Settings = 2,
    InvalidProviders = 3,
    SuspendedProviders = 4,
    AccountHeldProviders = 5,
    Auth = 6,
}

const DOMAIN_COUNT: usize = 7;

const ALL_DOMAINS: [Domain; DOMAIN_COUNT] = [
    Domain::Providers,
    Domain::Models,
    Domain::Settings,
    Domain::InvalidProviders,
    Domain::SuspendedProviders,
    Domain::AccountHeldProviders,
    Domain::Auth,
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Domains(u8);

impl Domains {
    pub(crate) const PROVIDERS: Self = Self(1 << Domain::Providers as u8);
    pub(crate) const MODELS: Self = Self(1 << Domain::Models as u8);
    pub(crate) const SETTINGS: Self = Self(1 << Domain::Settings as u8);
    pub(crate) const INVALID_PROVIDERS: Self = Self(1 << Domain::InvalidProviders as u8);
    pub(crate) const SUSPENDED_PROVIDERS: Self = Self(1 << Domain::SuspendedProviders as u8);
    pub(crate) const ACCOUNT_HELD_PROVIDERS: Self = Self(1 << Domain::AccountHeldProviders as u8);
    pub(crate) const AUTH: Self = Self(1 << Domain::Auth as u8);
    pub(crate) const ALL: Self = Self((1 << DOMAIN_COUNT) - 1);

    pub(crate) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(super) const fn contains(self, domain: Domain) -> bool {
        (self.0 & (1 << domain as u8)) != 0
    }
}

#[derive(Default)]
struct Values {
    providers: HashMap<String, Option<Provider>>,
    models: HashMap<String, Arc<ModelIndex>>,
    model_counts: Option<HashMap<String, crate::provider_models::ProviderModelCounts>>,
    available_model_ids: Option<HashMap<String, HashSet<String>>>,
    model_allowance_suspensions: Option<Arc<HashMap<String, HashMap<String, i64>>>>,
    settings: HashMap<String, Option<String>>,
    invalid_providers: Option<HashSet<String>>,
    suspended_providers: Option<HashSet<String>>,
    account_held_providers: Option<HashSet<String>>,
    auth_by_token_hash: HashMap<[u8; 32], ApiKeyAccessRecord>,
    auth_by_id: HashMap<String, ApiKeyAccessRecord>,
    projects_by_id: HashMap<String, ProjectAccessRecord>,
    bound_models: HashMap<String, Arc<Vec<String>>>,
}

impl Values {
    fn clear(&mut self, domains: Domains, provider_scope: Option<&str>) {
        if domains.contains(Domain::Providers) {
            match provider_scope {
                Some(id) => {
                    self.providers.remove(id);
                }
                None => self.providers.clear(),
            }
        }
        if domains.contains(Domain::Models) {
            self.model_counts = None;
            self.available_model_ids = None;
            self.model_allowance_suspensions = None;
            match provider_scope {
                Some(id) => {
                    self.models.remove(id);
                }
                None => self.models.clear(),
            }
        }
        if domains.contains(Domain::Settings) {
            self.settings.clear();
        }
        if domains.contains(Domain::InvalidProviders) {
            self.invalid_providers = None;
        }
        if domains.contains(Domain::SuspendedProviders) {
            self.suspended_providers = None;
        }
        if domains.contains(Domain::AccountHeldProviders) {
            self.account_held_providers = None;
        }
        if domains.contains(Domain::Auth) {
            self.auth_by_token_hash.clear();
            self.auth_by_id.clear();
            self.projects_by_id.clear();
            self.bound_models.clear();
        }
    }
}

struct State {
    generations: [u64; DOMAIN_COUNT],
    mutations: [usize; DOMAIN_COUNT],
    trusted: [bool; DOMAIN_COUNT],
    values: Values,
}

pub(crate) struct Projection(Mutex<State>);

pub(crate) struct Mutation<'a> {
    projection: &'a Projection,
    domains: Domains,
    provider_scope: Option<String>,
    finished: bool,
}

impl Projection {
    pub(crate) fn begin(&self) -> Mutation<'_> {
        self.begin_scoped(Domains::ALL, None)
    }

    pub(super) fn begin_domains(&self, domains: Domains) -> Mutation<'_> {
        self.begin_scoped(domains, None)
    }

    pub(super) fn begin_provider(&self, domains: Domains, provider_id: &str) -> Mutation<'_> {
        self.begin_scoped(domains, Some(provider_id.to_owned()))
    }

    fn begin_scoped(&self, domains: Domains, provider_scope: Option<String>) -> Mutation<'_> {
        let mut state = self.0.lock();
        for domain in ALL_DOMAINS {
            if domains.contains(domain) {
                let idx = domain as usize;
                state.generations[idx] = state.generations[idx].wrapping_add(1);
                state.mutations[idx] += 1;
            }
        }
        state.values.clear(domains, provider_scope.as_deref());
        Mutation {
            projection: self,
            domains,
            provider_scope,
            finished: false,
        }
    }
}

impl Mutation<'_> {
    pub(crate) fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        let mut state = self.projection.0.lock();
        let mut untrusted_newly = false;
        for domain in ALL_DOMAINS {
            if self.domains.contains(domain) {
                let idx = domain as usize;
                state.generations[idx] = state.generations[idx].wrapping_add(1);
                state.mutations[idx] -= 1;
                if !self.finished && state.trusted[idx] {
                    state.trusted[idx] = false;
                    untrusted_newly = true;
                }
            }
        }
        state
            .values
            .clear(self.domains, self.provider_scope.as_deref());
        if untrusted_newly {
            // 取消可能发生在数据库已收到 COMMIT、调用方尚未收到结果之间。
            // 此后受影响域仅委托权威存储，不能让一次较早完成的读取重新固化旧值。
            tracing::warn!(
                "Runtime configuration mutation interrupted; using authoritative storage until restart"
            );
        }
    }
}

impl RuntimeConfig {
    /// 装载当前实例的小型执行配置；返回同一个存储 Interface，调用者不管理缓存。
    pub(crate) async fn attach(source: DynStorage) -> anyhow::Result<DynStorage> {
        let providers = source.providers().list().await?;
        let mut values = Values::default();
        for provider in providers {
            let models = source
                .provider_models()
                .list_for_provider(&provider.id)
                .await?;
            values
                .models
                .insert(provider.id.clone(), Arc::new(ModelIndex::new(models)));
            values.providers.insert(provider.id.clone(), Some(provider));
        }
        values.model_allowance_suspensions =
            Some(source.providers().model_allowance_suspensions().await?);
        values.invalid_providers =
            Some(source.providers().credential_invalid_provider_ids().await?);
        values.suspended_providers = Some(
            source
                .providers()
                .allowance_suspended_provider_ids()
                .await?,
        );
        values.settings.insert(
            crate::outbound_proxy::SETTINGS_KEY.to_owned(),
            source
                .settings()
                .get(crate::outbound_proxy::SETTINGS_KEY)
                .await?,
        );
        let projection = Arc::new(Projection(Mutex::new(State {
            generations: [0; DOMAIN_COUNT],
            mutations: [0; DOMAIN_COUNT],
            trusted: [true; DOMAIN_COUNT],
            values,
        })));
        let plugins = source
            .vendor_plugins()
            .with_config_projection(projection.clone());
        Ok(Arc::new(Self {
            source,
            projection,
            plugins,
        }))
    }

    async fn read<T: Clone, F: Future<Output = anyhow::Result<T>>>(
        &self,
        domain: Domain,
        select: impl FnOnce(&Values) -> Option<T>,
        install: impl FnOnce(&mut Values, T),
        load: impl FnOnce() -> F,
    ) -> anyhow::Result<T> {
        let idx = domain as usize;
        let generation = {
            let state = self.projection.0.lock();
            if state.trusted[idx] && state.mutations[idx] == 0 {
                if let Some(value) = select(&state.values) {
                    return Ok(value);
                }
                Some(state.generations[idx])
            } else {
                None
            }
        };
        let value = load().await?;
        if let Some(generation) = generation {
            let mut state = self.projection.0.lock();
            if state.trusted[idx]
                && state.mutations[idx] == 0
                && state.generations[idx] == generation
            {
                install(&mut state.values, value.clone());
            }
        }
        Ok(value)
    }
}

impl stravia_worker::WorkerStorage for RuntimeConfig {
    fn settings(&self) -> &dyn SettingsStore {
        self
    }
    fn workers(&self) -> &dyn crate::storage::WorkerStore {
        self.source.workers()
    }
}

impl Storage for RuntimeConfig {
    fn prompt_admissions(&self) -> Arc<dyn crate::storage::PromptAdmissionStore> {
        self.source.prompt_admissions()
    }
    fn vendor_plugins(&self) -> &PluginStore {
        &self.plugins
    }
    fn providers(&self) -> &dyn ProviderStore {
        self
    }
    fn web_providers(&self) -> Option<&dyn WebProviderStore> {
        self.source.web_providers()
    }
    fn routes(&self) -> &dyn RouteStore {
        self
    }
    fn fingerprints(&self) -> &dyn crate::storage::FingerprintStore {
        self.source.fingerprints()
    }
    fn provider_models(&self) -> &dyn ProviderModelStore {
        self
    }
    fn audio_transcript_derivatives(&self) -> &dyn crate::storage::AudioTranscriptDerivativeStore {
        self.source.audio_transcript_derivatives()
    }
    fn money(&self) -> &dyn crate::storage::traits::MoneyStore {
        self
    }
    fn projects(&self) -> Option<&dyn ProjectStore> {
        self.source.projects().map(|_| self as &dyn ProjectStore)
    }
    fn api_keys(&self) -> Option<&dyn ApiKeyStore> {
        self.source.api_keys().map(|_| self as &dyn ApiKeyStore)
    }
    fn auth(&self) -> Option<&dyn AuthAccessStore> {
        self.source.auth().map(|_| self as &dyn AuthAccessStore)
    }
    fn admin_identity(&self) -> Option<&dyn AdminIdentityStore> {
        self.source.admin_identity()
    }
    fn cli_grants(&self) -> Option<&dyn crate::storage::cli_grants::CliGrantStore> {
        self.source.cli_grants()
    }
    fn usage_stats(&self) -> &dyn UsageStatsStore {
        self.source.usage_stats()
    }
    fn oauth_credentials(&self) -> &dyn OAuthCredentialStore {
        self.source.oauth_credentials()
    }
    fn bootstrap(&self) -> &dyn StorageBootstrap {
        self.source.bootstrap()
    }
}
