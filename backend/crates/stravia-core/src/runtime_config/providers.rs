use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;

use super::{Domain, Domains, RuntimeConfig};
use crate::db::models::{
    AllowanceSuspensionState, CreateProviderRecord, Provider, ProviderCredentialVersion,
    UpdateProvider,
};
use crate::storage::traits::{ProviderConnectionCheckWrite, ProviderStore};

#[async_trait]
impl ProviderStore for RuntimeConfig {
    async fn list(&self) -> anyhow::Result<Vec<Provider>> {
        self.source.providers().list().await
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Provider>> {
        self.read(
            Domain::Providers,
            |values| values.providers.get(id).cloned(),
            |values, provider| {
                if provider.is_some() {
                    values.providers.insert(id.to_owned(), provider);
                }
            },
            || self.source.providers().get(id),
        )
        .await
    }

    async fn create(&self, input: CreateProviderRecord) -> anyhow::Result<Provider> {
        let mutation = self.projection.begin_domains(Domains::PROVIDERS);
        let result = self.source.providers().create(input).await;
        mutation.finish();
        result
    }

    async fn update(&self, id: &str, input: UpdateProvider) -> anyhow::Result<Provider> {
        let mutation = self.projection.begin_provider(
            Domains::PROVIDERS
                .union(Domains::INVALID_PROVIDERS)
                .union(Domains::ACCOUNT_HELD_PROVIDERS),
            id,
        );
        let result = self.source.providers().update(id, input).await;
        mutation.finish();
        result
    }

    async fn bind_oauth(
        &self,
        id: &str,
        expected_revision: i64,
        input: crate::db::models::UpsertOAuthCredential,
    ) -> anyhow::Result<Provider> {
        let mutation = self.projection.begin_provider(
            Domains::PROVIDERS
                .union(Domains::INVALID_PROVIDERS)
                .union(Domains::ACCOUNT_HELD_PROVIDERS),
            id,
        );
        let result = self
            .source
            .providers()
            .bind_oauth(id, expected_revision, input)
            .await;
        mutation.finish();
        result
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let mutation = self.projection.begin_domains(Domains::ALL);
        let result = self.source.providers().delete(id).await;
        mutation.finish();
        result
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        self.source
            .providers()
            .exists_by_name(name, exclude_id)
            .await
    }

    async fn record_test_result(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        result: ProviderConnectionCheckWrite,
    ) -> anyhow::Result<bool> {
        let mutation = self.projection.begin_provider(
            Domains::PROVIDERS
                .union(Domains::INVALID_PROVIDERS)
                .union(Domains::ACCOUNT_HELD_PROVIDERS),
            provider_id,
        );
        let result = self
            .source
            .providers()
            .record_test_result(provider_id, expected, result)
            .await;
        mutation.finish();
        result
    }

    async fn mark_credential_invalid(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
    ) -> anyhow::Result<bool> {
        let mutation = self
            .projection
            .begin_provider(Domains::PROVIDERS.union(Domains::INVALID_PROVIDERS), id);
        let result = self
            .source
            .providers()
            .mark_credential_invalid(id, expected)
            .await;
        mutation.finish();
        result
    }

    async fn clear_credential_invalid(&self, id: &str) -> anyhow::Result<()> {
        let mutation = self
            .projection
            .begin_provider(Domains::PROVIDERS.union(Domains::INVALID_PROVIDERS), id);
        let result = self.source.providers().clear_credential_invalid(id).await;
        mutation.finish();
        result
    }

    async fn credential_invalid_provider_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.read(
            Domain::InvalidProviders,
            |values| values.invalid_providers.clone(),
            |values, providers| values.invalid_providers = Some(providers),
            || self.source.providers().credential_invalid_provider_ids(),
        )
        .await
    }

    async fn guarded_allowance_keys(&self, id: &str) -> anyhow::Result<Vec<String>> {
        self.source.providers().guarded_allowance_keys(id).await
    }

    async fn replace_guarded_allowance_keys(
        &self,
        id: &str,
        keys: &[String],
    ) -> anyhow::Result<()> {
        let mutation = self.projection.begin_provider(Domains::PROVIDERS, id);
        let result = self
            .source
            .providers()
            .replace_guarded_allowance_keys(id, keys)
            .await;
        mutation.finish();
        result
    }

