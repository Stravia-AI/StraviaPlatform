use super::*;
use serde::Serialize;
use serde_json::{Value, json};
use stravia_admin::{GatewayAdminExt, settings::PublishError};
use utoipa::ToSchema;
media_operations! { "settings";
    get_setting, "settings_get", "system_settings", "settings", "get", Read, Direct, false;
    set_setting, "settings_update", "system_settings", "settings", "update", Write + ManageSecurity, Confirm, false;
    get_system_proxy, "settings_system_proxy", "system_settings", "settings", "system-proxy", Read, Direct, false;
    probe_outbound_proxy, "settings_probe", "system_settings", "settings", "probe", Read, Direct, false;
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ProxyView {
    id: String,
    name: String,
    url: String,
    has_credentials: bool,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ProxyChange {
    id: String,
    name: String,
    url: String,
    #[serde(default)]
    keep_credentials: bool,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ProxyList<T> {
    proxies: Vec<T>,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct CompressionOptions {
    enabled: bool,
    tool_results_static: bool,
    budget_watermark: bool,
    min_source_bytes: u64,
    max_edge: u32,
    jpeg_quality: u8,
    trigger_total_bytes: u64,
    target_total_bytes: u64,
    keep_recent_turns: u32,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct BucketView {
    endpoint: String,
    region: String,
    bucket: String,
    #[schema(required)]
    credentials_expires_at: Option<i64>,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct BucketChange {
    endpoint: String,
    region: String,
    bucket: String,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    session_token: Option<String>,
    credentials_expires_at: Option<i64>,
}
macro_rules! artifact_options {
    ($name:ident,$bucket:ident) => {
        #[derive(Serialize, Deserialize, ToSchema)]
        #[serde(deny_unknown_fields)]
        struct $name {
            client_base_url: String,
            external_signed_downloads: bool,
            worker_s3_presigned_downloads: bool,
            #[schema(required)]
            #[serde(deserialize_with = "Option::deserialize")]
            file_public_base_url: Option<String>,
            #[schema(required)]
            #[serde(deserialize_with = "Option::deserialize")]
            s3: Option<$bucket>,
            image_compression: CompressionOptions,
        }
    };
}
artifact_options!(ArtifactView, BucketView);
artifact_options!(ArtifactChange, BucketChange);
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct RpmDestination {
    provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker_engine_id: Option<String>,
    model: String,
    #[schema(required)]
    #[serde(deserialize_with = "Option::deserialize")]
    rpm_limit: Option<i32>,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct RpmOptions {
    preferred_wait_ms: u64,
    total_wait_ms: u64,
    queue_capacity: usize,
    destinations: Vec<RpmDestination>,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ToolDisplay {
    Auto,
    Off,
}
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(
    tag = "key",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum SettingValue<P, B> {
    OutboundProxy(ProxyList<P>),
    ArtifactSettings(B),
    RpmAdmission(RpmOptions),
    UpdateProxyMode(String),
    PlatformToolDisplay(ToolDisplay),
    LogRetentionDays(u32),
    ReversibleRedactionEnabled(bool),
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SettingChange {
    revision: u64,
    setting: SettingValue<ProxyChange, ArtifactChange>,
}
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SettingSnapshot {
    revision: u64,
    setting: SettingValue<ProxyView, ArtifactView>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ProbeInput {
    proxy_mode: Option<String>,
    url: Option<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProxySystem {
    source: String,
    #[schema(required)]
    detected_url: Option<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProbeGroup {
    ip: String,
    #[schema(required)]
    country_code: Option<String>,
    services: Vec<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProbeResult {
    groups: Vec<ProbeGroup>,
    failed_services: Vec<String>,
    total_services: usize,
    probed_at: String,
}

pub(super) fn failure(e: anyhow::Error) -> axum::response::Response {
    match e.downcast_ref::<PublishError>() {
        Some(PublishError::Conflict) => media_write_error("CONFIG_CONFLICT").unwrap(),
        Some(PublishError::Committed) => media_write_error("OPERATION_COMMITTED").unwrap(),
        Some(PublishError::Read | PublishError::Unknown) => {
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({"code":"invalid_input","error":"Invalid settings request."})),
        )
            .into_response(),
    }
}
fn safe_url(value: &mut Value) {
    if let Value::String(text) = value {
        // 保留无路径的原始地址；URL 序列化自动补的 / 不是用户输入。
        let bare_origin = text
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.contains('/'));
        web_output::project_url(text);
        if bare_origin && text.ends_with('/') {
            text.pop();
        }
    }
}
async fn snapshot(gw: &Gateway, key: &str) -> anyhow::Result<SettingSnapshot> {
    let admin = gw.admin();
    let revision = admin.setting_revision(key).await?;
    let raw = admin.get_setting(key).await?;
    let value = match key {
        "outbound_proxy" => {
            let config: stravia_core::outbound_proxy::OutboundProxySettings =
                serde_json::from_str(raw.as_deref().unwrap_or_default())?;
            let mut proxies = vec![];
            for entry in config.proxies {
                let original = url::Url::parse(&entry.url)?;
                let has_credentials =
                    !original.username().is_empty() || original.password().is_some();
                let url = web_output::public_url(&entry.url)
                    .ok_or_else(|| anyhow::anyhow!("invalid proxy"))?;
                proxies.push(ProxyView {
                    id: entry.id,
                    name: entry.name,
                    url: url.to_string(),
                    has_credentials,
                });
            }
            json!({"proxies":proxies})
        }
        "artifact_settings" => {
            let mut value =
                serde_json::to_value(Gateway::parse_artifact_settings(raw.as_deref())?)?;
            safe_url(&mut value["client_base_url"]);
            safe_url(&mut value["file_public_base_url"]);
            if let Some(bucket) = value["s3"].as_object_mut() {
                for field in ["access_key_id", "secret_access_key", "session_token"] {
                    bucket.remove(field);
                }
                if let Some(url) = bucket.get_mut("endpoint") {
                    safe_url(url);
                }
            }
            value
        }
        "rpm_admission" => serde_json::from_str(raw.as_deref().unwrap_or_default())?,
        "log_retention_days" => json!(
            raw.map(|v| v.parse::<u32>())
                .transpose()?
                .unwrap_or_else(|| gw.retention().days())
        ),
        "reversible_redaction_enabled" => json!(raw.as_deref() == Some("true")),
        _ => json!(raw),
    };
    anyhow::ensure!(
        admin.setting_revision(key).await? == revision,
        PublishError::Conflict
    );
    Ok(SettingSnapshot {
        revision,
        setting: serde_json::from_value(json!({"key":key,"value":value}))?,
    })
}
#[utoipa::path(get,path="/settings/{key}",operation_id="settings_get",summary="settings get",tag="settings",params(("key"=String,Path)),
 responses((status=200,description="settings get",body=super::media_schema::MediaData<SettingSnapshot>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_setting(
    State(gw): State<Gateway>,
    Path(key): Path<String>,
    uri: axum::extract::OriginalUri,
) -> impl IntoResponse {
    if !uri.path().ends_with(&format!("/{key}")) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match snapshot(&gw, &key).await {
        Ok(value) => Json(json!({"data":value})).into_response(),
        Err(e) => failure(e),
    }
}
async fn save(gw: &Gateway, key: &str, body: SettingChange) -> anyhow::Result<SettingSnapshot> {
    let admin = gw.admin();
    let mut input = serde_json::to_value(body.setting)?;
    anyhow::ensure!(input["key"] == key, "setting key mismatch");
    anyhow::ensure!(
        admin.setting_revision(key).await? == body.revision,
        PublishError::Conflict
    );
    let mut value = input["value"].take();
    if key == "outbound_proxy" {
        let previous = stravia_core::outbound_proxy::OutboundProxySettings::from_setting(
            admin.get_setting(key).await?.as_deref(),
        )?;
        for entry in value["proxies"].as_array_mut().unwrap() {
            if entry.as_object_mut().unwrap().remove("keep_credentials") == Some(json!(true)) {
                let old = previous
                    .find(entry["id"].as_str().unwrap())
                    .ok_or_else(|| anyhow::anyhow!("proxy missing"))?;
                let public = web_output::public_url(&old.url)
                    .ok_or_else(|| anyhow::anyhow!("invalid proxy"))?;
                anyhow::ensure!(
                    Some(public.as_str()) == entry["url"].as_str(),
                    "proxy changed"
                );
                entry["url"] = json!(old.url);
            }
        }
    }
    if key == "artifact_settings"
        && !value["s3"].is_null()
        && value["s3"]["secret_access_key"].is_null()
    {
        let mut previous =
            Gateway::parse_artifact_settings(admin.get_setting(key).await?.as_deref())?;
        let old = previous
            .s3
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing credentials"))?;
        let bucket = &mut value["s3"];
        // 用原凭据校验未净化的输入。仅对存储原文做安全投影，不能抹掉输入中的非法部分。
        let submitted = serde_json::from_value(bucket["endpoint"].take())?;
        let original = std::mem::replace(&mut old.endpoint, submitted);
        previous.validate()?;
        let old = previous.s3.unwrap();
        let mut projected = json!(original);
        safe_url(&mut projected);
        anyhow::ensure!(
            (old.endpoint == original || projected == old.endpoint)
                && bucket["bucket"] == old.bucket
                && bucket["region"] == old.region
                && bucket["session_token"].is_null()
                && bucket["access_key_id"].is_null(),
            "bucket changed"
        );
        bucket["endpoint"] = Value::String(original);
        bucket["access_key_id"] = Value::String(old.access_key_id);
        bucket["secret_access_key"] = Value::String(old.secret_access_key);
        bucket["session_token"] = old.session_token.into();
    }
    let raw = match value {
        Value::String(v) => v,
        v => v.to_string(),
    };
    admin.compare_setting(key, &raw, body.revision).await?;
    snapshot(gw, key)
        .await
        .map_err(|_| PublishError::Committed.into())
}
#[utoipa::path(put,path="/settings/{key}",operation_id="settings_update",summary="settings update",tag="settings",params(("key"=String,Path)),request_body=SettingChange,
 responses((status=200,description="settings update",body=super::media_schema::MediaData<SettingSnapshot>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn set_setting(
    State(gw): State<Gateway>,
    Path(key): Path<String>,
    uri: axum::extract::OriginalUri,
    Json(body): Json<SettingChange>,
) -> impl IntoResponse {
    if !uri.path().ends_with(&format!("/{key}")) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match save(&gw, &key, body).await {
        Ok(value) => Json(json!({"data":value})).into_response(),
        Err(e) => failure(e),
    }
}
#[utoipa::path(get,path="/settings/outbound-proxy/system",operation_id="settings_system_proxy",summary="settings system proxy",tag="settings",
 responses((status=200,description="settings system proxy",body=super::media_schema::MediaData<ProxySystem>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_system_proxy(State(gw): State<Gateway>) -> impl IntoResponse {
    let mut data = json!(gw.admin().describe_system_proxy());
    safe_url(&mut data["detected_url"]);
    Json(json!({"data":data}))
}
#[utoipa::path(post,path="/settings/outbound-proxy/probe",operation_id="settings_probe",summary="settings probe",tag="settings",request_body=ProbeInput,
 responses((status=200,description="settings probe",body=super::media_schema::MediaData<ProbeResult>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn probe_outbound_proxy(
    State(gw): State<Gateway>,
    Json(body): Json<ProbeInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .probe_outbound_proxy(stravia_core::outbound_proxy::ProxyIpProbeRequest {
            url: body.url,
            proxy_mode: body.proxy_mode,
        })
        .await
    {
        Ok(value) => Json(json!({"data":value})).into_response(),
        Err(e) => failure(e),
    }
}
mod extensions {
    use super::*;
    media_operations! { "system-settings";
        list_loaded_extensions, "system_extensions", "system_settings", "system", "extensions", Read, Direct, false;
    }
    #[allow(dead_code)]
    #[derive(ToSchema)]
    #[serde(tag = "capability", rename_all = "snake_case", deny_unknown_fields)]
    enum LoadedExtension {
        VendorPlugin {
            id: String,
            version: String,
            source: String,
            status: String,
        },
        ProtocolEndpoint {
            id: String,
        },
    }
    #[allow(dead_code)]
    #[derive(ToSchema)]
    #[serde(deny_unknown_fields)]
    struct ExtensionList {
        data: Vec<LoadedExtension>,
    }
    #[utoipa::path(get,path="/system/extensions",operation_id="system_extensions",summary="system extensions",tag="system",
 responses((status=200,description="system extensions",body=ExtensionList),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
    pub(super) async fn list_loaded_extensions(State(gw): State<Gateway>) -> impl IntoResponse {
        match gw.admin().list_loaded_extensions().await {
            Ok(v) => Json(serde_json::json!({ "data": v })).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
pub(super) use extensions::{MEDIA_IDS as EXTENSIONS, media_registry as extension_registry};
