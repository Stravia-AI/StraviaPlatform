//! HTTP 投影独立于数据库模型：金额是显示货币的十进制字符串。
use serde::Serialize;
use stravia_api_contract::OffsetPage;
use utoipa::ToSchema;

#[derive(Serialize, serde::Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResetSchedule {
    Monthly {
        #[schema(minimum = 1, maximum = 31)]
        day: u8,
        time: String,
        timezone: String,
    },
    IntervalDays {
        #[schema(minimum = 1, maximum = 36500)]
        days: u32,
        first_reset_date: String,
        time: String,
        timezone: String,
    },
}

#[derive(Serialize, ToSchema)]
pub struct Spend {
    spent: String,
    #[schema(required)]
    reset_at: Option<String>,
    #[schema(required)]
    next_reset_at: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectView {
    id: String,
    icon: String,
    name: String,
    description: String,
    is_default: bool,
    is_enabled: bool,
    #[schema(required)]
    rpm_limit: Option<i32>,
    #[schema(required)]
    spend_limit: Option<String>,
    #[schema(required)]
    spend_available: Option<String>,
    #[schema(required)]
    spend_reset_policy: Option<ResetSchedule>,
    spend: Spend,
    allow_all_models: bool,
    model_ids: Vec<String>,
    feature_overrides: std::collections::BTreeMap<String, serde_json::Value>,
    api_key_count: i64,
    created_at: String,
    updated_at: String,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    name: String,
    #[schema(nullable = false)]
    icon: Option<String>,
    #[schema(nullable = false)]
    description: Option<String>,
    is_enabled: Option<bool>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    allow_all_models: Option<bool>,
    #[schema(nullable = false)]
    model_ids: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectPatch {
    name: Option<String>,
    #[schema(nullable = false)]
    icon: Option<String>,
    description: Option<String>,
    is_enabled: Option<bool>,
    rpm_limit: Option<i32>,
    spend_limit: Option<String>,
    spend_reset_policy: Option<ResetSchedule>,
    allow_all_models: Option<bool>,
    model_ids: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectResult {
    data: ProjectView,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectsResult {
    data: OffsetPage<ProjectView>,
}
#[derive(Serialize, ToSchema)]
pub struct SpendResult {
    data: Spend,
}
#[derive(Serialize, ToSchema)]
pub struct ProjectDeleted {
    ok: bool,
}
