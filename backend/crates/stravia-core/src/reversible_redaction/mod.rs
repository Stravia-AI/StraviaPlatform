//! Core settings and observation adapters for the credential protection capability.
mod cache;

use std::sync::Arc;

use crate::history_retention::HistoryRetention;
use crate::interaction_observation::{RunObserver, RunPublicationGuard};
use crate::storage::DynStorage;
use stravia_credential_protection::policy::{
    self, DISABLED_RULES_KEY, RedactionPolicy, RuleScope, RuleScopeSource,
};
use stravia_credential_protection::store::{Mapping, MappingSnapshot, MappingStore};
use stravia_credential_protection::{
    CredentialDiscovery, RedactionHost, RedactionObserver, SqlCustomRuleStore,
};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::model_turn::CanonicalEventStream;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::redaction::{RedactionError, RedactionTrace};

struct SettingsHost {
    storage: DynStorage,
    retention: HistoryRetention,
}

/// 读取总开关与被禁用的内置规则。任一设置无法解释时失败关闭：
/// 不能在读不懂配置时猜测「全部启用」或「全部关闭」。
/// 映射保留期取内存中的统一历史保留天数，与回收扫描读同一个句柄。
pub(crate) async fn read_policy(
    storage: &DynStorage,
    retention: &HistoryRetention,
) -> Result<RedactionPolicy, RedactionError> {
    let settings = storage.settings();
    let enabled = match settings
        .get(stravia_credential_protection::SETTING_KEY)
        .await
    {
        Ok(None) => false,
        Ok(Some(value)) if value == "false" => false,
        Ok(Some(value)) if value == "true" => true,
        _ => return Err(RedactionError::Storage),
    };
    let disabled = settings
        .get(DISABLED_RULES_KEY)
        .await
        .map_err(|_| RedactionError::Storage)?;
    Ok(RedactionPolicy {
        enabled,
        disabled_rules: Arc::new(policy::parse_disabled_rules(disabled.as_deref())?),
        retention: retention.window(),
        project_id: None,
        global_custom_rule_overrides: Arc::default(),
    })
}

/// 按项目解析有效脱敏策略：先读取全局策略，再与项目的 `feature_overrides_json` 合并。
/// 任一存储读取或 JSON 反序列化失败均 fail-closed 返回 `RedactionError::Storage`。
pub(crate) async fn read_policy_for_project(
    storage: &DynStorage,
    retention: &HistoryRetention,
    project_id: &str,
) -> Result<RedactionPolicy, RedactionError> {
    let global = read_policy(storage, retention).await?;
    let overrides_json = if let Some(auth) = storage.auth() {
        match auth.find_project_by_id(project_id).await {
            Ok(Some(project)) => project.feature_overrides_json,
            Ok(None) => {
                if let Some(store) = storage.projects() {
                    store
                        .get(project_id)
                        .await
                        .map_err(|error| {
                            tracing::warn!(
                                project_id,
                                %error,
                                "failed to load project for reversible redaction policy"
                            );
                            RedactionError::Storage
                        })?
                        .ok_or(RedactionError::Storage)?
                        .feature_overrides
                } else {
                    return Err(RedactionError::Storage);
                }
            }
            Err(error) => {
                tracing::warn!(
                    project_id,
                    %error,
                    "failed to query auth project for reversible redaction policy"
                );
                return Err(RedactionError::Storage);
            }
        }
    } else if let Some(store) = storage.projects() {
        store
            .get(project_id)
            .await
            .map_err(|error| {
                tracing::warn!(
                    project_id,
                    %error,
                    "failed to load project for reversible redaction policy"
                );
                RedactionError::Storage
            })?
            .ok_or(RedactionError::Storage)?
            .feature_overrides
    } else {
        serde_json::json!({})
    };
    let overrides = crate::project_features::ProjectFeatureOverrides::from_json(&overrides_json)
        .map_err(|error| {
            tracing::warn!(
                project_id,
                %error,
                "failed to parse project feature overrides for reversible redaction policy"
            );
            RedactionError::Storage
        })?;
    let effective = crate::project_features::merge_reversible_redaction(
        global.enabled,
        &global.disabled_rules,
        &overrides.reversible_redaction,
    );
    Ok(RedactionPolicy {
        enabled: effective.enabled,
        disabled_rules: Arc::new(effective.disabled_builtin_rules.into_iter().collect()),
        retention: global.retention,
        project_id: Some(project_id.to_owned()),
        global_custom_rule_overrides: Arc::new(effective.global_custom_rule_overrides),
    })
}

#[async_trait::async_trait]
impl RedactionHost for SettingsHost {
    async fn policy(&self) -> Result<RedactionPolicy, RedactionError> {
        read_policy(&self.storage, &self.retention).await
    }

    async fn policy_for_project(
        &self,
        project_id: &str,
    ) -> Result<RedactionPolicy, RedactionError> {
        read_policy_for_project(&self.storage, &self.retention, project_id).await
    }

    async fn policy_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<RedactionPolicy, RedactionError> {
        let Some(auth) = self.storage.auth() else {
            return read_policy(&self.storage, &self.retention).await;
        };
        let record = auth
            .find_api_key_by_id(principal.api_key_id())
            .await
            .map_err(|error| {
                tracing::warn!(
                    api_key_id = principal.api_key_id(),
                    %error,
                    "failed to load API key for reversible redaction policy"
                );
                RedactionError::Storage
            })?;
        match record {
            Some(key) if !key.project_id.trim().is_empty() => {
                read_policy_for_project(&self.storage, &self.retention, &key.project_id).await
            }
            Some(_) => read_policy(&self.storage, &self.retention).await,
            None => read_policy(&self.storage, &self.retention).await,
        }
    }
}

