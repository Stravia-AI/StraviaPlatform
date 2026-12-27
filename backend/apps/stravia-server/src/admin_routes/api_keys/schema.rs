use super::super::projects::schema::{ResetSchedule, Spend};
use serde::{Deserialize, Serialize};
use stravia_api_contract::OffsetPage;
use utoipa::ToSchema;
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    Personal,
    Shared,
}
#[derive(Serialize, ToSchema)]
pub struct KeyPreview {
    id: String,
    key_preview: String,
    ownership: Ownership,
    #[schema(required)]
    owner_user_id: Option<String>,
    name: String,
    project_id: String,
    project_name: String,
    is_enabled: bool,
    spend: Spend,
    #[schema(required)]
    spend_available: Option<String>,
    #[schema(required)]
    rpm_limit: Option<i32>,
    #[schema(required)]
    spend_limit: Option<String>,
    #[schema(required)]
    spend_reset_policy: Option<ResetSchedule>,
    transparent_injection_enabled: bool,
    history_recall_enabled: bool,
    #[schema(required)]
    expires_at: Option<String>,
    created_at: String,
    updated_at: String,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewApiKey {
    name: String,
    key: Option<String>,
    project_id: Option<String>,
    #[schema(nullable = false)]
    ownership: Option<Ownership>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    #[schema(nullable = false)]
    transparent_injection_enabled: Option<bool>,
    #[schema(nullable = false)]
    history_recall_enabled: Option<bool>,
    expires_at: Option<String>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyPatch {
    #[schema(nullable = false)]
    name: Option<String>,
    #[schema(nullable = false)]
    is_enabled: Option<bool>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    #[schema(nullable = false)]
    transparent_injection_enabled: Option<bool>,
    #[schema(nullable = false)]
    history_recall_enabled: Option<bool>,
    expires_at: Option<String>,
}
#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RotateKey {
    pub key: String,
}
#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RebindKey {
    pub project_id: String,
}
#[derive(Serialize, ToSchema)]
pub struct IssuedKey {
    #[serde(flatten)]
    preview: KeyPreview,
    key: String,
}
#[derive(Serialize, ToSchema)]
pub struct IssuedKeyResult {
    data: IssuedKey,
}
#[derive(Serialize, ToSchema)]
pub struct KeyResult {
    data: KeyPreview,
}
#[derive(Serialize, ToSchema)]
pub struct KeyListResult {
    data: OffsetPage<KeyPreview>,
}
#[derive(Serialize, ToSchema)]
pub struct SecretResult {
    data: RotateKey,
}
#[derive(Serialize, ToSchema)]
pub struct KeyDeleted {
    pub(super) ok: bool,
}
