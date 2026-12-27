use super::*;
use stravia_core::provider_models::{CreateManualProviderModel, ModelModalities};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSnapshot {
    pub provider_id: String,
    pub model: String,
}

pub enum RouteEdit {
    Create {
        input: CreateRoute,
        is_enabled: bool,
    },
    Update {
        route_id: String,
        input: UpdateRoute,
    },
}

impl AdminService {
    // 快照只能为本次提交的 Provider 目标补建，不能借路由操作修改已有库存。
    pub async fn edit_route(
        &self,
        edit: RouteEdit,
        snapshots: Vec<RouteSnapshot>,
    ) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
        let mut module = RouteModule::new(&self.gw);
        let targets = match &edit {
            RouteEdit::Create { input, .. } => input.targets.as_slice(),
            RouteEdit::Update { input, .. } => input.targets.as_deref().unwrap_or_default(),
        };
        let mut requested = BTreeMap::<String, std::collections::BTreeSet<String>>::new();
        for snapshot in snapshots {
            let id = snapshot.provider_id;
            let model = normalize_model_id(&snapshot.model)?;
            anyhow::ensure!(
                targets.iter().any(|target| target.worker_id.is_none()
                    && target.provider_id.trim() == id
                    && target.model.trim() == model),
                "Snapshot must match a provider target"
            );
            requested.entry(id).or_default().insert(model);
        }
        let mut permits = BTreeMap::new();
        let mut changes = BindingChanges::default();
        for (id, models) in requested {
            let provider = module.get_provider(&id).await?;
            let vendor = provider
                .vendor
                .as_deref()
                .context("provider vendor is missing")?;
            if !permits.contains_key(vendor) {
                permits.insert(
                    vendor.to_owned(),
                    self.gw.vendor_plugins.write_permit(vendor).await?,
                );
            }
            let mut inventory = self
                .gw
                .storage
                .provider_models()
                .list_for_provider(&id)
                .await?;
            for model in models {
                if inventory.iter().any(|record| record.model_id == model) {
                    continue;
                }
                let (record, change) = module
                    .prepare_manual_model(
                        &provider,
                        &model,
                        CreateManualProviderModel {
                            // 与手动登记的默认规格一致。用途校验只读已声明模态，不能把展示回退当作能力。
                            metadata: serde_json::json!({"id": model, "name": model, "modalities": ModelModalities::text_only()}),
                            template_id: None,
                        },
                    )
                    .await?;
                inventory.push(record.clone().into_record(Utc::now().to_rfc3339()));
                changes.models.push(record);
                changes.model_changes.push(change);
            }
            module.staged_models.insert(id, ModelIndex::new(inventory));
        }
        let record = match edit {
            RouteEdit::Create { input, is_enabled } => {
                let mut record = module.prepare_create(input).await?;
                record.is_enabled = is_enabled;
                record
            }
            RouteEdit::Update { route_id, input } => {
                let current = module.get(&route_id).await?;
                module.prepare_change(current, input).await?
            }
        };
        for permit in permits.values() {
            permit.ensure_current()?;
        }
        let route_id = record.model_id.clone();
        self.gw
            .storage
            .routes()
            .put_batch(vec![record], changes)
            .await
            .map_err(|error| route_write_error(error, &route_id))?;
        module.reload_cache().await.context(OperationCommitted)?;
        module.get(&route_id).await.context(OperationCommitted)
    }
}