struct ObservationHost(RunPublicationGuard);

fn observed(
    discoveries: Vec<CredentialDiscovery>,
) -> Vec<crate::interaction_observation::CredentialDiscovery> {
    discoveries
        .into_iter()
        .map(
            |discovery| crate::interaction_observation::CredentialDiscovery {
                rule_ids: discovery.rule_ids,
                source_types: discovery.source_types,
                locators: discovery
                    .locators
                    .into_iter()
                    .map(
                        |locator| crate::interaction_observation::CredentialLocator {
                            rule_id: locator.rule_id,
                            source_type: locator.source_type,
                            tool_id: locator.tool_id,
                            latest_input: locator.latest_input,
                        },
                    )
                    .collect(),
                omitted_locators: 0,
                // 占位符对所有 Run 记录，命中记录据此关联后续复用。
                marker: Some(discovery.marker),
            },
        )
        .collect()
}

impl RedactionObserver for ObservationHost {
    fn protect_secrets(&self, mappings: &[Mapping]) {
        self.0
            .protect_secrets(mappings.iter().map(|mapping| mapping.secret.as_str()));
    }

    fn mappings_created(&self, discoveries: Vec<CredentialDiscovery>) {
        self.0.credential_mappings_created(observed(discoveries));
    }

    fn mappings_reused(&self, discoveries: Vec<CredentialDiscovery>) {
        self.0.credential_mappings_reused(observed(discoveries));
    }
}

fn observation_host(observer: Option<&RunObserver>) -> Option<Arc<dyn RedactionObserver>> {
    observer
        .and_then(RunObserver::publication_guard)
        .map(|publication| Arc::new(ObservationHost(publication)) as Arc<dyn RedactionObserver>)
}

#[derive(Clone)]
pub(crate) struct ReversibleRedaction {
    capability: stravia_credential_protection::ReversibleRedaction,
    pub(crate) mappings: Arc<dyn MappingStore>,
    pub(crate) custom_rules: Arc<SqlCustomRuleStore>,
}

impl ReversibleRedaction {
    pub(crate) fn new(
        storage: DynStorage,
        retention: HistoryRetention,
        mappings: Arc<dyn MappingStore>,
        custom_rules: Arc<SqlCustomRuleStore>,
        runtime_cache: crate::runtime_cache::RuntimeCache,
    ) -> Self {
        let mappings: Arc<dyn MappingStore> =
            Arc::new(cache::CachedMappingStore::new(mappings, runtime_cache));
        Self {
            capability: stravia_credential_protection::ReversibleRedaction::new(
                Arc::new(SettingsHost { storage, retention }),
                mappings.clone(),
                custom_rules.clone(),
            ),
            mappings,
            custom_rules,
        }
    }

    pub(crate) async fn test_text(
        &self,
        text: String,
    ) -> Result<Vec<stravia_credential_protection::CredentialMatch>, RedactionError> {
        self.capability.test_text(text).await
    }

    pub(crate) async fn test_text_for_project(
        &self,
        project_id: &str,
        text: String,
    ) -> Result<Vec<stravia_credential_protection::CredentialMatch>, RedactionError> {
        self.capability
            .test_text_for_project(project_id, text)
            .await
    }

    pub(crate) async fn locate_text(
        &self,
        text: String,
        secret: Option<&str>,
    ) -> Result<Vec<stravia_credential_protection::CredentialTextMatch>, RedactionError> {
        self.capability
            .locate_text(text, secret.map(str::to_owned))
            .await
    }

    pub(crate) async fn protect(
        &self,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
        observer: Option<&RunObserver>,
    ) -> Result<MappingSnapshot, RedactionError> {
        self.capability
            .protect(principal, request, observation_host(observer))
            .await
    }

    pub(crate) async fn publish(
        &self,
        principal: &Principal,
        trace: &RedactionTrace,
    ) -> Result<(), RedactionError> {
        self.capability.publish(principal, trace).await
    }

    pub(crate) fn restore_stream(
        &self,
        input: CanonicalEventStream,
        mappings: MappingSnapshot,
        trace: RedactionTrace,
        observer: Option<&RunObserver>,
    ) -> CanonicalEventStream {
        self.capability
            .restore_stream(input, mappings, trace, observation_host(observer))
    }
}

#[async_trait::async_trait]
impl RuleScopeSource for ReversibleRedaction {
    async fn rule_scope(&self) -> Result<RuleScope, RedactionError> {
        self.capability.rule_scope().await
    }

    async fn rule_scope_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<RuleScope, RedactionError> {
        self.capability.rule_scope_for_principal(principal).await
    }

    async fn rule_scope_for_project(&self, project_id: &str) -> Result<RuleScope, RedactionError> {
        self.capability.rule_scope_for_project(project_id).await
    }
}

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod custom_rule_tests;
#[cfg(test)]
mod disabled_rule_tests;
#[cfg(test)]
mod expiry_tests;
#[cfg(test)]
mod mapping_tests;
#[cfg(test)]
mod project_redaction_tests;
