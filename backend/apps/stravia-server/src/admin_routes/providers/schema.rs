use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use stravia_api_contract::OffsetPage;
use utoipa::ToSchema;

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectionSource {
    Catalog {
        provider_id: String,
        channel_id: String,
        fingerprint: String,
        base_url_override: Option<String>,
    },
    Custom {
        vendor: String,
        channel: String,
        protocol: Option<String>,
        base_url: String,
        models_source: Option<String>,
        static_models: Option<String>,
    },
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectionCredential {
    ApiKey { value: String },
    SetupToken { value: String },
    Fields { values: BTreeMap<String, Value> },
    None,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewProvider {
    name: Option<String>,
    source: ConnectionSource,
    #[schema(nullable = false)]
    credential: Option<ConnectionCredential>,
    #[schema(nullable = false)]
    vendor_options: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    proxy_mode: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderPatch {
    name: Option<String>,
    vendor: Option<String>,
    protocol: Option<String>,
    base_url: Option<String>,
    preset_key: Option<String>,
    channel: Option<String>,
    models_source: Option<String>,
    static_models: Option<String>,
    api_key: Option<String>,
    auth_mode: Option<String>,
    proxy_mode: Option<String>,
    adapter_credentials: Option<BTreeMap<String, Value>>,
    vendor_options: Option<BTreeMap<String, Value>>,
    is_enabled: Option<bool>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CopyInput {
    #[schema(format = "uuid")]
    request_id: String,
    copy_targets: bool,
    session_id: Option<String>,
    input: NewProvider,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OAuthProviderPatch {
    session_id: String,
    input: ProviderPatch,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewOAuthProvider {
    session_id: String,
    input: NewProvider,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewInput {
    vendor_id: String,
    channel: String,
    provider_id: Option<String>,
    protocol: Option<String>,
    base_url: String,
    #[schema(nullable = false)]
    options: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    credentials: Option<BTreeMap<String, Value>>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckInput {
    configuration: Option<PreviewInput>,
    proxy_mode: Option<String>,
    authorization_id: Option<String>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CallbackMode {
    Auto,
    Manual,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionInput {
    vendor_id: String,
    channel: String,
    provider_id: Option<String>,
    protocol: Option<String>,
    base_url: String,
    #[schema(nullable = false)]
    options: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    credentials: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    proxy_mode: Option<String>,
    callback_mode: CallbackMode,
    locale: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RefreshInput {
    vendor_id: String,
    channel: String,
    provider_id: Option<String>,
    protocol: Option<String>,
    base_url: String,
    #[schema(nullable = false)]
    options: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    credentials: Option<BTreeMap<String, Value>>,
    #[schema(nullable = false)]
    proxy_mode: Option<String>,
    refresh_token: String,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompletionValue {
    CallbackUrl { value: String },
    Manual { value: String },
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletionInput {
    input: CompletionValue,
}

#[derive(Serialize, ToSchema)]
pub struct ManagedProvider {
    id: String,
    name: String,
    vendor: Option<String>,
    protocol: String,
    base_url: String,
    preset_key: Option<String>,
    channel: Option<String>,
    models_source: Option<String>,
    static_models: Option<String>,
    vendor_options: BTreeMap<String, Value>,
    auth_mode: String,
    proxy_mode: String,
    cost_basis: Value,
    last_test_success: Option<bool>,
    last_test_at: Option<String>,
    is_enabled: bool,
    credential_status: String,
    credential_invalid_at: Option<String>,
    created_at: String,
    updated_at: String,
    configured_credential_fields: Option<Vec<String>>,
    allowance_suspension: Option<Value>,
    account_hold: Option<Value>,
    model_allowance_suspension: Option<String>,
    cost_plan: Option<Value>,
    model_inventory: Option<Value>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionCommit {
    Committed,
    Partial,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionCommitted {
    Committed,
}

#[derive(Serialize, ToSchema)]
pub struct SavedConnection {
    provider: ManagedProvider,
    commit_state: ConnectionCommit,
    provider_id: String,
    session_id: String,
}

#[derive(Serialize, ToSchema)]
pub struct CopyReceipt {
    provider: ManagedProvider,
    published: bool,
    request_id: String,
    commit_state: ConnectionCommitted,
}

#[derive(Serialize, ToSchema)]
pub struct CopyStatus {
    provider: ManagedProvider,
    request_id: String,
    commit_state: ConnectionCommitted,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
pub struct ValidationProblem {
    field: Option<String>,
    code: String,
    message: BTreeMap<String, String>,
}

#[derive(Serialize, ToSchema)]
pub struct NetworkPermission {
    origin: String,
    configuration_field: Option<String>,
    connection_scoped: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ConfigurationPreview {
    base_url: String,
    issues: Vec<ValidationProblem>,
    network_permissions: Vec<NetworkPermission>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConnectionTest {
    Passed {
        verified: String,
        duration_ms: u64,
    },
    Failed {
        stage: String,
        code: String,
        field: Option<String>,
        upstream_status: Option<u16>,
        issues: Option<Vec<ValidationProblem>>,
    },
    Unsupported {
        code: String,
    },
}

#[derive(Serialize, ToSchema)]
pub struct VendorPluginIdentity {
    id: String,
    name: String,
}

#[derive(Serialize, ToSchema)]
pub struct VendorMetadata {
    provider_id: String,
    catalog_id: Option<String>,
    icon_svg: Option<String>,
    display_name: String,
    description: Option<String>,
    channels: Vec<Value>,
    capabilities: Vec<String>,
    config_fields: Vec<Value>,
    config_groups: Vec<Value>,
    network: Value,
    data_compat: Value,
    plugin: VendorPluginIdentity,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogChannelView {
    id: String,
    label: String,
    protocol: String,
    base_url: String,
    auth_mode: String,
    fingerprint: String,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogProviderView {
    id: String,
    catalog_id: Option<String>,
    name: String,
    documentation_url: Option<String>,
    npm: String,
    protocol: String,
    base_url: String,
    channels: Vec<CatalogChannelView>,
}

#[derive(Serialize, ToSchema)]
pub struct CanonicalModelView {
    id: String,
    name: String,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogModelView {
    id: String,
    name: String,
    status: Option<String>,
    release_date: Option<String>,
    capabilities: Option<Value>,
    limits: Option<Value>,
    cost: Option<Value>,
    reasoning_efforts: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogProviders {
    revision: String,
    generated_at: String,
    items: Vec<CatalogProviderView>,
    total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct CanonicalModels {
    revision: String,
    generated_at: String,
    items: Vec<CanonicalModelView>,
    total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct ChannelModels {
    revision: String,
    items: Vec<CatalogModelView>,
    total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogRefresh {
    revision: String,
    generated_at: String,
    provider_count: usize,
    model_count: usize,
    changed: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ChangeRecord {
    id: String,
    provider_id: String,
    provider_name: String,
    provider_deleted: bool,
    source: String,
    checked_at: String,
    outcome: String,
    initial_sync: bool,
    changes: Vec<Value>,
    error: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ModelChanges {
    items: Vec<ChangeRecord>,
    total: usize,
    next_cursor: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthConnection {
    provider_id: String,
    provider_name: String,
    driver_key: String,
    status: String,
    expires_at: Option<String>,
    resource_url: Option<String>,
    subject_id: Option<String>,
    last_error: Option<String>,
    updated_at: Option<String>,
    has_refresh_token: bool,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthInit {
    session_id: String,
    vendor_id: String,
    channel: String,
    flow: String,
    auth_url: Option<String>,
    user_code: Option<String>,
    manual_input: Option<Value>,
    callback_mode: CallbackMode,
    listener_state: String,
    listener_port: Option<u16>,
    redirect_uri: String,
    fallback_reason: Option<String>,
    expires_in: i64,
    interval: i32,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthReady {
    session_id: String,
    vendor_id: String,
    channel: String,
    status: String,
    expires_in: i64,
    resource_url: Option<String>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum OAuthStatus {
    Pending {
        vendor_id: String,
        channel: String,
        flow: String,
        auth_url: Option<String>,
        user_code: Option<String>,
        manual_input: Option<Value>,
        callback_mode: CallbackMode,
        listener_state: String,
        listener_port: Option<u16>,
        redirect_uri: String,
        fallback_reason: Option<String>,
        expires_in: i64,
        interval: i32,
        choice: Option<Value>,
        error_code: Option<String>,
        last_error: Option<String>,
    },
    Exchanging {
        expires_in: i64,
    },
    Ready {
        expires_in: i64,
        resource_url: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Serialize, ToSchema)]
pub struct ProvidersResult {
    #[schema(required)]
    data: OffsetPage<ManagedProvider>,
}

#[derive(Serialize, ToSchema)]
pub struct ManagedProviderResult {
    #[schema(required)]
    data: ManagedProvider,
}

#[derive(Serialize, ToSchema)]
pub struct ConfigurationPreviewResult {
    #[schema(required)]
    data: ConfigurationPreview,
}

#[derive(Serialize, ToSchema)]
pub struct SavedConnectionResult {
    #[schema(required)]
    data: SavedConnection,
}

#[derive(Serialize, ToSchema)]
pub struct CopyReceiptResult {
    #[schema(required)]
    data: CopyReceipt,
}

#[derive(Serialize, ToSchema)]
pub struct CopyStatusResult {
    #[schema(required)]
    data: CopyStatus,
}

#[derive(Serialize, ToSchema)]
pub struct ConnectionTestResult {
    #[schema(required)]
    data: ConnectionTest,
}

#[derive(Serialize, ToSchema)]
pub struct TestModelsResult {
    #[schema(required)]
    data: OffsetPage<String>,
}

#[derive(Serialize, ToSchema)]
pub struct VendorsResult {
    #[schema(required)]
    data: OffsetPage<VendorMetadata>,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogProvidersResult {
    #[schema(required)]
    data: CatalogProviders,
}

#[derive(Serialize, ToSchema)]
pub struct CanonicalModelsResult {
    #[schema(required)]
    data: CanonicalModels,
}

#[derive(Serialize, ToSchema)]
pub struct ChannelModelsResult {
    #[schema(required)]
    data: ChannelModels,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogRefreshResult {
    #[schema(required)]
    data: CatalogRefresh,
}

#[derive(Serialize, ToSchema)]
pub struct ModelChangesResult {
    #[schema(required)]
    data: ModelChanges,
}

#[derive(Serialize, ToSchema)]
pub struct ChangeRecordResult {
    #[schema(required)]
    data: ChangeRecord,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthConnectionResult {
    #[schema(required)]
    data: OAuthConnection,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthInitResult {
    #[schema(required)]
    data: OAuthInit,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthReadyResult {
    #[schema(required)]
    data: OAuthReady,
}

#[derive(Serialize, ToSchema)]
pub struct OAuthStatusResult {
    #[schema(required)]
    data: OAuthStatus,
}

#[derive(Serialize, ToSchema)]
pub struct CreatedOAuthConnection {
    provider: ManagedProvider,
    commit_state: ConnectionCommitted,
    provider_id: String,
    session_id: String,
}

#[derive(Serialize, ToSchema)]
pub struct CreatedOAuthResult {
    data: CreatedOAuthConnection,
}

// utoipa 对带内部标签的 enum 不传递 deny_unknown_fields；Option<T> 请求体还会
// 额外接受 null。仅修正本组输入，不能放宽校验或修改扩展的 schema。
pub(crate) fn complete_provider_schemas(doc: &mut utoipa::openapi::OpenApi) -> anyhow::Result<()> {
    use utoipa::openapi::{
        RefOr,
        schema::{AdditionalProperties, Schema},
    };
    let mut has_provider_operation = false;
    for (path, operation) in [
        ("/providers/{provider_id}/test", "provider_test"),
        (
            "/providers/{provider_id}/account-hold/resume",
            "provider_account_resume",
        ),
    ] {
        let Some(check) = doc
            .paths
            .paths
            .get_mut(path)
            .and_then(|item| item.post.as_mut())
            .filter(|op| op.operation_id.as_deref() == Some(operation))
        else {
            continue;
        };
        has_provider_operation = true;
        let Some(RefOr::T(body)) = check.request_body.as_mut() else {
            anyhow::bail!("missing request for {operation}")
        };
        body.required = None;
    }
    if !has_provider_operation {
        return Ok(());
    }
    let schemas = &mut doc
        .components
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("missing provider schemas"))?
        .schemas;
    for name in [
        "ConnectionSource",
        "ConnectionCredential",
        "CompletionValue",
    ] {
        let Some(RefOr::T(Schema::OneOf(variants))) = schemas.get_mut(name) else {
            anyhow::bail!("expected oneOf for {name}")
        };
        for variant in &mut variants.items {
            let RefOr::T(Schema::Object(object)) = variant else {
                anyhow::bail!("expected object variant for {name}")
            };
            object.additional_properties = Some(Box::new(AdditionalProperties::FreeForm(false)));
        }
    }
    Ok(())
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SelectionPolicy {
    Auto,
    ForceEnabled,
    ForceDisabled,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanBasis {
    None,
    Usage,
    Subscription,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanCurrency {
    Usd,
    Custom,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanPeriod {
    Month,
    Year,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncOutcome {
    Success,
    PartialSuccess,
    Failure,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncSource {
    AutomaticSync,
    ManualSync,
    ManualChange,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncPatch {
    automatic_sync: bool,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldResume {
    #[serde(default)]
    force: bool,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanPrice {
    amount: String,
    currency: PlanCurrency,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CostInput {
    basis: PlanBasis,
    period: Option<PlanPeriod>,
    price: Option<PlanPrice>,
}

#[derive(Serialize, ToSchema)]
pub struct CostPlan {
    id: String,
    provider_id: String,
    effective_from: i64,
    created_at: String,
    basis: PlanBasis,
    period: Option<PlanPeriod>,
    price: Option<PlanPrice>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AllowanceReset {
    grant_id: String,
    #[schema(format = "uuid")]
    request_id: String,
    #[serde(default)]
    retry: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelSyncSummary {
    added: usize,
    missing: usize,
    restored: usize,
    deprecated: usize,
    checked_at: String,
    source: SyncSource,
    record_id: Option<String>,
    deprecation_cleared: usize,
    specification_updated: usize,
    outcome: SyncOutcome,
    error: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelSyncState {
    automatic_sync: bool,
    in_progress: bool,
    pause_reason: Option<String>,
    last_check: Option<ProviderModelSyncSummary>,
    has_successful_sync: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelLimit {
    context: Option<u64>,
    /// Positive output token limit. Null or non-positive means unknown.
    output: Option<u32>,
}

/// Model metadata is open-ended; these are the shared token limits.
#[derive(Serialize, ToSchema)]
pub struct ProviderModelSpecification {
    limit: Option<ProviderModelLimit>,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, Value>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelChanges {
    #[serde(rename = "limit.context")]
    context: Option<u64>,
    /// Pin this field, or set null to pin an unknown limit. Restore sync to follow the source.
    #[serde(rename = "limit.output")]
    output: Option<u32>,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, Value>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelSummary {
    id: String,
    name: String,
    available: bool,
    route_purposes: Vec<String>,
    source_kind: String,
    snapshot_state: Value,
    selection_policy: SelectionPolicy,
    specification: ProviderModelSpecification,
    revision: i64,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderModelDetail {
    id: String,
    available: bool,
    route_purposes: Vec<String>,
    source_kind: String,
    snapshot_state: Value,
    pinned_fields: Vec<String>,
    restorable_fields: Vec<String>,
    selection_policy: SelectionPolicy,
    metadata: ProviderModelSpecification,
    thinking_level_map: Vec<Value>,
    extensions: Value,
    revision: i64,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize, ToSchema)]
pub struct PreparedProviderModel {
    id: String,
    snapshot_state: Value,
    metadata: ProviderModelSpecification,
    extensions: Value,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountHoldResumeStatus {
    Resumed,
    StillHeld,
    NotHeld,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAccountHoldResumeResult {
    provider_id: String,
    status: ProviderAccountHoldResumeStatus,
    forced: bool,
    #[schema(nullable = false)]
    probe: Option<String>,
    #[schema(nullable = false)]
    account_hold: Option<ProviderAccountHold>,
    #[schema(nullable = false)]
    message: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAccountHoldLinks {
    #[schema(nullable = false)]
    action_url: Option<String>,
    #[schema(nullable = false)]
    learn_more_url: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceSuspension {
    suspended_at: String,
    triggered_keys: Vec<String>,
    earliest_reset_at: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAccountHold {
    reason: String,
    #[schema(nullable = false)]
    source_operation: Option<String>,
    #[schema(nullable = false)]
    account_label: Option<String>,
    #[schema(nullable = false)]
    action_url: Option<String>,
    #[schema(nullable = false)]
    learn_more_url: Option<String>,
    held_at: String,
    updated_at: String,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceTarget {
    provider_id: String,
    provider_name: String,
    catalog_provider_id: String,
    channel: String,
    #[schema(nullable = false)]
    snapshot: Option<ProviderAllowanceSnapshot>,
    refreshing: bool,
    guard_supported: bool,
    suspension: Option<AllowanceSuspension>,
    #[schema(nullable = false)]
    account_hold: Option<ProviderAccountHold>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceGuardUpdate {
    keys: Vec<String>,
    target: ProviderAllowanceTarget,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceSnapshot {
    provider_id: String,
    provider_name: String,
    catalog_provider_id: String,
    channel: String,
    #[schema(nullable = false)]
    plan_label: Option<String>,
    #[schema(nullable = false)]
    account_label: Option<String>,
    #[schema(nullable = false)]
    billing: Option<ProviderAllowanceBilling>,
    #[schema(nullable = false)]
    resets: Option<ProviderAllowanceResets>,
    status: ProviderAllowanceStatus,
    allowances: Vec<Allowance>,
    models: Vec<ModelAllowance>,
    #[schema(nullable = false)]
    fetched_at: Option<String>,
    #[schema(nullable = false)]
    error: Option<ProviderAllowanceError>,
    guard_supported: bool,
    missing_guarded_keys: Vec<String>,
    suspension: Option<AllowanceSuspension>,
    #[schema(nullable = false)]
    account_hold: Option<ProviderAccountHold>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceResetResult {
    outcome: ProviderAllowanceResetOutcome,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceResetOutcome {
    Reset,
    AlreadyUsed,
    NotLimited,
    Cooldown,
    Ineligible,
    Unavailable,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceResets {
    remaining: u32,
    grants: Vec<ProviderAllowanceResetGrant>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceResetGrant {
    id: String,
    label: Option<String>,
    remaining: u32,
    expires_at: Option<i64>,
    usable: bool,
    unavailable_reason: Option<ProviderAllowanceResetUnavailableReason>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceResetUnavailableReason {
    Expired,
    NotStarted,
    Paused,
    NotLimited,
    Cooldown,
    Ineligible,
    Exhausted,
    Unavailable,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceStatus {
    Fresh,
    Stale,
    Error,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceBilling {
    kind: ProviderAllowanceBillingKind,
    #[schema(nullable = false)]
    period: Option<ProviderAllowanceBillingPeriod>,
    #[schema(nullable = false)]
    price: Option<ProviderAllowanceBillingPrice>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceBillingKind {
    Usage,
    Subscription,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceBillingPeriod {
    Month,
    Year,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceBillingPrice {
    amount: String,
    currency: String,
}

#[derive(Serialize, ToSchema)]
pub struct Allowance {
    guarded: bool,
    key: String,
    label: String,
    kind: AllowanceKind,
    #[schema(nullable = false)]
    used: Option<AllowanceAmount>,
    #[schema(nullable = false)]
    remaining: Option<AllowanceAmount>,
    #[schema(nullable = false)]
    limit: Option<AllowanceAmount>,
    #[schema(nullable = false)]
    used_percent: Option<f64>,
    #[schema(nullable = false)]
    window_seconds: Option<u64>,
    #[schema(nullable = false)]
    upstream_allowed: Option<bool>,
    #[schema(nullable = false)]
    blocked_by: Option<String>,
    #[schema(nullable = false)]
    reset_at: Option<i64>,
    #[schema(nullable = false)]
    condition: Option<AllowanceCondition>,
    forecast: ExhaustionForecast,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceCondition {
    Normal,
    Tight,
    Exhausted,
}

#[derive(Serialize, ToSchema)]
pub struct ExhaustionForecast {
    status: ExhaustionForecastStatus,
    #[schema(nullable = false)]
    projected_remaining_percent: Option<f64>,
    #[schema(nullable = false)]
    exhausts_at: Option<i64>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExhaustionForecastStatus {
    NoRisk,
    WillExhaust,

    Unknown,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceKind {
    QuotaWindow,
    RequestAllowance,
    Balance,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceAmount {
    value: f64,
    unit: String,
    #[schema(nullable = false)]
    currency: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ModelAllowance {
    model: String,
    allowances: Vec<Allowance>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceVerificationKind {
    Verify,
    Appeal,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceVerification {
    kind: ProviderAllowanceVerificationKind,
    #[schema(nullable = false)]
    url: Option<String>,
    #[schema(nullable = false)]
    learn_more_url: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderAllowanceError {
    category: ProviderAllowanceErrorCategory,
    message: String,
    #[schema(nullable = false)]
    verification: Option<ProviderAllowanceVerification>,
}

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAllowanceErrorCategory {
    VisibilityDisabled,
    NoData,
    PermissionDenied,
    Authentication,
    VerificationRequired,
    RateLimited,
    Timeout,
    UpstreamUnavailable,
    InvalidResponse,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderInventory {
    items: Vec<ProviderModelSummary>,
    total: usize,
    allowance_suspensions: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint_statuses:
        Option<BTreeMap<String, stravia_core::fingerprint::FingerprintStatusProjection>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_routing_holds: Option<BTreeMap<String, stravia_core::gateway::ModelRoutingHoldInfo>>,
}

#[derive(Serialize, ToSchema)]
pub struct UpstreamCapabilities {
    provider: String,
    model_id: String,
    context_window: u64,
    max_output_tokens: Option<u32>,
    embedding_length: Option<u64>,
    input_cost: Option<f64>,
    output_cost: Option<f64>,
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Inventory {
    data: ProviderInventory,
}

#[derive(Serialize, ToSchema)]
pub struct Detail {
    data: ProviderModelDetail,
}

#[derive(Serialize, ToSchema)]
pub struct SyncReport {
    data: ProviderModelSyncSummary,
}

#[derive(Serialize, ToSchema)]
pub struct SyncState {
    data: ProviderModelSyncState,
}

#[derive(Serialize, ToSchema)]
pub struct Prepared {
    data: PreparedProviderModel,
}

#[derive(Serialize, ToSchema)]
pub struct Capabilities {
    data: UpstreamCapabilities,
}

#[derive(Serialize, ToSchema)]
pub struct HoldLinks {
    data: ProviderAccountHoldLinks,
}

#[derive(Serialize, ToSchema)]
pub struct HoldStatus {
    data: ProviderAccountHoldResumeResult,
}

#[derive(Serialize, ToSchema)]
pub struct CostPlans {
    data: OffsetPage<CostPlan>,
}

#[derive(Serialize, ToSchema)]
pub struct CostPlanResult {
    data: CostPlan,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceList {
    data: OffsetPage<ProviderAllowanceTarget>,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceRead {
    data: Option<ProviderAllowanceSnapshot>,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceRefresh {
    data: ProviderAllowanceSnapshot,
}

#[derive(Serialize, ToSchema)]
pub struct AllowanceResetResult {
    data: ProviderAllowanceResetResult,
}

#[derive(Serialize, ToSchema)]
pub struct GuardResult {
    data: ProviderAllowanceGuardUpdate,
}
