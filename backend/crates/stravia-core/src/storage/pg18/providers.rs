use super::routing_availability::publish_availability_changed;
use super::*;
use crate::db::models::{
    AllowanceSuspensionState, CreateProviderRecord, Provider, ProviderAccountHoldState,
    ProviderCredentialVersion, UpdateProvider, UpsertOAuthCredential, is_valid_provider_auth_mode,
};
use crate::storage::{
    money::{self, ProviderWithBasis},
    traits::{ProviderConnectionCheckWrite, ProviderCostPlan, ProviderStore},
};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::HashMap;

fn micros(value: i64) -> anyhow::Result<DateTime<Utc>> {
    DateTime::from_timestamp_micros(value).context("invalid microsecond timestamp")
}
fn millis(value: i64) -> anyhow::Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(value).context("invalid millisecond timestamp")
}
fn iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}
fn object(raw: &str) -> anyhow::Result<serde_json::Value> {
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str(raw) {
        Ok(serde_json::Value::Null) => Ok(serde_json::json!({})),
        Ok(v @ serde_json::Value::Object(_)) => Ok(v),
        _ => anyhow::bail!("Provider configuration must be a JSON object"),
    }
}
fn normalize_provider_vendor(vendor: Option<&str>) -> Option<String> {
    vendor
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
}