    async fn write_allowance_suspension(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
        state: &AllowanceSuspensionState,
        expected_guarded_keys: &[String],
    ) -> anyhow::Result<bool> {
        let mutation = self.projection.begin_domains(Domains::SUSPENDED_PROVIDERS);
        let result = self
            .source
            .providers()
            .write_allowance_suspension(id, expected, state, expected_guarded_keys)
            .await;
        mutation.finish();
        result
    }

    async fn allowance_suspension(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<AllowanceSuspensionState>> {
        self.source.providers().allowance_suspension(id).await
    }

    async fn list_allowance_suspensions(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, AllowanceSuspensionState>> {
        self.source
            .providers()
            .list_allowance_suspensions(provider_ids)
            .await
    }

    async fn allowance_suspended_provider_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.read(
            Domain::SuspendedProviders,
            |values| values.suspended_providers.clone(),
            |values, providers| values.suspended_providers = Some(providers),
            || self.source.providers().allowance_suspended_provider_ids(),
        )
        .await
    }

    async fn model_allowance_suspensions(
        &self,
    ) -> anyhow::Result<Arc<HashMap<String, HashMap<String, i64>>>> {
        self.read(
            Domain::Models,
            |values| values.model_allowance_suspensions.clone(),
            |values, states| values.model_allowance_suspensions = Some(states),
            || self.source.providers().model_allowance_suspensions(),
        )
        .await
    }

    async fn record_model_allowance_suspension(
        &self,
        provider_id: &str,
        model_id: &str,
        observed_at_micros: i64,
        until_ms: i64,
    ) -> anyhow::Result<()> {
        let mutation = self.projection.begin_provider(Domains::MODELS, provider_id);
        let result = self
            .source
            .providers()
            .record_model_allowance_suspension(provider_id, model_id, observed_at_micros, until_ms)
            .await;
        mutation.finish();
        result
    }

    async fn allowance_credentials_current(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        connection_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        self.source
            .providers()
            .allowance_credentials_current(provider_id, expected, connection_id)
            .await
    }

    async fn resume_model_allowance_suspensions(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        connection_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<bool> {
        let mutation = self.projection.begin_provider(Domains::MODELS, provider_id);
        let result = self
            .source
            .providers()
            .resume_model_allowance_suspensions(
                provider_id,
                expected,
                connection_id,
                observed_through_micros,
            )
            .await;
        mutation.finish();
        result
    }

    async fn clear_model_allowance_suspensions(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<()> {
        let mutation = self.projection.begin_provider(Domains::MODELS, provider_id);
        let result = self
            .source
            .providers()
            .clear_model_allowance_suspensions(provider_id, model_id, observed_through_micros)
            .await;
        mutation.finish();
        result
    }

    async fn record_account_hold(
        &self,
        id: &str,
        evidence: &crate::db::models::ProviderAccountHoldEvidence,
    ) -> anyhow::Result<bool> {
        let mutation = self
            .projection
            .begin_domains(Domains::ACCOUNT_HELD_PROVIDERS);
        let result = self
            .source
            .providers()
            .record_account_hold(id, evidence)
            .await;
        mutation.finish();
        result
    }

    async fn resolve_verified_account_hold(
        &self,
        id: &str,
        started_at_micros: i64,
    ) -> anyhow::Result<bool> {
        let mutation = self
            .projection
            .begin_domains(Domains::ACCOUNT_HELD_PROVIDERS);
        let result = self
            .source
            .providers()
            .resolve_verified_account_hold(id, started_at_micros)
            .await;
        mutation.finish();
        result
    }

    async fn clear_account_hold(&self, id: &str, cleared_at_micros: i64) -> anyhow::Result<bool> {
        let mutation = self
            .projection
            .begin_domains(Domains::ACCOUNT_HELD_PROVIDERS);
        let result = self
            .source
            .providers()
            .clear_account_hold(id, cleared_at_micros)
            .await;
        mutation.finish();
        result
    }

    async fn account_hold(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::db::models::ProviderAccountHoldState>> {
        self.source.providers().account_hold(id).await
    }

    async fn list_account_holds(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<
        std::collections::HashMap<String, crate::db::models::ProviderAccountHoldState>,
    > {
        self.source
            .providers()
            .list_account_holds(provider_ids)
            .await
    }

    async fn account_held_provider_ids(&self) -> anyhow::Result<HashSet<String>> {
        self.read(
            Domain::AccountHeldProviders,
            |values| values.account_held_providers.clone(),
            |values, providers| values.account_held_providers = Some(providers),
            || self.source.providers().account_held_provider_ids(),
        )
        .await
    }
}
