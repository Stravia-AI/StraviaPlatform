use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use thiserror::Error;

use super::*;
use stravia_core::plugin::{VendorCallContext, VendorPublicationFence, VendorRequest};

// 每个Provider的后台与手动检查共用一次固定60秒发现预算，覆盖凭据准备、全部分页及发布围栏；加入在途检查不重计时。
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DISCOVERY_PAGES: usize = 1024;

#[derive(Debug, Error)]
pub(crate) enum RouteModelDiscoveryError {
    #[error("Provider Model discovery setup failed for Provider {provider_id}: {source}")]
    DiscoverySetup {
        provider_id: String,
        #[source]
        source: anyhow::Error,
    },
    #[error(
        "Provider Model discovery returned an invalid or empty list for Provider {provider_id}"
    )]
    InvalidDiscoveryResponse { provider_id: String },
}

impl RouteModelDiscoveryError {
    fn setup(provider_id: &str, source: anyhow::Error) -> Self {
        Self::DiscoverySetup {
            provider_id: provider_id.to_string(),
            source,
        }
    }
}

pub(super) struct DiscoveredModels {
    pub(super) models: Vec<stravia_vendor_sdk::DiscoveredModel>,
    pub(super) catalog_id: Option<String>,
    publications: Vec<VendorPublicationFence>,
}

impl DiscoveredModels {
    /// Validate every page, then acquire the shared vendor publication fence
    /// before publishing a combined inventory. An incompatible update
    /// invalidates old pages and no partial or late model set reaches storage.
    pub(super) async fn write_fence(
        &self,
    ) -> anyhow::Result<tokio::sync::OwnedRwLockReadGuard<()>> {
        // Every page belongs to the same vendor activity. Validate them all,
        // then take one read guard; taking several sequential guards can lock
        // invert with a queued incompatible-update writer.
        for publication in &self.publications {
            publication.ensure_current()?;
        }
        self.publications
            .first()
            .ok_or_else(|| anyhow::anyhow!("model discovery produced no publication fence"))?
            .write_fence()
            .await
    }
}

pub(super) async fn discover_provider_models(
    gw: &Gateway,
    provider_id: &str,
    operation_sink: Option<std::sync::Arc<dyn stravia_core::flight_recorder::OperationSink>>,
) -> Result<DiscoveredModels, RouteModelDiscoveryError> {
    let cancellation = gw.lifecycle.cancellation.clone();
    let deadline = stravia_runtime_contract::Deadline::fixed_after(DISCOVERY_TIMEOUT);
    let make_context = || {
        let mut ctx = VendorCallContext::new(cancellation.clone(), deadline.clone());
        ctx.operation_sink = operation_sink.clone();
        ctx
    };
    let mut prepared = gw
        .prepare_vendor_execution(
            provider_id,
            None,
            stravia_vendor_sdk::Operation::Discover,
            &make_context(),
        )
        .await
        .map_err(|error| RouteModelDiscoveryError::setup(provider_id, error))?;
    let channel_id = prepared.provider().channel.trim();
    let channel = prepared
        .descriptor()
        .channels
        .iter()
        .find(|channel| channel.id == channel_id)
        .ok_or_else(|| {
            RouteModelDiscoveryError::setup(
                provider_id,
                anyhow::anyhow!("Vendor channel `{channel_id}` is not installed"),
            )
        })?;
    if !channel
        .capabilities
        .contains(&stravia_vendor_sdk::Capability::ModelDiscovery)
    {
        return Err(RouteModelDiscoveryError::setup(
            provider_id,
            anyhow::anyhow!("Vendor channel `{channel_id}` does not support model discovery"),
        ));
    }

    let mut models = BTreeMap::new();
    let mut publications = Vec::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor = None;

    let mut retry = crate::provider_probe::ProbeRetry::default();
    for _ in 0..MAX_DISCOVERY_PAGES {
        let context = make_context();
        let execution = retry
            .run(&context, || {
                gw.execute_prepared_vendor(
                    prepared.clone(),
                    VendorRequest::Discover(stravia_vendor_sdk::DiscoverRequest {
                        cursor: cursor.clone(),
                    }),
                    &context,
                )
            })
            .await
            .map_err(|error| RouteModelDiscoveryError::setup(provider_id, error))?;
        if execution.oauth_connection_id.as_deref() != prepared.oauth_connection_id() {
            return Err(RouteModelDiscoveryError::setup(
                provider_id,
                anyhow::anyhow!("provider OAuth connection changed during model discovery"),
            ));
        }
        if execution.credential_version != Some(prepared.credential_version()) {
            // 401 恢复后的下一页必须沿用新凭据，但不能跨连接、组件或执行代际。
            let updated = gw
                .prepare_vendor_execution_with_lease(
                    &prepared,
                    provider_id,
                    None,
                    stravia_vendor_sdk::Operation::Discover,
                    &make_context(),
                )
                .await
                .map_err(|error| RouteModelDiscoveryError::setup(provider_id, error))?;
            if Some(updated.credential_version()) != execution.credential_version
                || updated.oauth_connection_id() != execution.oauth_connection_id.as_deref()
            {
                return Err(RouteModelDiscoveryError::setup(
                    provider_id,
                    anyhow::anyhow!("provider credentials changed during model discovery"),
                ));
            }
            prepared = updated;
        }
        let response = match execution.output {
            stravia_vendor_sdk::OperationOutput::Discover(response) => response,
            _ => {
                return Err(RouteModelDiscoveryError::setup(
                    provider_id,
                    anyhow::anyhow!("Vendor returned a non-discovery result"),
                ));
            }
        };
        publications.push(execution.publication);

        for model in response.models {
            let id = model.id.trim();
            if id.is_empty() || model.display_name.trim().is_empty() {
                return Err(RouteModelDiscoveryError::InvalidDiscoveryResponse {
                    provider_id: provider_id.to_owned(),
                });
            }
            match models.entry(id.to_owned()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(model);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    return Err(RouteModelDiscoveryError::setup(
                        provider_id,
                        anyhow::anyhow!(
                            "Vendor model discovery returned duplicate model `{}`",
                            entry.key()
                        ),
                    ));
                }
            }
        }

        cursor = response
            .next_cursor
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let Some(next) = cursor.as_ref() else {
            if models.is_empty() {
                return Err(RouteModelDiscoveryError::InvalidDiscoveryResponse {
                    provider_id: provider_id.to_owned(),
                });
            }
            let catalog_id = prepared
                .descriptor()
                .effective_catalog_id(Some(prepared.provider().channel.as_str()))
                .map(str::to_owned);
            return Ok(DiscoveredModels {
                models: models.into_values().collect(),
                catalog_id,
                publications,
            });
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(RouteModelDiscoveryError::setup(
                provider_id,
                anyhow::anyhow!("Vendor model discovery repeated its pagination cursor"),
            ));
        }
    }

    Err(RouteModelDiscoveryError::setup(
        provider_id,
        anyhow::anyhow!("Vendor model discovery exceeded {MAX_DISCOVERY_PAGES} pages"),
    ))
}