macro_rules! provider_projection {
    ($suffix:literal) => {concat!("SELECT id, name, vendor, protocol, base_url, preset_key, channel, models_source, static_models, api_key, adapter_credentials::text, vendor_options::text, auth_mode, proxy_mode, rpm_limit, last_test_success,
         to_char(last_test_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS last_test_at, is_enabled, credential_status,
         to_char(credential_invalid_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS credential_invalid_at, revision,
         to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at,
         to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS updated_at,
         (SELECT basis FROM provider_cost_plans WHERE provider_id = providers.id ORDER BY effective_from DESC, id DESC LIMIT 1) AS latest_basis FROM providers ", $suffix)};
}
const SELECT_PROVIDER: &str = provider_projection!("WHERE id=$1");
const LIST_PROVIDERS: &str =
    provider_projection!("ORDER BY providers.created_at DESC, providers.id DESC");

pub(super) async fn lock_provider(
    conn: &mut Connection,
    id: &str,
) -> anyhow::Result<Option<Provider>> {
    sqlx::query("SELECT id FROM providers WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    sqlx::query_as::<_, ProviderWithBasis>(SELECT_PROVIDER)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_error)?
        .map(ProviderWithBasis::decode)
        .transpose()
}

impl Pg18DomainStore {
    pub async fn vendor_recovery_kinds(&self, id: &str) -> anyhow::Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT vendor_recovery_kinds FROM providers WHERE id=$1")
                .bind(id)
                .fetch_optional(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?
                .unwrap_or_default(),
        )
    }
    pub async fn replace_vendor_recovery_kinds(
        &self,
        id: &str,
        kinds: &[String],
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE providers SET vendor_recovery_kinds=ARRAY(SELECT DISTINCT k FROM unnest($2::text[]) k ORDER BY k) WHERE id=$1 RETURNING id").bind(id).bind(kinds).fetch_one(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(())
    }
    /// 写入已冻结金额的半开历史区间；重叠由数据库映射为 ExclusionViolation。
    pub async fn insert_provider_cost_plan(
        &self,
        plan: &ProviderCostPlan,
        effective_to: Option<i64>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            effective_to.is_none_or(|end| end > plan.effective_from),
            "invalid cost plan window"
        );
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id=$1 FOR UPDATE")
            .bind(&plan.provider_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        insert_plan(&mut tx, plan, effective_to).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }
}

pub(super) async fn insert_plan(
    tx: &mut Connection,
    plan: &ProviderCostPlan,
    effective_to: Option<i64>,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO provider_cost_plans(id,provider_id,effective_from,effective_to,basis,period,price_usd_nanos,price_custom_nanos,price_currency,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(&plan.id).bind(&plan.provider_id).bind(millis(plan.effective_from)?).bind(effective_to.map(millis).transpose()?).bind(money::cost_basis_str(plan.basis))
        .bind(plan.period.map(money::subscription_period_str)).bind(plan.price.as_ref().map(|p|p.usd_nanos)).bind(plan.price.as_ref().and_then(|p|p.custom_nanos))
        .bind(plan.price_currency.map(money::currency_kind_str)).bind(parse_utc(&plan.created_at)?).execute(tx).await.map_err(map_sqlx_error)?;
    Ok(())
}

pub(super) async fn insert_provider(tx: &mut Connection, input: &Provider) -> anyhow::Result<()> {
    let vendor = normalize_provider_vendor(input.vendor.as_deref());
    let models_source = input
        .models_source
        .as_deref()
        .filter(|v| !v.trim().is_empty());
    if !is_valid_provider_auth_mode(&input.auth_mode) {
        anyhow::bail!("unsupported provider auth_mode: {}", input.auth_mode);
    }
    sqlx::query(
    "INSERT INTO providers (id, name, vendor, protocol, base_url, preset_key, channel, models_source, static_models, api_key, adapter_credentials, vendor_options, auth_mode, proxy_mode, rpm_limit) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
            )
            .bind(&input.id)
            .bind(input.name.trim())
            .bind(vendor)
            .bind(input.protocol.trim())
            .bind(input.base_url.trim())
            .bind(&input.preset_key)
            .bind(&input.channel)
            .bind(models_source)
            .bind(&input.static_models)
            .bind(&input.api_key)
            .bind(object(&input.adapter_credentials)?)
            .bind(object(&input.vendor_options)?)
            .bind(&input.auth_mode)
            .bind(&input.proxy_mode)
            .bind(input.rpm_limit)
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;
    Ok(())
}

async fn clear_replaced_account_hold(
    tx: &mut Connection,
    id: &str,
    credentials_changed: bool,
) -> anyhow::Result<()> {
    let updated_at = Utc::now();
    let clear_time = Utc::now();
    sqlx::query(
                "UPDATE provider_account_holds
                 SET held = FALSE,
                     reason = NULL,
                     source_operation = NULL,
                     account_label = NULL,
                     action_url = NULL,
                     learn_more_url = NULL,
                     held_at = NULL,
                     updated_at = $1,
                     cleared_at = GREATEST(cleared_at, evidence_at, $2)
                 WHERE provider_id = $3 AND held
                   AND (reason <> 'appeal_required' OR $4 OR EXISTS (
                       SELECT 1 FROM provider_oauth_credentials AS oauth
                       WHERE oauth.provider_id = provider_account_holds.provider_id
                         AND oauth.connection_id IS DISTINCT FROM provider_account_holds.evidence_oauth_connection_id
                   ))",
            )
            .bind(updated_at)
            .bind(clear_time)
            .bind(id)
            .bind(credentials_changed)
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;

    Ok(())
}

// 调用方已锁定 Provider。兼容已有多窗口，只有实际解除活跃暂停才通知路由刷新。
async fn clear_model_windows(
    conn: &mut Connection,
    id: &str,
    model: Option<&str>,
    through: i64,
) -> anyhow::Result<bool> {
    let resumed: bool = sqlx::query_scalar(
        "WITH removed AS (
        DELETE FROM provider_allowance_suspensions WHERE provider_id=$1 AND model_id IN (
            SELECT model_id FROM provider_allowance_suspensions
            WHERE provider_id=$1 AND model_id IS NOT NULL AND ($2::text IS NULL OR model_id=$2)
            GROUP BY model_id HAVING max(evidence_at) <= $3
        ) RETURNING until_at
    ) SELECT EXISTS(SELECT 1 FROM removed WHERE until_at>statement_timestamp())",
    )
    .bind(id)
    .bind(model)
    .bind(micros(through)?)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx_error)?;
    if resumed {
        publish_availability_changed(conn).await?;
    }
    Ok(resumed)
}

#[async_trait]
impl ProviderStore for Pg18DomainStore {
    async fn list(&self) -> anyhow::Result<Vec<Provider>> {
        sqlx::query_as::<_, ProviderWithBasis>(LIST_PROVIDERS)
            .fetch_all(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
            .into_iter()
            .map(ProviderWithBasis::decode)
            .collect()
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Provider>> {
        sqlx::query_as::<_, ProviderWithBasis>(SELECT_PROVIDER)
            .bind(id)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
            .map(ProviderWithBasis::decode)
            .transpose()
    }

    async fn create(&self, input: CreateProviderRecord) -> anyhow::Result<Provider> {
        let id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::PRV,
        );
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        insert_provider(&mut tx, &input.into_provider(id.clone())).await?;
        let saved = sqlx::query_as::<_, ProviderWithBasis>(SELECT_PROVIDER)
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
            .decode()?;
        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn update(&self, id: &str, input: UpdateProvider) -> anyhow::Result<Provider> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let current = lock_provider(&mut tx, id)
            .await?
            .context("provider not found for update")?;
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
    "UPDATE providers SET name=$1, vendor=$2, protocol=$3, base_url=$4, preset_key=$5, channel=$6, models_source=$7, static_models=$8, api_key=$9, adapter_credentials=$10, vendor_options=$11, auth_mode=$12, proxy_mode=$13, is_enabled=$14, rpm_limit=CASE WHEN $18 THEN $19 ELSE rpm_limit END, updated_at=CURRENT_TIMESTAMP, revision=revision+1, credential_status = CASE WHEN $15 THEN 'ok' ELSE credential_status END, credential_invalid_at = CASE WHEN $16 THEN NULL ELSE credential_invalid_at END WHERE id=$17",
            )
            .bind(name.trim())
            .bind(vendor)
            .bind(protocol.trim())
            .bind(base_url.trim())
            .bind(preset_key)
            .bind(channel)
            .bind(models_source)
            .bind(static_models)
            .bind(api_key)
            .bind(object(&adapter_credentials)?)
            .bind(object(&vendor_options)?)
            .bind(auth_mode)
            .bind(proxy_mode)
            .bind(is_enabled)
            .bind(reset_credential_status)
            .bind(reset_credential_status)
            .bind(id)
            .bind(input.rpm_limit.is_some())
            .bind(input.rpm_limit.flatten())
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;
        if reset_credential_status {
            clear_replaced_account_hold(&mut tx, id, credentials_changed).await?;
        }
        let saved = sqlx::query_as::<_, ProviderWithBasis>(SELECT_PROVIDER)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
            .decode()?;
        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(saved)
    }

    async fn bind_oauth(
        &self,
        id: &str,
        expected_revision: i64,
        input: UpsertOAuthCredential,
    ) -> anyhow::Result<Provider> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result=sqlx::query("UPDATE providers SET auth_mode='oauth', api_key='', adapter_credentials='{}', credential_status='ok', credential_invalid_at=NULL, revision=revision+1, updated_at=CURRENT_TIMESTAMP WHERE id=$1 AND revision=$2").bind(id).bind(expected_revision).execute(&mut *tx).await.map_err(map_sqlx_error)?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "provider changed while binding authentication credentials"
        );
        super::oauth::write_oauth(&mut tx, id, input).await?;
        clear_replaced_account_hold(&mut tx, id, false).await?;
        let saved = sqlx::query_as::<_, ProviderWithBasis>(SELECT_PROVIDER)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?
            .decode()?;
        publish_availability_changed(&mut tx).await?;
        tx.commit()
            .await
            .map_err(map_sqlx_error)
            .context(crate::storage::traits::BindingCommitUnknown)?;
        Ok(saved)
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let provider =
            sqlx::query_scalar::<_, String>("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        if provider.is_none() {
            return Ok(());
        }
        super::routes::lock_bound_routes(&mut tx, id).await?;
        // 与 publish_revision 同序：先锁修订号，再锁正文。旧配置可能没有修订号，
        // 临时占位避免并发首次发布越过空行锁；未改正文时恢复缺省状态。
        let revision = crate::rpm::RpmConfig::revision_key();
        let inserted = sqlx::query(
            "INSERT INTO settings(name,value) VALUES ($1,'0') ON CONFLICT(name) DO NOTHING",
        )
        .bind(&revision)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        .rows_affected()
            == 1;
        let prior: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE name=$1 FOR UPDATE")
                .bind(&revision)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        let setting =
            sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE name=$1 FOR UPDATE")
                .bind(crate::rpm::SETTINGS_KEY)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        if let Some(next) = crate::rpm::RpmConfig::without_provider(setting.as_deref(), id)? {
            let version = prior
                .parse::<u64>()?
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("revision overflow"))?;
            sqlx::query("UPDATE settings SET value=CASE WHEN name=$1 THEN $2 ELSE $3 END, updated_at=CURRENT_TIMESTAMP WHERE name IN ($1,$4)")
                .bind(&revision).bind(version.to_string()).bind(next).bind(crate::rpm::SETTINGS_KEY)
                .execute(&mut *tx).await.map_err(map_sqlx_error)?;
        } else if inserted {
            sqlx::query("DELETE FROM settings WHERE name=$1")
                .bind(&revision)
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        }

        // 对齐 RouteConfig::orphaned_by_provider_removal。先删除受影响的孤立路由，
        // 由外键级联移除停用目标；Worker 的 provider_id 为 NULL。
        sqlx::query(
            "DELETE FROM models
             WHERE id IN (SELECT model_id FROM model_backends WHERE provider_id = $1)
               AND NOT EXISTS (
                   SELECT 1 FROM model_backends
                   WHERE model_id = models.id AND enabled AND provider_id IS DISTINCT FROM $1
               )",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        sqlx::query("DELETE FROM model_backends WHERE provider_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;

        // 删除不移除历史，先关闭订阅再以同一边界写入 usage。
        sqlx::query("WITH closed AS (
            UPDATE provider_cost_plans SET effective_to=GREATEST(now(),effective_from+interval '1 millisecond')
            WHERE provider_id=$1 AND effective_to IS NULL AND basis='subscription' RETURNING effective_to)
            INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis) SELECT $2,$1,effective_to,'usage' FROM closed")
            .bind(id).bind(stravia_runtime_contract::identifier::new_type_id(stravia_runtime_contract::identifier::prefix::PRV)).execute(&mut *tx).await.map_err(map_sqlx_error)?;
        sqlx::query("DELETE FROM providers WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;

        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn exists_by_name(&self, name: &str, exclude_id: Option<&str>) -> anyhow::Result<bool> {
        let row = if let Some(exclude_id) = exclude_id {
            sqlx::query_scalar::<_, String>(
        "SELECT id FROM providers WHERE lower(trim(name)) = lower(trim($1)) AND id != $2 LIMIT 1",
                    )
                    .bind(name)
                    .bind(exclude_id)
                    .fetch_optional(self.pool.primary())
                    .await.map_err(map_sqlx_error)?
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM providers WHERE lower(trim(name)) = lower(trim($1)) LIMIT 1",
            )
            .bind(name)
            .fetch_optional(self.pool.primary())
            .await
            .map_err(map_sqlx_error)?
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
        // 在事务内锁定 provider 与 OAuth 凭据行，防止与 OAuth 刷新/替换并发交叉。
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let provider_revision: Option<i64> =
            sqlx::query_scalar("SELECT revision FROM providers WHERE id = $1 FOR UPDATE")
                .bind(provider_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        if provider_revision != Some(expected.provider_revision) {
            return Ok(false);
        }
        let oauth_version: Option<i32> = sqlx::query_scalar(
            "SELECT status_version FROM provider_oauth_credentials WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(provider_id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        if oauth_version != expected.oauth_status_version {
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE providers
     SET last_test_success = $1,
         last_test_at = CURRENT_TIMESTAMP,
         credential_status = CASE WHEN $2 AND $3 THEN 'ok' ELSE credential_status END,
         credential_invalid_at = CASE WHEN $4 AND $5 THEN NULL ELSE credential_invalid_at END,
         revision = revision + 1
     WHERE id = $6",
        )
        .bind(result.success)
        .bind(result.success)
        .bind(result.credentials_verified)
        .bind(result.success)
        .bind(result.credentials_verified)
        .bind(provider_id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if updated.rows_affected() == 1 && result.success && result.credentials_verified {
            let updated_at = Utc::now();
            let clear_time = Utc::now();
            sqlx::query(
                "UPDATE provider_account_holds
                 SET held = FALSE,
                     reason = NULL,
                     source_operation = NULL,
                     account_label = NULL,
                     action_url = NULL,
                     learn_more_url = NULL,
                     held_at = NULL,
                     updated_at = $1,
                     cleared_at = GREATEST(cleared_at, evidence_at, $2)
                 WHERE provider_id = $3 AND held AND reason <> 'appeal_required'",
            )
            .bind(updated_at)
            .bind(clear_time)
            .bind(provider_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(updated.rows_affected() == 1)
    }

    async fn guarded_allowance_keys(&self, id: &str) -> anyhow::Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT guarded_allowance_keys FROM providers WHERE id=$1")
                .bind(id)
                .fetch_optional(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?
                .unwrap_or_default(),
        )
    }
    async fn list_guarded_allowance_keys(
        &self,
        provider_ids: &[String],
    ) -> anyhow::Result<HashMap<String, Vec<String>>> {
        if provider_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query_as::<_, (String, Vec<String>)>(
            "SELECT id, guarded_allowance_keys FROM providers
             WHERE id = ANY($1::text[]) AND cardinality(guarded_allowance_keys) > 0",
        )
        .bind(provider_ids)
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?;
        Ok(rows
            .into_iter()
            .map(|(id, mut keys)| {
                keys.sort_unstable();
                keys.dedup();
                (id, keys)
            })
            .collect())
    }
    async fn replace_guarded_allowance_keys(
        &self,
        id: &str,
        keys: &[String],
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let provider =
            sqlx::query_scalar::<_, String>("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx_error)?;
        anyhow::ensure!(provider.is_some(), "provider not found");
        let mut keys = keys.to_vec();
        keys.sort();
        keys.dedup();
        sqlx::query("UPDATE providers SET guarded_allowance_keys=$2 WHERE id=$1")
            .bind(id)
            .bind(&keys)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        sqlx::query("UPDATE provider_allowance_suspensions SET earliest_reset_at=NULL,
           triggered_keys=ARRAY(SELECT k FROM unnest(triggered_keys) k WHERE k=ANY($2)),
           suspended=triggered_keys && $2, suspended_at=CASE WHEN triggered_keys && $2 THEN suspended_at END,
           effective_range=CASE WHEN triggered_keys && $2 THEN effective_range END
           WHERE provider_id=$1 AND model_id IS NULL AND upper_inf(effective_range) AND NOT triggered_keys <@ $2")
           .bind(id).bind(&keys).execute(&mut *tx).await.map_err(map_sqlx_error)?;
        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }
    async fn write_allowance_suspension(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
        state: &crate::db::models::AllowanceSuspensionState,
        expected_guarded_keys: &[String],
    ) -> anyhow::Result<bool> {
        // Lock before taking the decision snapshot, so concurrent guard edits and
        // credential changes cannot invalidate this statement's predicate.
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        sqlx::query(
            "SELECT provider_id FROM provider_oauth_credentials WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let evidence = micros(state.evidence_completed_at)?;
        let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM providers p LEFT JOIN provider_oauth_credentials o ON p.id=o.provider_id
          WHERE p.id=$1 AND p.revision=$2 AND o.status_version IS NOT DISTINCT FROM $3
          AND guarded_allowance_keys <@ $4 AND guarded_allowance_keys @> $4
          AND NOT EXISTS (SELECT 1 FROM provider_allowance_suspensions WHERE provider_id=$1 AND model_id IS NULL AND evidence_at >= $5))")
          .bind(id).bind(expected.provider_revision).bind(expected.oauth_status_version).bind(expected_guarded_keys).bind(evidence).fetch_one(&mut *tx).await.map_err(map_sqlx_error)?;
        if !valid {
            return Ok(false);
        }
        let previous:Option<DateTime<Utc>>=sqlx::query_scalar("DELETE FROM provider_allowance_suspensions WHERE provider_id=$1 AND model_id IS NULL AND (NOT suspended OR upper_inf(effective_range)) RETURNING suspended_at").bind(id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?.flatten();
        let start = if state.suspended {
            previous.or(state
                .suspended_at
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .map(parse_utc)
                .transpose()?)
        } else {
            None
        };
        sqlx::query("INSERT INTO provider_allowance_suspensions(provider_id,suspended,suspended_at,triggered_keys,earliest_reset_at,evidence_at,effective_range)
        VALUES ($1,$2,$3,$4,$5,$6,CASE WHEN $2 THEN tstzrange(LEAST(COALESCE($3,$6),clock_timestamp()),NULL,'[)') END)")
        .bind(id).bind(state.suspended).bind(start).bind(&state.triggered_keys).bind(state.earliest_reset_at.map(millis).transpose()?).bind(evidence).execute(&mut *tx).await.map_err(map_sqlx_error)?;
        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(true)
    }
    async fn allowance_suspension(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<AllowanceSuspensionState>> {
        Ok(self
            .list_allowance_suspensions(&[id.to_owned()])
            .await?
            .remove(id))
    }
    async fn list_allowance_suspensions(
        &self,
        ids: &[String],
    ) -> anyhow::Result<HashMap<String, AllowanceSuspensionState>> {
        let rows=sqlx::query_as::<_,(String,bool,Option<DateTime<Utc>>,Vec<String>,Option<DateTime<Utc>>,DateTime<Utc>)>("SELECT provider_id,suspended,suspended_at,triggered_keys,earliest_reset_at,evidence_at FROM provider_allowance_suspensions WHERE provider_id=ANY($1) AND model_id IS NULL AND (NOT suspended OR upper_inf(effective_range))").bind(ids).fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
        Ok(rows
            .into_iter()
            .map(|(id, suspended, start, triggered_keys, reset, evidence)| {
                (
                    id,
                    AllowanceSuspensionState {
                        suspended,
                        suspended_at: start.map(iso),
                        triggered_keys,
                        earliest_reset_at: reset.map(|t| t.timestamp_millis()),
                        evidence_completed_at: evidence.timestamp_micros(),
                    },
                )
            })
            .collect())
    }
    async fn allowance_suspended_provider_ids(
        &self,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT provider_id FROM provider_allowance_suspensions WHERE model_id IS NULL AND suspended AND upper_inf(effective_range)",
        )
        .fetch_all(self.pool.primary())
        .await.map_err(map_sqlx_error)?
        .into_iter()
        .collect())
    }

    async fn model_allowance_suspensions(
        &self,
    ) -> anyhow::Result<
        std::sync::Arc<std::collections::HashMap<String, std::collections::HashMap<String, i64>>>,
    > {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT provider_id,model_id,(extract(epoch FROM max(until_at))*1000)::bigint FROM provider_allowance_suspensions WHERE model_id IS NOT NULL AND until_at>now() GROUP BY provider_id,model_id").fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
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
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id=$1 FOR UPDATE")
            .bind(provider_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let observed = micros(observed_at_micros)?;
        let until = millis(until_ms)?;
        // 与 v1 单行水位一致：即使区间不相交，也分别保留最新证据与最迟截止时间。
        // 零延迟或上游时钟偏移的过期证据仍需保存；最小非空区间不延长实际截止时间。
        sqlx::query(
            "WITH previous AS (
                 DELETE FROM provider_allowance_suspensions WHERE provider_id=$1 AND model_id=$2
                 RETURNING evidence_at, until_at
             ), merged AS (
                 SELECT greatest($3,max(evidence_at)) AS evidence, greatest($4,max(until_at)) AS deadline FROM previous
             )
             INSERT INTO provider_allowance_suspensions(provider_id,model_id,evidence_at,until_at,effective_range)
             SELECT $1,$2,evidence,deadline,tstzrange(least(evidence,clock_timestamp(),deadline-interval '1 microsecond'),deadline,'[)') FROM merged",
        )
        .bind(provider_id).bind(model_id).bind(observed).bind(until)
        .execute(&mut *tx).await.map_err(map_sqlx_error)?;
        publish_availability_changed(&mut tx).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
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
                .fetch_one(self.pool.primary())
                .await
                .map_err(map_sqlx_error)?,
        )
    }

    async fn resume_model_allowance_suspensions(
        &self,
        provider_id: &str,
        expected: ProviderCredentialVersion,
        connection_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(provider_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        sqlx::query(
            "SELECT provider_id FROM provider_oauth_credentials WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(provider_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let valid: bool = sqlx::query_scalar(crate::storage::sql::ALLOWANCE_CREDENTIALS_CURRENT)
            .bind(provider_id)
            .bind(expected.provider_revision)
            .bind(expected.oauth_status_version)
            .bind(connection_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        if !valid {
            return Ok(false);
        }
        let resumed =
            clear_model_windows(&mut tx, provider_id, None, observed_through_micros).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(resumed)
    }

    async fn clear_model_allowance_suspensions(
        &self,
        provider_id: &str,
        model_id: Option<&str>,
        observed_through_micros: i64,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id=$1 FOR UPDATE")
            .bind(provider_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        clear_model_windows(&mut tx, provider_id, model_id, observed_through_micros).await?;
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }
    async fn record_account_hold(
        &self,
        id: &str,
        evidence: &crate::db::models::ProviderAccountHoldEvidence,
    ) -> anyhow::Result<bool> {
        let updated_at = Utc::now();
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        sqlx::query(
            "SELECT provider_id FROM provider_oauth_credentials WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let result = sqlx::query(
            "INSERT INTO provider_account_holds (
                 provider_id, held, reason, source_operation, account_label,
                 action_url, learn_more_url, held_at, updated_at,
                 evidence_revision, evidence_oauth_connection_id,
                 evidence_at, cleared_at
             )
             SELECT $1, TRUE, $2, $3, $4, $5, $6, $7, $7, $8, $9, $10, NULL
             FROM providers
             WHERE id = $1 AND revision = $8
               AND (($9::text IS NULL AND NOT EXISTS (
                       SELECT 1 FROM provider_oauth_credentials WHERE provider_id = providers.id))
                    OR ($9::text IS NOT NULL AND EXISTS (
                       SELECT 1 FROM provider_oauth_credentials
                       WHERE provider_id = providers.id AND connection_id = $9)))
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
                 evidence_at = excluded.evidence_at
             WHERE excluded.evidence_at > COALESCE(provider_account_holds.cleared_at,'epoch')
               AND excluded.evidence_at >= COALESCE(provider_account_holds.evidence_at,'epoch')
               AND (NOT provider_account_holds.held OR provider_account_holds.reason <> 'appeal_required'
                    OR excluded.reason = 'appeal_required')",
        )
        .bind(id)
        .bind(evidence.reason.as_str())
        .bind(&evidence.source_operation)
        .bind(&evidence.account_label)
        .bind(&evidence.action_url)
        .bind(&evidence.learn_more_url)
        .bind(updated_at)
        .bind(evidence.provider_revision)
        .bind(&evidence.oauth_connection_id)
        .bind(micros(evidence.started_at_micros)?)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        if result.rows_affected() == 1 {
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn resolve_verified_account_hold(
        &self,
        id: &str,
        started_at_micros: i64,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let now = Utc::now();
        let result = sqlx::query(
            "UPDATE provider_account_holds
             SET held = FALSE, reason = NULL, source_operation = NULL, account_label = NULL,
                 action_url = NULL, learn_more_url = NULL, held_at = NULL,
                 updated_at = $1, cleared_at = GREATEST(cleared_at, $2)
             WHERE provider_id = $3 AND held AND reason <> 'appeal_required'
               AND evidence_at < $2",
        )
        .bind(now)
        .bind(micros(started_at_micros)?)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if result.rows_affected() == 1 {
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn clear_account_hold(&self, id: &str, cleared_at_micros: i64) -> anyhow::Result<bool> {
        let updated_at = Utc::now();
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        sqlx::query("SELECT id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
        let was_held: bool = sqlx::query_scalar::<_, bool>(
            "SELECT held FROM provider_account_holds WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?
        .unwrap_or(false);
        sqlx::query(
            "INSERT INTO provider_account_holds (
                 provider_id, held, reason, source_operation, account_label,
                 action_url, learn_more_url, held_at, updated_at,
                 evidence_revision, evidence_oauth_connection_id,
                 evidence_at, cleared_at
             )
             SELECT id, FALSE, NULL, NULL, NULL, NULL, NULL, NULL, $1, revision, NULL, NULL, $2
             FROM providers WHERE id = $3
             ON CONFLICT (provider_id) DO UPDATE SET
                 held = FALSE,
                 reason = NULL,
                 source_operation = NULL,
                 account_label = NULL,
                 action_url = NULL,
                 learn_more_url = NULL,
                 held_at = NULL,
                 updated_at = excluded.updated_at,
                 cleared_at = GREATEST(
                     provider_account_holds.cleared_at,
                     provider_account_holds.evidence_at,
                     excluded.cleared_at
                 )",
        )
        .bind(updated_at)
        .bind(micros(cleared_at_micros)?)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        if was_held {
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(was_held)
    }

    async fn account_hold(&self, id: &str) -> anyhow::Result<Option<ProviderAccountHoldState>> {
        Ok(self.list_account_holds(&[id.to_owned()]).await?.remove(id))
    }
    async fn list_account_holds(
        &self,
        ids: &[String],
    ) -> anyhow::Result<HashMap<String, ProviderAccountHoldState>> {
        let mut states = HashMap::new();
        let rows=sqlx::query_as::<_,(String,bool,Option<String>,Option<String>,Option<String>,Option<String>,Option<String>,Option<DateTime<Utc>>,DateTime<Utc>,i64,Option<String>,Option<DateTime<Utc>>,Option<DateTime<Utc>>)>("SELECT provider_id,held,reason,source_operation,account_label,action_url,learn_more_url,held_at,updated_at,evidence_revision,evidence_oauth_connection_id,evidence_at,cleared_at FROM provider_account_holds WHERE provider_id=ANY($1)").bind(ids).fetch_all(self.pool.primary()).await.map_err(map_sqlx_error)?;
        for (
            id,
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
            evidence,
            cleared,
        ) in rows
        {
            let reason = reason
                .map(|r| {
                    stravia_vendor_sdk::AccountHoldReason::parse(&r)
                        .context("invalid account hold reason")
                })
                .transpose()?;
            states.insert(
                id,
                ProviderAccountHoldState {
                    held,
                    reason,
                    source_operation,
                    account_label,
                    action_url,
                    learn_more_url,
                    held_at: held_at.map(iso),
                    updated_at: iso(updated_at),
                    evidence_revision,
                    evidence_oauth_connection_id,
                    evidence_at_micros: evidence.map_or(0, |t| t.timestamp_micros()),
                    cleared_at_micros: cleared.map_or(0, |t| t.timestamp_micros()),
                },
            );
        }
        Ok(states)
    }
    async fn account_held_provider_ids(&self) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT provider_id FROM provider_account_holds WHERE held = TRUE",
        )
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        .into_iter()
        .collect())
    }

    async fn mark_credential_invalid(
        &self,
        id: &str,
        expected: ProviderCredentialVersion,
    ) -> anyhow::Result<bool> {
        // 条件写：事务内锁定 provider 与 OAuth 凭据行，校验代际未变才标记失效。
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT revision, credential_status FROM providers WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let Some((provider_revision, credential_status)) = row else {
            return Ok(false);
        };
        if provider_revision != expected.provider_revision || credential_status == "invalid" {
            return Ok(false);
        }
        let oauth_version: Option<i32> = sqlx::query_scalar(
            "SELECT status_version FROM provider_oauth_credentials WHERE provider_id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?;
        if oauth_version != expected.oauth_status_version {
            return Ok(false);
        }
        let transition=sqlx::query_as::<_,(String,String,i64,i64)>("UPDATE providers SET credential_status='invalid',credential_invalid_at=COALESCE(credential_invalid_at,now()),revision=revision+1 WHERE id=$1 AND credential_status='ok' RETURNING OLD.credential_status,NEW.credential_status,OLD.revision,NEW.revision")
        .bind(id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
        if transition.is_some() {
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(transition.is_some_and(|(old, new, revision, next)| old != new && next > revision))
    }
    async fn clear_credential_invalid(&self, id: &str) -> anyhow::Result<()> {
        // 仅在失效时落写：周期性的 OAuth 主动刷新不应空转 revision，
        // 否则会让在途请求锁定的凭据代际无故过期、丢弃真实 401 证据。
        let mut tx = self.pool.primary().begin().await.map_err(map_sqlx_error)?;
        let result = sqlx::query(
    "UPDATE providers SET credential_status = 'ok', credential_invalid_at = NULL, revision = revision + 1 WHERE id = $1 AND credential_status = 'invalid'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;
        if result.rows_affected() == 1 {
            publish_availability_changed(&mut tx).await?;
        }
        tx.commit().await.map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn credential_invalid_provider_ids(
        &self,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT id FROM providers WHERE credential_status = 'invalid'",
        )
        .fetch_all(self.pool.primary())
        .await
        .map_err(map_sqlx_error)?
        .into_iter()
        .collect())
    }
}
