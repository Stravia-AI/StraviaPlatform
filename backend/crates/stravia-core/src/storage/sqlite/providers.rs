use super::*;
use crate::storage::money::ProviderWithBasis;

macro_rules! provider_select {
    ($suffix:literal) => {
        concat!(
            "SELECT providers.*, (SELECT basis FROM provider_cost_plans ",
            "WHERE provider_id = providers.id ORDER BY effective_from DESC, id DESC LIMIT 1) ",
            "AS latest_basis FROM providers ",
            $suffix
        )
    };
}

#[derive(Clone)]
pub(super) struct SqliteProviderStore {
    pub(super) pool: SqlitePool,
    pub(super) plugin_store: PluginStore,
}

async fn ensure_unique_name(
    tx: &mut sqlx::SqliteConnection<'_>,
    name: &str,
    exclude: Option<&str>,
) -> anyhow::Result<()> {
    use futures::TryStreamExt;
    let normalized = name.trim().to_lowercase();

    let mut names =
        sqlx::query_scalar::<_, String>("SELECT name FROM providers WHERE ?1 IS NULL OR id <> ?1")
            .bind(exclude)
            .fetch(&mut *tx);
    while let Some(saved) = names.try_next().await? {
        anyhow::ensure!(
            saved.trim().to_lowercase() != normalized,
            "Provider name already exists"
        );
    }
    Ok(())
}

