use axum::http::StatusCode;
use stravia_admin::GatewayAdminExt;
use stravia_admin::updates::{UpdateChannel, UpdateCheckMode};

use super::*;

media_operations! { "updates";
    get_updates, "updates_get", "system_settings", "updates", "get", Read, Direct, false;
    get_update_notes, "updates_notes", "system_settings", "updates", "notes", Read, Direct, false;
    check_updates, "updates_check", "system_settings", "updates", "check", Write + ManageSecurity, Confirm, false;
    set_update_channel, "updates_channel", "system_settings", "updates", "channel", Write + ManageSecurity, Confirm, false;
    set_skipped_update_version, "updates_skipped_version", "system_settings", "updates", "skipped-version", Write + ManageSecurity, Confirm, false;
}
use serde_json::json;
use utoipa::ToSchema;
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "kebab-case")]
enum ProductChannel {
    Release,
    Beta,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "kebab-case")]
enum ProductCheck {
    Idle,
    UpToDate,
    Available,
    Error,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(rename_all = "snake_case")]
enum ProductMode {
    Automatic,
    Manual,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProductStatus {
    revision: u64,
    current_version: String,
    channel: ProductChannel,
    check_status: ProductCheck,
    #[schema(required)]
    last_success_at: Option<String>,
    #[schema(required)]
    last_failure: Option<ProductFailure>,
    #[schema(required)]
    available_update: Option<ProductOffer>,
    skipped: bool,
    download_supported: bool,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProductFailure {
    code: String,
    message: String,
    attempted_at: String,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProductOffer {
    notes: Option<String>,
    version: String,
    published_at: String,
    release_url: String,
    manifest_url: String,
    download_available: bool,
    #[schema(required)]
    download_error: Option<String>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProductNotes {
    current_version: String,
    #[schema(required)]
    target_version: Option<String>,
    channel: ProductChannel,
    entries: Vec<ProductEntry>,
}
#[allow(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
struct ProductEntry {
    version: String,
    tag_name: String,
    prerelease: bool,
    published_at: String,
    release_url: String,
    format: String,
    default_locale: String,
    locales: std::collections::BTreeMap<String, String>,
}
async fn status(gw: &Gateway, write: bool) -> axum::response::Response {
    let admin = gw.admin();
    let snapshot = async {
        let revision = admin.update_revision().await?;
        let mut data = json!(admin.get_update_status().await?);
        anyhow::ensure!(
            revision == admin.update_revision().await?,
            stravia_admin::settings::PublishError::Conflict
        );
        data["revision"] = json!(revision);
        if !data["last_failure"].is_null() {
            data["last_failure"]["message"] = json!("Update check failed.");
        }
        if let Some(offer) = data["available_update"].as_object_mut() {
            for field in ["release_url", "manifest_url"] {
                if let Some(serde_json::Value::String(url)) = offer.get_mut(field) {
                    web_output::project_url(url);
                }
            }
            if offer.get("download_error").is_some_and(|v| !v.is_null()) {
                offer.insert("download_error".into(), json!("Download unavailable."));
            }
        }
        web_output::scrub_public(&mut data);
        Ok::<_, anyhow::Error>(Json(json!({"data":data})).into_response())
    }
    .await;
    match snapshot {
        Ok(response) => response,
        Err(_) if write => {
            settings::failure(stravia_admin::settings::PublishError::Committed.into())
        }
        Err(e) => settings::failure(e),
    }
}
#[utoipa::path(get,path="/updates",operation_id="updates_get",summary="updates get",tag="updates",
 responses((status=200,description="updates get",body=super::media_schema::MediaData<ProductStatus>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_updates(State(gw): State<Gateway>) -> impl IntoResponse {
    status(&gw, false).await
}
#[derive(Deserialize)]
pub(super) struct UpdateNotesQuery {
    version: Option<String>,
}

#[utoipa::path(get,path="/updates/notes",operation_id="updates_notes",
    extensions(("x-stravia-domain-errors" = json!(crate::operations::notes_errors()))),
    summary="updates notes",tag="updates",params(("version"=Option<String>,Query)),
 responses((status=200,description="updates notes",body=super::media_schema::MediaData<ProductNotes>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn get_update_notes(
    State(gw): State<Gateway>,
    Query(query): Query<UpdateNotesQuery>,
) -> impl IntoResponse {
    match gw
        .admin()
        .get_update_release_notes(query.version.as_deref())
        .await
    {
        Ok(notes) => notes_response(notes),
        Err(error) => {
            let status = match error.code {
                "UPDATE_VERSION_INVALID" => StatusCode::BAD_REQUEST,
                "UPDATE_NOTES_UNAVAILABLE" => StatusCode::NOT_FOUND,
                "UPDATE_CHECK_DISABLED" | "UPDATE_SOURCE_INVALID" => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::BAD_GATEWAY,
            };
            (
                status,
                Json(serde_json::json!({
                    "code": error.code,
                    "error": "Release notes unavailable.",
                })),
            )
                .into_response()
        }
    }
}

fn notes_response(
    mut notes: stravia_admin::updates::UpdateReleaseNotes,
) -> axum::response::Response {
    for entry in &mut notes.entries {
        web_output::project_url(&mut entry.release_url);
    }
    media_response(notes)
}

#[tokio::test]
async fn update_readback_failure_preserves_commit() -> anyhow::Result<()> {
    use tower::ServiceExt;
    let dir = tempfile::tempdir()?;
    let gw = super::tests::memory_gateway(dir.path()).await?;
    gw.storage()
        .settings()
        .set("product_update_channel", "broken")
        .await?;
    let app = axum::Router::new()
        .route(
            "/updates/channel",
            axum::routing::put(move || async move { status(&gw, true).await }),
        )
        .layer(axum::middleware::from_fn(
            crate::operations::normalize_failure,
        ));
    let response = app
        .oneshot(axum::http::Request::put("/updates/channel").body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(response.status(), 500);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["commit_state"], "committed");
    assert_eq!(body["code"], "OPERATION_COMMITTED");
    assert_eq!(body["retryable"], false);
    Ok(())
}

#[tokio::test]
async fn cached_notes_preserve_localized_text_but_hide_signed_links() {
    let markdown = "Support Bearer token forwarding. See https://docs.example.test/guide#usage";
    let notes = serde_json::from_value(json!({
        "current_version":"1.0.0", "target_version":"2.0.0", "channel":"release",
        "entries":[{"tag_name":"v2.0.0", "version":"2.0.0", "prerelease":false,
            "published_at":"2025-01-01T00:00:00Z", "format":"markdown", "default_locale":"en",
            "release_url":"https://updates.example.test/v2?sig=placeholder",
            "locales":{"en":markdown,"zh-CN":"https://example.test/?next=%3Fcode%3Dplaceholder"}}]
    }))
    .unwrap();
    let bytes = axum::body::to_bytes(notes_response(notes).into_body(), usize::MAX)
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let entry = &result["data"]["entries"][0];
    assert_eq!(entry["release_url"], "https://updates.example.test/v2");
    assert_eq!(entry["locales"]["en"], markdown);
    assert_eq!(entry["locales"]["zh-CN"], "[redacted]");
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct CheckUpdatesBody {
    revision: u64,
    #[schema(value_type=ProductMode)]
    mode: UpdateCheckMode,
}
#[utoipa::path(post,path="/updates/check",operation_id="updates_check",summary="updates check",tag="updates",request_body=CheckUpdatesBody,
 responses((status=200,description="updates check",body=super::media_schema::MediaData<ProductStatus>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn check_updates(
    State(gw): State<Gateway>,
    Json(body): Json<CheckUpdatesBody>,
) -> impl IntoResponse {
    match gw.admin().compare_check(body.mode, body.revision).await {
        Ok(_) => status(&gw, true).await,
        Err(e) => settings::failure(e),
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct UpdateChannelBody {
    revision: u64,
    #[schema(value_type=ProductChannel)]
    channel: UpdateChannel,
}
#[utoipa::path(put,path="/updates/channel",operation_id="updates_channel",summary="updates channel",tag="updates",request_body=UpdateChannelBody,
 responses((status=200,description="updates channel",body=super::media_schema::MediaData<ProductStatus>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn set_update_channel(
    State(gw): State<Gateway>,
    Json(body): Json<UpdateChannelBody>,
) -> impl IntoResponse {
    match gw
        .admin()
        .compare_update_channel(body.channel, body.revision)
        .await
    {
        Ok(_) => status(&gw, true).await,
        Err(e) => settings::failure(e),
    }
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SkippedVersionBody {
    revision: u64,
    #[schema(required)]
    #[serde(deserialize_with = "Option::deserialize")]
    version: Option<String>,
}
#[utoipa::path(put,path="/updates/skipped-version",operation_id="updates_skipped_version",summary="updates skipped version",tag="updates",request_body=SkippedVersionBody,
 responses((status=200,description="updates skipped version",body=super::media_schema::MediaData<ProductStatus>),(status="default",description="Request failed",body=stravia_api_contract::ErrorEnvelope)))]
async fn set_skipped_update_version(
    State(gw): State<Gateway>,
    Json(body): Json<SkippedVersionBody>,
) -> impl IntoResponse {
    match gw
        .admin()
        .compare_skipped(body.version.as_deref(), body.revision)
        .await
    {
        Ok(_) => status(&gw, true).await,
        Err(e) => settings::failure(e),
    }
}
