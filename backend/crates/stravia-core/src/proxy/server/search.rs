//! HTTP transport for the standalone Web Search report.

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Extension, Request, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};

use crate::Gateway;
use crate::error::GatewayError;
use crate::interaction_observation::{IngressObserver, IngressStart, RejectedOutcome};
use crate::proxy::context::RequestContext;
use crate::proxy::security::{ClientCredential, Security};
use crate::web_search::direct;

// Applied after request decompression. Even a fully escaped 64 KiB query and
// 20 domain names fit without inheriting the multimodal proxy body limit.
const SEARCH_BODY_LIMIT: usize = 1024 * 1024;

async fn admit(
    gateway: &Gateway,
    ingress: &mut IngressObserver,
    http: Request,
) -> Result<direct::AdmittedSearch, GatewayError> {
    let headers = http.headers();
    let credential = if headers.get_all(header::AUTHORIZATION).iter().count() == 1 {
        ClientCredential::from_bearer_headers(headers)
    } else {
        ClientCredential::from_secret(None)
    };
    let auth = Security::new(gateway.storage.auth())
        .authenticated_principal(&credential)
        .await?;
    ingress.set_authenticated_source(
        auth.principal.api_key_id().expect("authenticated API key"),
        &auth.api_key_name,
    );
    ingress.set_authenticated_project(&auth.project_id, &auth.project_name);
    if http.uri().query().is_some_and(|query| !query.is_empty()) {
        return Err(GatewayError::bad_request(
            "invalid_input",
            "Search parameters must be supplied in the JSON body",
        ));
    }
    let body = to_bytes(http.into_body(), SEARCH_BODY_LIMIT)
        .await
        .map_err(|_| {
            GatewayError::bad_request(
                "invalid_input",
                "Invalid search request body (maximum 1 MiB)",
            )
        })?;
    let request = direct::decode(&body)?;
    drop(body);
    direct::admit(gateway, ingress, auth, request).await
}

/// POST /v1/web/search authenticates a single Bearer key and delivers the
/// complete report or a gateway error; no streaming or deferred execution.
pub(super) async fn handler(
    State(gateway): State<Gateway>,
    Extension(ctx): Extension<RequestContext>,
    http: Request,
) -> Response {
    let mut ingress = gateway.observation.observe_ingress(IngressStart {
        id: ctx.request_id.clone(),
        method: "POST".into(),
        path: http.uri().path().into(),
        protocol: direct::PROTOCOL.into(),
    });
    let admitted = match admit(&gateway, &mut ingress, http).await {
        Ok(admitted) => admitted,
        Err(error) => {
            ingress.reject_pending(RejectedOutcome {
                stage: "admission".into(),
                code: error.stable_code().into(),
                status_code: error.http_status().as_u16(),
                failure: None,
            });
            return error.render_with_ctx(&ctx);
        }
    };
    if let Err(error) = gateway.instance_window.admit().await {
        ingress.reject_pending(RejectedOutcome {
            stage: "admission".into(),
            code: error.code().into(),
            status_code: error.status(),
            failure: None,
        });
        return error.search_response(&ctx.request_id);
    }
    match direct::search(gateway, &ctx, ingress, admitted).await {
        Ok(report) => Json(direct::Report::from(&report)).into_response(),
        Err(error) => error.render_with_ctx(&ctx),
    }
}
