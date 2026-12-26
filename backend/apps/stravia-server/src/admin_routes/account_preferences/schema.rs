use super::super::projects::schema::{ResetSchedule, Spend};
use serde::Serialize;
use utoipa::ToSchema;
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreferenceTheme {
    System,
    Light,
    Dark,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreferencePalette {
    Steel,
    Sky,
    Teal,
    Emerald,
    Amber,
    Coral,
    Rose,
    Iris,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreferenceLocale {
    #[serde(rename = "en-US")]
    English,
    #[serde(rename = "zh-CN")]
    Chinese,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreferenceScale {
    International,
    Chinese,
}
#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreferenceBackground {
    Winter,
    None,
    Custom,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrencyView {
    symbol: String,
    usd_rate: String,
    first_rate: String,
    configured_at: String,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrencyData {
    #[schema(required)]
    custom: Option<CurrencyView>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrencySavedData {
    custom: CurrencyView,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrencyResult {
    data: CurrencyData,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrencySaved {
    data: CurrencySavedData,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserSpendPatch {
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserSpendView {
    user_id: String,
    can_manage: bool,
    #[schema(required)]
    spend_limit: Option<String>,
    #[schema(required)]
    spend_available: Option<String>,
    #[schema(required)]
    spend_reset_policy: Option<ResetSchedule>,
    spend: Spend,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserSpendResult {
    data: UserSpendView,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserRpmData {
    #[schema(required)]
    rpm_limit: Option<i32>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UserRpmResult {
    data: UserRpmData,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpendPreviewData {
    next_reset_at: String,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpendPreviewResult {
    data: SpendPreviewData,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundMetadata {
    revision: String,
    name: String,
    position: i16,
    highlight: u8,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundUpload {
    mime: String,
    data: String,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundValue {
    revision: String,
    name: String,
    position: i16,
    highlight: u8,
    #[schema(nullable = false)]
    image: Option<BackgroundUpload>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundChange {
    #[schema(required)]
    previous: Option<String>,
    #[schema(required)]
    value: Option<BackgroundValue>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferencesPatch {
    owner: String,
    #[schema(nullable = false)]
    theme: Option<PreferenceTheme>,
    #[schema(nullable = false)]
    palette: Option<PreferencePalette>,
    #[schema(nullable = false)]
    locale: Option<PreferenceLocale>,
    #[schema(nullable = false)]
    number_scale: Option<PreferenceScale>,
    #[schema(nullable = false)]
    background: Option<PreferenceBackground>,
    #[schema(nullable = false)]
    experimental: Option<bool>,
    #[schema(nullable = false)]
    custom: Option<BackgroundChange>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferencesView {
    owner: String,
    #[schema(required)]
    theme: Option<PreferenceTheme>,
    #[schema(required)]
    palette: Option<PreferencePalette>,
    #[schema(required)]
    locale: Option<PreferenceLocale>,
    #[schema(required)]
    number_scale: Option<PreferenceScale>,
    #[schema(required)]
    background: Option<PreferenceBackground>,
    #[schema(required)]
    experimental: Option<bool>,
    #[schema(required)]
    custom: Option<BackgroundMetadata>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferencesResult {
    data: PreferencesView,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreferencesSaved {
    ok: bool,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundView {
    owner: String,
    revision: String,
    mime: String,
    data: String,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackgroundResult {
    #[schema(required)]
    data: Option<BackgroundView>,
}