pub(super) async fn insert_provider(
    tx: &mut sqlx::SqliteConnection<'_>,
    input: &Provider,
) -> anyhow::Result<()> {
    // 冻结的 v1 表没有供应商 RPM 列，不能向调用方谎报保存成功。
    anyhow::ensure!(
        input.rpm_limit.is_none(),
        "Provider RPM requires PostgreSQL v2"
    );
    ensure_unique_name(tx, &input.name, None).await?;
    let vendor = normalize_provider_vendor(input.vendor.as_deref());
    let models_source = input
        .models_source
        .as_deref()
        .filter(|v| !v.trim().is_empty());
    if !is_valid_provider_auth_mode(&input.auth_mode) {
        anyhow::bail!("unsupported provider auth_mode: {}", input.auth_mode);
    }
    sqlx::query(
    "INSERT INTO providers (id, name, vendor, protocol, base_url, preset_key, channel, models_source, static_models, api_key, adapter_credentials, vendor_options, auth_mode, proxy_mode) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&input.id)
            .bind(&input.name)
            .bind(&vendor)
            .bind(&input.protocol)
            .bind(&input.base_url)
            .bind(&input.preset_key)
            .bind(&input.channel)
            .bind(models_source)
            .bind(&input.static_models)
            .bind(&input.api_key)
            .bind(&input.adapter_credentials)
            .bind(&input.vendor_options)
            .bind(&input.auth_mode)
            .bind(&input.proxy_mode)
            .execute(&mut *tx)
            .await?;
    Ok(())
}

async fn clear_replaced_account_hold(
    tx: &mut sqlx::SqliteConnection<'_>,
    id: &str,
    credentials_changed: bool,
) -> anyhow::Result<()> {
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let now_micros = chrono::Utc::now().timestamp_micros();
    sqlx::query(
                "UPDATE provider_account_holds
                 SET held = FALSE,
                     reason = NULL,
                     source_operation = NULL,
                     account_label = NULL,
                     action_url = NULL,
                     learn_more_url = NULL,
                     held_at = NULL,
                     updated_at = ?,
                     cleared_at_micros = MAX(cleared_at_micros, evidence_at_micros, ?)
                 WHERE provider_id = ? AND held
                   AND (reason <> 'appeal_required' OR ? OR EXISTS (
                       SELECT 1 FROM provider_oauth_credentials AS oauth
                       WHERE oauth.provider_id = provider_account_holds.provider_id
                         AND oauth.connection_id IS DISTINCT FROM provider_account_holds.evidence_oauth_connection_id
                   ))",
            )
            .bind(&now_iso)
            .bind(now_micros)
            .bind(id)
            .bind(credentials_changed)
            .execute(&mut *tx)
            .await?;

    Ok(())
}

#[async_trait]
impl ProviderStore for SqliteProviderStore {
    async fn list(&self) -> anyhow::Result<Vec<Provider>> {
        sqlx::query_as::<_, ProviderWithBasis>(provider_select!("ORDER BY created_at DESC"))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(ProviderWithBasis::decode)
            .collect()
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Provider>> {
        sqlx::query_as::<_, ProviderWithBasis>(provider_select!("WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(ProviderWithBasis::decode)
            .transpose()
    }

    async fn create(&self, input: CreateProviderRecord) -> anyhow::Result<Provider> {
        let id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::PRV,
        );
        let mut tx = self.pool.begin_write().await?;
        insert_provider(&mut tx, &input.into_provider(id.clone())).await?;
        let saved = sqlx::query_as::<_, ProviderWithBasis>(provider_select!("WHERE id = ?"))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?
            .decode()?;
        tx.commit().await?;
        Ok(saved)
    }

    async fn update(&self, id: &str, input: UpdateProvider) -> anyhow::Result<Provider> {
        anyhow::ensure!(
            input.rpm_limit.flatten().is_none(),
            "Provider RPM requires PostgreSQL v2"
        );
        let mut tx = self.pool.begin_write().await?;
        let current = sqlx::query_as::<_, Provider>(
    "SELECT id, name, vendor, protocol, base_url, preset_key, channel, models_source, static_models, api_key, adapter_credentials, vendor_options, auth_mode, proxy_mode, last_test_success, last_test_at, is_enabled, credential_status, credential_invalid_at, revision, created_at, updated_at FROM providers WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .context("provider not found for update")?;
        if let Some(name) = input.name.as_deref()
            && name != current.name
        {
            ensure_unique_name(&mut tx, name, Some(id)).await?;
        }
        // ADR-0073：黑名单字段之外的写入视为新凭据证据，恢复 ok。不能无条件
        // 回写 credential_status——并发 mark 可能在本 UPDATE 之间落库。
        let reset_credential_status =
            !input.preserve_credential_status && input.resets_credential_status();
        let credentials_changed =
            reset_credential_status && input.replaces_account_credentials(&current)?;
        let models_source_input = input.models_source.map(|value| value.trim().to_string());
        let name = input.name.unwrap_or(current.name);
        let vendor = if input.vendor.is_some() {
            normalize_provider_vendor(input.vendor.as_deref())
        } else {
            normalize_provider_vendor(current.vendor.as_deref())
        };
        let models_source = models_source_input.or_else(|| current.models_source.clone());
        let protocol = input.protocol.unwrap_or(current.protocol.clone());
        let base_url = input.base_url.unwrap_or(current.base_url);
        let preset_key = input.preset_key.or(current.preset_key);
        let channel = input.channel.or(current.channel);
        let static_models = input.static_models.or(current.static_models);
        let current_api_key = current.api_key;
        let adapter_credentials = input
            .adapter_credentials
            .map(|values| serde_json::to_string(&values))
            .transpose()?
            .unwrap_or(current.adapter_credentials);
        let vendor_options = input
            .vendor_options
            .map(|values| serde_json::to_string(&values))
            .transpose()?
            .unwrap_or(current.vendor_options);
        let api_key = input.api_key.unwrap_or_else(|| {
            serde_json::from_str::<std::collections::BTreeMap<String, serde_json::Value>>(
                &adapter_credentials,
            )
            .ok()
            .and_then(|values| {
                values
                    .get("apiKey")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(current_api_key)
        });
        let auth_mode = input.auth_mode.unwrap_or(current.auth_mode);
        if !is_valid_provider_auth_mode(&auth_mode) {
            anyhow::bail!("unsupported provider auth_mode: {}", auth_mode);
        }
        let proxy_mode = input.proxy_mode.unwrap_or(current.proxy_mode);
        let is_enabled = input.is_enabled.unwrap_or(current.is_enabled);

        sqlx::query(
    "UPDATE providers SET name=?, vendor=?, protocol=?, base_url=?, preset_key=?, channel=?, models_source=?, static_models=?, api_key=?, adapter_credentials=?, vendor_options=?, auth_mode=?, proxy_mode=?, is_enabled=?, updated_at=datetime('now'), revision=revision+1, credential_status = CASE WHEN ? THEN 'ok' ELSE credential_status END, credential_invalid_at = CASE WHEN ? THEN NULL ELSE credential_invalid_at END WHERE id=?",
            )
            .bind(name)
            .bind(vendor)
            .bind(&protocol)
            .bind(base_url)
            .bind(preset_key)
            .bind(channel)
            .bind(&models_source)
            .bind(static_models)
            .bind(api_key)
            .bind(adapter_credentials)
            .bind(vendor_options)
            .bind(auth_mode)
            .bind(proxy_mode)
            .bind(is_enabled)
            .bind(reset_credential_status)
            .bind(reset_credential_status)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if reset_credential_status {
            clear_replaced_account_hold(&mut tx, id, credentials_changed).await?;
        }
        let saved = sqlx::query_as::<_, ProviderWithBasis>(provider_select!("WHERE id = ?"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
            .decode()?;
        tx.commit().await?;
        Ok(saved)
    }

    async fn bind_oauth(
        &self,
        id: &str,
        expected_revision: i64,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<Provider> {
        let mut tx = self.pool.begin_write().await?;
        let result=sqlx::query("UPDATE providers SET auth_mode='oauth', api_key='', adapter_credentials='{}', credential_status='ok', credential_invalid_at=NULL, revision=revision+1, updated_at=datetime('now') WHERE id=? AND revision=?").bind(id).bind(expected_revision).execute(&mut *tx).await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "provider changed while binding authentication credentials"
        );
        super::oauth::write_oauth(&mut tx, id, input).await?;
        clear_replaced_account_hold(&mut tx, id, false).await?;
        let saved = sqlx::query_as::<_, ProviderWithBasis>(provider_select!("WHERE id = ?"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
            .decode()?;
        tx.commit()
            .await
            .context(crate::storage::traits::BindingCommitUnknown)?;
        Ok(saved)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let volatile = self.plugin_store.volatile_store();
        let guard = match &volatile {
            Some(store) => Some(store.lock().await),
            None => None,
        };
        let mut tx = self.pool.begin_write().await?;

        // 对齐 RouteConfig::orphaned_by_provider_removal。先删除受影响的孤立路由，
        // 由外键级联移除停用目标；Worker 的 provider_id 为 NULL。
        sqlx::query(
            "DELETE FROM models
             WHERE id IN (SELECT model_id FROM model_backends WHERE provider_id = ?1)
               AND NOT EXISTS (
                   SELECT 1 FROM model_backends
                   WHERE model_id = models.id AND enabled AND provider_id IS DISTINCT FROM ?1
               )",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM model_backends WHERE provider_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        // A deleted subscription Provider keeps its history; close the current
        // segment with a usage record in the same transaction.
        let latest_basis: Option<String> = sqlx::query_scalar(
            "SELECT basis FROM provider_cost_plans WHERE provider_id = ? \
             ORDER BY effective_from DESC, id DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if latest_basis.as_deref() == Some("subscription") {
            let now = chrono::Utc::now();
            let previous: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(effective_from), 0) FROM provider_cost_plans \
                 WHERE provider_id = ?",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            let effective_from = now.timestamp_millis().max(
                previous
                    .checked_add(1)
                    .context("cost plan timestamp overflow")?,
            );
            sqlx::query(
                "INSERT INTO provider_cost_plans (id, provider_id, effective_from, basis, period, \
                 price_usd_nanos, price_custom_nanos, price_currency, created_at) \
                 VALUES (?, ?, ?, 'usage', NULL, NULL, NULL, NULL, ?)",
            )
            .bind(stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::PRV,
            ))
            .bind(id)
            .bind(effective_from)
            .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query("DELETE FROM providers WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        if let Some(guard) = guard {
            guard.invalidate_provider_id(id).await;
        }
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let sql = if exclude_id.is_some() {
            "SELECT id FROM providers WHERE lower(trim(name)) = lower(trim(?)) AND id != ? LIMIT 1"
        } else {
            "SELECT id FROM providers WHERE lower(trim(name)) = lower(trim(?)) LIMIT 1"
        };
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(sql)
                .bind(name)
                .bind(exclude_id)
                .fetch_optional(&self.pool)
                .await?
        } else {
            sqlx::query_scalar::<_, String>(sql)
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
        };
        Ok(row.is_some())
    }

    async fn record_test_result(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        result: ProviderConnectionCheckWrite,
    ) -> anyhow::Result<bool> {
        // ADR-0073：只有本次检查实际验证了凭据，成功才构成恢复证据；
        // 条件写保证迟到的检查不能覆盖更新的凭据/配置代际。
        let mut tx = self.pool.begin_write().await?;
        let updated = sqlx::query(
            "UPDATE providers
     SET last_test_success = ?,
         last_test_at = datetime('now'),
         credential_status = CASE WHEN ? AND ? THEN 'ok' ELSE credential_status END,
         credential_invalid_at = CASE WHEN ? AND ? THEN NULL ELSE credential_invalid_at END,
         revision = revision + 1
     WHERE id = ?
       AND revision = ?
       AND ((? IS NULL AND NOT EXISTS (
               SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id))
            OR (? IS NOT NULL AND EXISTS (
               SELECT 1 FROM provider_oauth_credentials
               WHERE provider_id = providers.id AND status_version = ?)))",
        )
        .bind(result.success)
        .bind(result.success)
        .bind(result.credentials_verified)
        .bind(result.success)
        .bind(result.credentials_verified)
        .bind(provider_id)
        .bind(expected.provider_revision)
        .bind(expected.oauth_status_version)
        .bind(expected.oauth_status_version)
        .bind(expected.oauth_status_version.unwrap_or(0))
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 1 && result.success && result.credentials_verified {
            let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let now_micros = chrono::Utc::now().timestamp_micros();
            sqlx::query(
                "UPDATE provider_account_holds
                 SET held = FALSE,
                     reason = NULL,
                     source_operation = NULL,
                     account_label = NULL,
                     action_url = NULL,
                     learn_more_url = NULL,
                     held_at = NULL,
                     updated_at = ?,
                     cleared_at_micros = MAX(cleared_at_micros, evidence_at_micros, ?)
                 WHERE provider_id = ? AND held AND reason <> 'appeal_required'",
            )
            .bind(&now_iso)
            .bind(now_micros)
            .bind(provider_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn guarded_allowance_keys(&self, id: &str) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT allowance_key FROM provider_allowance_guards WHERE provider_id = ? ORDER BY allowance_key").bind(id).fetch_all(&self.pool).await?)
    }

    async fn list_guarded_allowance_keys(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, Vec<String>>> {
        if provider_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows: Vec<(String,String)> = sqlx::query_as("SELECT provider_id, allowance_key FROM provider_allowance_guards WHERE provider_id IN (SELECT value FROM json_each(?)) ORDER BY provider_id, allowance_key")
            .bind(serde_json::to_string(provider_ids)?).fetch_all(&self.pool).await?;
        let mut grouped = std::collections::HashMap::new();
        for (id, key) in rows {
            grouped.entry(id).or_insert_with(Vec::new).push(key);
        }
        Ok(grouped)
    }

    async fn replace_guarded_allowance_keys(
        &self,
        id: &str,
        keys: &[String],
    ) -> anyhow::Result<()> {
        let keys_json = serde_json::to_string(keys)?;
        let mut tx = self.pool.begin_write().await?;
        sqlx::query("DELETE FROM provider_allowance_guards WHERE provider_id = ? AND allowance_key NOT IN (SELECT value FROM json_each(?))").bind(id).bind(keys_json).execute(&mut *tx).await?;
        let provider = sqlx::query_scalar::<_, String>("SELECT id FROM providers WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        anyhow::ensure!(provider.is_some(), "provider not found");
        for key in keys {
            sqlx::query("INSERT INTO provider_allowance_guards (provider_id, allowance_key) VALUES (?, ?) ON CONFLICT DO NOTHING").bind(id).bind(key).execute(&mut *tx).await?;
        }
        // Removed triggers may own the aggregate reset time; a fresh read must
        // establish the remaining triggers' earliest reset rather than guessing.
        sqlx::query("UPDATE provider_allowance_suspensions SET earliest_reset_at = CASE WHEN EXISTS (SELECT value FROM json_each(triggered_keys) WHERE value NOT IN (SELECT allowance_key FROM provider_allowance_guards WHERE provider_id = ?)) THEN NULL ELSE earliest_reset_at END, triggered_keys = (SELECT json_group_array(value) FROM json_each(triggered_keys) WHERE value IN (SELECT allowance_key FROM provider_allowance_guards WHERE provider_id = ?)) WHERE provider_id = ?").bind(id).bind(id).bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE provider_allowance_suspensions SET suspended = FALSE, suspended_at = NULL, earliest_reset_at = NULL WHERE provider_id = ? AND json_array_length(triggered_keys) = 0").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn write_allowance_suspension(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
        state: &crate::db::models::AllowanceSuspensionState,
        expected_guarded_keys: &[String],
    ) -> anyhow::Result<bool> {
        let triggered_keys_json = serde_json::to_string(&state.triggered_keys)?;
        let guarded_keys_json = serde_json::to_string(expected_guarded_keys)?;
        let mut tx = self.pool.begin_write().await?;
        let result = sqlx::query(
            "INSERT INTO provider_allowance_suspensions (provider_id, suspended, suspended_at, triggered_keys, earliest_reset_at, evidence_completed_at)
             SELECT ?, ?, ?, ?, ?, ? FROM providers WHERE id = ? AND revision = ?
             AND ((? IS NULL AND NOT EXISTS (SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id))
               OR (? IS NOT NULL AND EXISTS (SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id AND status_version = ?)))
             AND NOT EXISTS (SELECT allowance_key FROM provider_allowance_guards WHERE provider_id = providers.id EXCEPT SELECT value FROM json_each(?))
             AND NOT EXISTS (SELECT value FROM json_each(?) EXCEPT SELECT allowance_key FROM provider_allowance_guards WHERE provider_id = providers.id)
             ON CONFLICT (provider_id) DO UPDATE SET suspended = excluded.suspended,
             suspended_at = CASE WHEN provider_allowance_suspensions.suspended AND excluded.suspended THEN provider_allowance_suspensions.suspended_at ELSE excluded.suspended_at END,
             triggered_keys = excluded.triggered_keys, earliest_reset_at = excluded.earliest_reset_at, evidence_completed_at = excluded.evidence_completed_at
             WHERE excluded.evidence_completed_at > provider_allowance_suspensions.evidence_completed_at")
            .bind(id).bind(state.suspended).bind(&state.suspended_at).bind(triggered_keys_json).bind(state.earliest_reset_at).bind(state.evidence_completed_at)
            .bind(id).bind(expected.provider_revision).bind(expected.oauth_status_version).bind(expected.oauth_status_version).bind(expected.oauth_status_version.unwrap_or(0))
            .bind(&guarded_keys_json).bind(&guarded_keys_json).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    async fn allowance_suspension(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::db::models::AllowanceSuspensionState>> {
        let row = sqlx::query_as::<_, (bool, Option<String>, String, Option<i64>, i64)>("SELECT suspended, suspended_at, triggered_keys, earliest_reset_at, evidence_completed_at FROM provider_allowance_suspensions WHERE provider_id = ?").bind(id).fetch_optional(&self.pool).await?;
        row.map(
            |(suspended, suspended_at, json, earliest_reset_at, evidence_completed_at)| {
                Ok(crate::db::models::AllowanceSuspensionState {
                    suspended,
                    suspended_at,
                    triggered_keys: serde_json::from_str(&json)?,
                    earliest_reset_at,
                    evidence_completed_at,
                })
            },
        )
        .transpose()
    }

    async fn list_allowance_suspensions(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<
        std::collections::HashMap<String, crate::db::models::AllowanceSuspensionState>,
    > {
        let mut states = std::collections::HashMap::with_capacity(provider_ids.len());
        if provider_ids.is_empty() {
            return Ok(states);
        }
        for chunk in provider_ids.chunks(400) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT provider_id, suspended, suspended_at, triggered_keys, earliest_reset_at, evidence_completed_at \
                 FROM provider_allowance_suspensions WHERE provider_id IN (",
            );
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(id);
            }
            separated.push_unseparated(")");
            let rows: Vec<(String, bool, Option<String>, String, Option<i64>, i64)> =
                query.build_query_as().fetch_all(&self.pool).await?;
            for (
                provider_id,
                suspended,
                suspended_at,
                json,
                earliest_reset_at,
                evidence_completed_at,
            ) in rows
            {
                states.insert(
                    provider_id,
                    crate::db::models::AllowanceSuspensionState {
                        suspended,
                        suspended_at,
                        triggered_keys: serde_json::from_str(&json)?,
                        earliest_reset_at,
                        evidence_completed_at,
                    },
                );
            }
        }
        Ok(states)
    }

    async fn allowance_suspended_provider_ids(
        &self,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT provider_id FROM provider_allowance_suspensions WHERE suspended = TRUE",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect())
    }

    async fn model_allowance_suspensions(
        &self,
    ) -> anyhow::Result<
        std::sync::Arc<std::collections::HashMap<String, std::collections::HashMap<String, i64>>>,
    > {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT provider_id, model_id, until_ms FROM provider_model_allowance_suspensions WHERE until_ms > ?",
        ).bind(chrono::Utc::now().timestamp_millis()).fetch_all(&self.pool).await?;
        let mut states =
            std::collections::HashMap::<String, std::collections::HashMap<String, i64>>::new();
        for (provider_id, model_id, until_ms) in rows {
            states
                .entry(provider_id)
                .or_default()
                .insert(model_id, until_ms);
        }
        Ok(std::sync::Arc::new(states))
    }

    async fn record_model_allowance_suspension(
        &self,
        provider_id: &str,
        model_id: &str,
        observed_at_micros: i64,
        until_ms: i64,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
            "INSERT INTO provider_model_allowance_suspensions (provider_id, model_id, observed_at_micros, until_ms) VALUES (?, ?, ?, ?) ON CONFLICT (provider_id, model_id) DO UPDATE SET observed_at_micros = MAX(provider_model_allowance_suspensions.observed_at_micros, excluded.observed_at_micros), until_ms = MAX(provider_model_allowance_suspensions.until_ms, excluded.until_ms)",
        ).bind(provider_id).bind(model_id).bind(observed_at_micros).bind(until_ms).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn allowance_credentials_current(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        connection_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        Ok(
            sqlx::query_scalar(crate::storage::sql::ALLOWANCE_CREDENTIALS_CURRENT)
                .bind(provider_id)
                .bind(expected.provider_revision)
                .bind(expected.oauth_status_version)
                .bind(connection_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn resume_model_allowance_suspensions(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        connection_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_write().await?;
        let result = sqlx::query(crate::storage::sql::RESUME_MODEL_ALLOWANCE)
            .bind(provider_id)
            .bind(expected.provider_revision)
            .bind(expected.oauth_status_version)
            .bind(connection_id)
            .bind(observed_through_micros)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    async fn clear_model_allowance_suspensions(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_write().await?;
        match model_id {
            Some(model_id) => {
                sqlx::query("DELETE FROM provider_model_allowance_suspensions WHERE provider_id = ? AND model_id = ? AND observed_at_micros <= ?")
                    .bind(provider_id).bind(model_id).bind(observed_through_micros).execute(&mut *tx).await?;
            }
            None => {
                sqlx::query("DELETE FROM provider_model_allowance_suspensions WHERE provider_id = ? AND observed_at_micros <= ?")
                    .bind(provider_id).bind(observed_through_micros).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn record_account_hold(
        &self,
        id: &str,
        evidence: &crate::db::models::ProviderAccountHoldEvidence,
    ) -> anyhow::Result<bool> {
        let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut tx = self.pool.begin_write().await?;
        let result = sqlx::query(
            "INSERT INTO provider_account_holds (
                 provider_id, held, reason, source_operation, account_label,
                 action_url, learn_more_url, held_at, updated_at,
                 evidence_revision, evidence_oauth_connection_id,
                 evidence_at_micros, cleared_at_micros
             )
             SELECT ?, TRUE, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0
             FROM providers
             WHERE id = ? AND revision = ?
               AND ((? IS NULL AND NOT EXISTS (
                       SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id))
                    OR (? IS NOT NULL AND EXISTS (
                       SELECT 1 FROM provider_oauth_credentials
                       WHERE provider_id = providers.id AND connection_id = ?)))
             ON CONFLICT (provider_id) DO UPDATE SET
                 held = TRUE,
                 reason = excluded.reason,
                 source_operation = excluded.source_operation,
                 account_label = COALESCE(excluded.account_label, provider_account_holds.account_label),
                 action_url = COALESCE(
                     excluded.action_url,
                     CASE WHEN provider_account_holds.held AND provider_account_holds.reason = excluded.reason
                          THEN provider_account_holds.action_url
                          ELSE NULL END
                 ),
                 learn_more_url = COALESCE(
                     excluded.learn_more_url,
                     CASE WHEN provider_account_holds.held AND provider_account_holds.reason = excluded.reason
                          THEN provider_account_holds.learn_more_url
                          ELSE NULL END
                 ),
                 held_at = CASE WHEN provider_account_holds.held
                                THEN COALESCE(provider_account_holds.held_at, excluded.held_at)
                                ELSE excluded.held_at END,
                 updated_at = excluded.updated_at,
                 evidence_revision = excluded.evidence_revision,
                 evidence_oauth_connection_id = excluded.evidence_oauth_connection_id,
                 evidence_at_micros = excluded.evidence_at_micros
             WHERE excluded.evidence_at_micros > provider_account_holds.cleared_at_micros
               AND excluded.evidence_at_micros >= provider_account_holds.evidence_at_micros
               AND (NOT provider_account_holds.held OR provider_account_holds.reason <> 'appeal_required'
                    OR excluded.reason = 'appeal_required')",
        )
        .bind(id)
        .bind(evidence.reason.as_str())
        .bind(&evidence.source_operation)
        .bind(&evidence.account_label)
        .bind(&evidence.action_url)
        .bind(&evidence.learn_more_url)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(evidence.provider_revision)
        .bind(&evidence.oauth_connection_id)
        .bind(evidence.started_at_micros)
        .bind(id)
        .bind(evidence.provider_revision)
        .bind(&evidence.oauth_connection_id)
        .bind(&evidence.oauth_connection_id)
        .bind(evidence.oauth_connection_id.as_deref().unwrap_or(""))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    async fn resolve_verified_account_hold(
        &self,
        id: &str,
        started_at_micros: i64,
    ) -> anyhow::Result<bool> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut tx = self.pool.begin_write().await?;
        let result = sqlx::query(
            "UPDATE provider_account_holds
             SET held = FALSE, reason = NULL, source_operation = NULL, account_label = NULL,
                 action_url = NULL, learn_more_url = NULL, held_at = NULL,
                 updated_at = ?, cleared_at_micros = MAX(cleared_at_micros, ?)
             WHERE provider_id = ? AND held AND reason <> 'appeal_required'
               AND evidence_at_micros < ?",
        )
        .bind(now)
        .bind(started_at_micros)
        .bind(id)
        .bind(started_at_micros)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    async fn clear_account_hold(&self, id: &str, cleared_at_micros: i64) -> anyhow::Result<bool> {
        let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut tx = self.pool.begin_write().await?;
        let was_held: bool = sqlx::query_scalar::<_, bool>(
            "SELECT held FROM provider_account_holds WHERE provider_id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(false);
        sqlx::query(
            "INSERT INTO provider_account_holds (
                 provider_id, held, reason, source_operation, account_label,
                 action_url, learn_more_url, held_at, updated_at,
                 evidence_revision, evidence_oauth_connection_id,
                 evidence_at_micros, cleared_at_micros
             )
             SELECT id, FALSE, NULL, NULL, NULL, NULL, NULL, NULL, ?, revision, NULL, 0, ?
             FROM providers WHERE id = ?
             ON CONFLICT (provider_id) DO UPDATE SET
                 held = FALSE,
                 reason = NULL,
                 source_operation = NULL,
                 account_label = NULL,
                 action_url = NULL,
                 learn_more_url = NULL,
                 held_at = NULL,
                 updated_at = excluded.updated_at,
                 cleared_at_micros = MAX(
                     provider_account_holds.cleared_at_micros,
                     provider_account_holds.evidence_at_micros,
                     excluded.cleared_at_micros
                 )",
        )
        .bind(&now_iso)
        .bind(cleared_at_micros)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(was_held)
    }

    async fn account_hold(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<crate::db::models::ProviderAccountHoldState>> {
        let row = sqlx::query_as::<
            _,
            (
                bool,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
                i64,
                Option<String>,
                i64,
                i64,
            ),
        >(
            "SELECT held, reason, source_operation, account_label, action_url, learn_more_url,
                    held_at, updated_at, evidence_revision, evidence_oauth_connection_id,
                    evidence_at_micros, cleared_at_micros
             FROM provider_account_holds
             WHERE provider_id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(
                held,
                reason,
                source_operation,
                account_label,
                action_url,
                learn_more_url,
                held_at,
                updated_at,
                evidence_revision,
                evidence_oauth_connection_id,
                evidence_at_micros,
                cleared_at_micros,
            )| {
                let parsed_reason = match reason.as_deref() {
                    Some(raw) => Some(
                        stravia_vendor_sdk::AccountHoldReason::parse(raw).ok_or_else(|| {
                            anyhow::anyhow!("invalid provider account hold reason `{raw}`")
                        })?,
                    ),
                    None => None,
                };
                Ok(crate::db::models::ProviderAccountHoldState {
                    held,
                    reason: parsed_reason,
                    source_operation,
                    account_label,
                    action_url,
                    learn_more_url,
                    held_at,
                    updated_at,
                    evidence_revision,
                    evidence_oauth_connection_id,
                    evidence_at_micros,
                    cleared_at_micros,
                })
            },
        )
        .transpose()
    }

    async fn list_account_holds(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<
        std::collections::HashMap<String, crate::db::models::ProviderAccountHoldState>,
    > {
        let mut states = std::collections::HashMap::with_capacity(provider_ids.len());
        if provider_ids.is_empty() {
            return Ok(states);
        }
        for chunk in provider_ids.chunks(400) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT provider_id, held, reason, source_operation, account_label, action_url, learn_more_url, \
                 held_at, updated_at, evidence_revision, evidence_oauth_connection_id, \
                 evidence_at_micros, cleared_at_micros \
                 FROM provider_account_holds WHERE provider_id IN (",
            );
            let mut separated = query.separated(", ");
            for id in chunk {
                separated.push_bind(id);
            }
            separated.push_unseparated(")");
            let rows: Vec<(
                String,
                bool,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
                i64,
                Option<String>,
                i64,
                i64,
            )> = query.build_query_as().fetch_all(&self.pool).await?;
            for (
                provider_id,
                held,
                reason,
                source_operation,
                account_label,
                action_url,
                learn_more_url,
                held_at,
                updated_at,
                evidence_revision,
                evidence_oauth_connection_id,
                evidence_at_micros,
                cleared_at_micros,
            ) in rows
            {
                let parsed_reason = match reason.as_deref() {
                    Some(raw) => Some(
                        stravia_vendor_sdk::AccountHoldReason::parse(raw).ok_or_else(|| {
                            anyhow::anyhow!("invalid provider account hold reason `{raw}`")
                        })?,
                    ),
                    None => None,
                };
                states.insert(
                    provider_id,
                    crate::db::models::ProviderAccountHoldState {
                        held,
                        reason: parsed_reason,
                        source_operation,
                        account_label,
                        action_url,
                        learn_more_url,
                        held_at,
                        updated_at,
                        evidence_revision,
                        evidence_oauth_connection_id,
                        evidence_at_micros,
                        cleared_at_micros,
                    },
                );
            }
        }
        Ok(states)
    }

    async fn account_held_provider_ids(&self) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT provider_id FROM provider_account_holds WHERE held = TRUE",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect())
    }

    async fn mark_credential_invalid(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
    ) -> anyhow::Result<bool> {
        // 条件写：凭据代际（providers.revision + OAuth status_version）未变
        // 才把拒绝证据归到当前凭据上，否则放弃标记。
        let mut tx = self.pool.begin_write().await?;
        let result = sqlx::query(
            "UPDATE providers
     SET credential_status = 'invalid',
         credential_invalid_at = COALESCE(credential_invalid_at, datetime('now')),
         revision = revision + 1
     WHERE id = ?
       AND revision = ?
       AND credential_status != 'invalid'
       AND ((? IS NULL AND NOT EXISTS (
               SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id))
            OR (? IS NOT NULL AND EXISTS (
               SELECT 1 FROM provider_oauth_credentials
               WHERE provider_id = providers.id AND status_version = ?)))",
        )
        .bind(id)
        .bind(expected.provider_revision)
        .bind(expected.oauth_status_version)
        .bind(expected.oauth_status_version)
        .bind(expected.oauth_status_version.unwrap_or(0))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    async fn clear_credential_invalid(&self, id: &str) -> anyhow::Result<()> {
        // 仅在失效时落写：周期性的 OAuth 主动刷新不应空转 revision，
        // 否则会让在途请求锁定的凭据代际无故过期、丢弃真实 401 证据。
        let mut tx = self.pool.begin_write().await?;
        sqlx::query(
    "UPDATE providers SET credential_status = 'ok', credential_invalid_at = NULL, revision = revision + 1 WHERE id = ? AND credential_status = 'invalid'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn credential_invalid_provider_ids(
        &self,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT id FROM providers WHERE credential_status = 'invalid'",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect())
    }
}

pub(super) fn normalize_provider_vendor(vendor: Option<&str>) -> Option<String> {
    vendor
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{ProviderCredentialVersion, UpsertOAuthCredential};
    use crate::storage::sqlite::oauth::SqliteOAuthCredentialStore;
    use crate::storage::traits::OAuthCredentialStore;

    async fn store() -> SqliteProviderStore {
        let pool = crate::test_support::migrated_sqlite_pool_unleased()
            .await
            .expect("SQLite pool");
        SqliteProviderStore {
            plugin_store: PluginStore::sqlite(pool.clone()),
            pool,
        }
    }

    #[tokio::test]
    async fn provider_deletion_revokes_all_vendor_scopes() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "volatile-delete").await;
        let other = create_provider(&store, "volatile-other").await;
        let volatile = crate::plugin::volatile_state::VolatileStore::for_installation(&provider.id);
        store.plugin_store.attach_volatile_store(volatile.clone());
        let read = volatile.read().await;
        let first = read
            .open("vendor-a", &provider.id, 1, 1, "cell".into())
            .expect("open first scope");
        let second = read
            .open("vendor-b", &provider.id, 2, 1, "cell".into())
            .expect("open second scope");
        let retained = read
            .open("vendor-a", &other.id, 1, 1, "cell".into())
            .expect("open retained scope");
        drop(read);

        store.delete(&provider.id).await?;

        assert!(first.load().await.is_err());
        assert!(second.load().await.is_err());
        assert!(retained.load().await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn failed_provider_deletion_preserves_volatile_scope() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "volatile-rollback").await;
        let volatile = crate::plugin::volatile_state::VolatileStore::for_installation(&provider.id);
        store.plugin_store.attach_volatile_store(volatile.clone());
        let read = volatile.read().await;
        let cell = read
            .open("vendor-a", &provider.id, 1, 1, "cell".into())
            .expect("open scope");
        drop(read);
        sqlx::query("CREATE TRIGGER prevent_provider_delete BEFORE DELETE ON providers BEGIN SELECT RAISE(ABORT, 'blocked'); END")
            .execute(&store.pool)
            .await?;

        assert!(store.delete(&provider.id).await.is_err());
        assert!(cell.load().await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn oauth_binding_generation() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "oauth-recovery").await;
        let oauth = SqliteOAuthCredentialStore {
            pool: store.pool.clone(),
        };
        crate::storage::traits::verify_oauth_binding_generation(&store, &oauth, &provider.id).await
    }

    #[tokio::test]
    async fn oauth_refresh_recovery_storage_contract() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "oauth-recovery").await;
        let oauth = SqliteOAuthCredentialStore {
            pool: store.pool.clone(),
        };
        crate::storage::traits::verify_oauth_refresh_recovery_storage_contract(&oauth, &provider.id)
            .await
    }

    #[tokio::test]
    async fn appeal_hold_storage_contract() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "appeal").await;
        crate::storage::traits::verify_appeal_hold_storage_contract(&store, provider).await
    }

    #[tokio::test]
    async fn model_allowance_suspension_storage_contract() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "model-suspension").await;
        let other = create_provider(&store, "model-suspension-other").await;
        let storage = crate::storage::SqliteStorage::from_pool(store.pool.clone());
        crate::storage::traits::verify_model_allowance_suspension_storage_contract(
            &store,
            &storage,
            &provider.id,
            &other.id,
        )
        .await
    }

    #[tokio::test]
    async fn allowance_suspension_storage_contract() -> anyhow::Result<()> {
        let store = store().await;
        let provider = create_provider(&store, "allowance").await;
        let oauth = SqliteOAuthCredentialStore {
            pool: store.pool.clone(),
        };
        crate::storage::traits::verify_allowance_storage_contract(&store, &oauth, provider).await
    }

    async fn create_provider(store: &SqliteProviderStore, name: &str) -> Provider {
        store
            .create(CreateProviderRecord {
                name: name.into(),
                vendor: Some("openai".into()),
                protocol: "openai-compatible".into(),
                base_url: "https://example.com".into(),
                preset_key: None,
                channel: None,
                models_source: None,
                static_models: None,
                api_key: "key".into(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await
            .expect("create provider")
    }

    #[tokio::test]
    async fn credential_invalid_marking_is_conditional_on_credential_generation() {
        let store = store().await;
        let provider = create_provider(&store, "p1").await;
        assert_eq!(provider.revision, 0);

        assert!(
            !store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision + 1,
                        oauth_status_version: None,
                    },
                )
                .await
                .expect("mark")
        );
        assert!(
            !store
                .get(&provider.id)
                .await
                .expect("get")
                .expect("provider")
                .credential_invalid()
        );

        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None,
                    },
                )
                .await
                .expect("mark")
        );
        let marked = store
            .get(&provider.id)
            .await
            .expect("get")
            .expect("provider");
        assert!(marked.credential_invalid());
        assert!(marked.credential_invalid_at.is_some());

        assert!(
            store
                .credential_invalid_provider_ids()
                .await
                .expect("ids")
                .contains(&provider.id)
        );
    }

    #[tokio::test]
    async fn credential_invalid_marking_requires_matching_oauth_version() {
        let store = store().await;
        let provider = create_provider(&store, "p1").await;
        let oauth = SqliteOAuthCredentialStore {
            pool: store.pool.clone(),
        };
        oauth
            .upsert(
                &provider.id,
                UpsertOAuthCredential {
                    driver_key: "driver".into(),
                    scheme: "authorization_code".into(),
                    access_token: "token".into(),
                    refresh_token: None,
                    expires_at: None,
                    resource_url: None,
                    subject_id: None,
                    scopes: None,
                    meta: None,
                },
            )
            .await
            .expect("upsert oauth");
        let status_version = oauth
            .get(&provider.id)
            .await
            .expect("get oauth")
            .expect("oauth")
            .status_version;

        // OAuth 行存在但证据声称无 OAuth → 不标记
        assert!(
            !store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None,
                    },
                )
                .await
                .expect("mark")
        );
        // OAuth 凭据版本已前进 → 旧证据不落库
        assert!(
            !store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: Some(status_version + 1),
                    },
                )
                .await
                .expect("mark")
        );
        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: Some(status_version),
                    },
                )
                .await
                .expect("mark")
        );
    }

    #[tokio::test]
    async fn credential_invalid_clears_only_on_credential_evidence() {
        let store = store().await;
        let provider = create_provider(&store, "p1").await;
        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None,
                    },
                )
                .await
                .expect("mark")
        );

        // 仅 is_enabled 写入不清除
        let updated = store
            .update(
                &provider.id,
                UpdateProvider {
                    is_enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("update");
        assert!(updated.credential_invalid());

        // 管理端全字段回填 + preserve 标志 → 仍保留
        let current = store
            .get(&provider.id)
            .await
            .expect("get")
            .expect("provider");
        let updated = store
            .update(
                &provider.id,
                UpdateProvider {
                    api_key: Some(current.api_key.clone()),
                    preserve_credential_status: true,
                    ..Default::default()
                },
            )
            .await
            .expect("update");
        assert!(updated.credential_invalid());

        // 凭据字段写入 → 恢复 ok
        let updated = store
            .update(
                &provider.id,
                UpdateProvider {
                    api_key: Some("rotated".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("update");
        assert!(!updated.credential_invalid());
        assert!(updated.credential_invalid_at.is_none());
    }

    #[tokio::test]
    async fn successful_test_result_clears_credential_invalid_only_with_credentials_verified() {
        let store = store().await;
        let provider = create_provider(&store, "p1").await;
        assert!(
            store
                .mark_credential_invalid(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: provider.revision,
                        oauth_status_version: None,
                    },
                )
                .await
                .expect("mark")
        );
        let invalid = store
            .get(&provider.id)
            .await
            .expect("get")
            .expect("provider");

        // Endpoint-only success records the probe but cannot clear credential evidence.
        assert!(
            store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: invalid.revision,
                        oauth_status_version: None,
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: false,
                    },
                )
                .await
                .expect("record endpoint-only")
        );
        let endpoint_only = store
            .get(&provider.id)
            .await
            .expect("get")
            .expect("provider");
        assert!(endpoint_only.credential_invalid());
        assert!(endpoint_only.credential_invalid_at.is_some());
        assert_eq!(endpoint_only.last_test_success, Some(true));

        assert!(
            store
                .record_test_result(
                    &provider.id,
                    ProviderCredentialVersion {
                        provider_revision: endpoint_only.revision,
                        oauth_status_version: None,
                    },
                    ProviderConnectionCheckWrite {
                        success: true,
                        credentials_verified: true,
                    },
                )
                .await
                .expect("record verified")
        );
        let recovered = store
            .get(&provider.id)
            .await
            .expect("get")
            .expect("provider");
        assert!(!recovered.credential_invalid());
        assert!(recovered.credential_invalid_at.is_none());
    }
}
