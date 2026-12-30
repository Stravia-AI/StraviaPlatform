use super::{
    providers::{Access, authorize},
    *,
};
use crate::operations::OperationRegistry;
use axum::response::Response;
use serde::Serialize;
use std::collections::HashMap;
use stravia_admin::identity::AdminAction;
use stravia_api_contract::{
    Action, CandidateSource, CommitState, ErrorEnvelope, Guard, Idempotency, OperationMeta,
    Permission,
};
use stravia_core::fingerprint::*;
use utoipa::ToSchema;
use utoipa_axum::routes;

pub(super) fn operations() -> OperationRegistry {
    const READ: &[Permission] = &[Permission {
        resource: "provider",
        action: Action::Read,
    }];
    const WRITE: &[Permission] = &[Permission {
        resource: "provider",
        action: Action::Write,
    }];
    const SOURCE: &[CandidateSource] = &[CandidateSource {
        parameter: "provider_id",
        operation_id: "provider_list",
        pointer: "/data/items",
    }];
    let mut registry = OperationRegistry::default()
        .routes(routes!(list))
        .and_then(|r| r.routes(routes!(detail)))
        .and_then(|r| r.routes(routes!(update)))
        .and_then(|r| r.routes(routes!(probe)))
        .and_then(|r| r.routes(routes!(bank)))
        .and_then(|r| r.routes(routes!(refresh)))
        .expect("invalid fingerprint operations");
    let op = |operation_id, command, write: bool, sources, idempotency| OperationMeta {
        operation_id,
        command,
        permissions: if write { WRITE } else { READ },
        guard: if write { Guard::Confirm } else { Guard::Direct },
        secret_output: false,
        idempotency,
        timeout_hint_secs: None,
        response_mode: None,
        dry_run: false,
        sources,
    };
    registry.operations = vec![
        op(
            "provider_fingerprint_list",
            &["provider", "fingerprint-list"],
            false,
            SOURCE,
            Idempotency::Idempotent,
        ),
        op(
            "provider_fingerprint_get",
            &["provider", "fingerprint-get"],
            false,
            SOURCE,
            Idempotency::Idempotent,
        ),
        op(
            "provider_fingerprint_target_update",
            &["provider", "fingerprint-target-update"],
            true,
            SOURCE,
            Idempotency::Idempotent,
        ),
        op(
            "provider_fingerprint_probe",
            &["provider", "fingerprint-probe"],
            true,
            SOURCE,
            Idempotency::None,
        ),
        op(
            "fingerprint_bank_get",
            &["fingerprint", "bank-get"],
            false,
            &[],
            Idempotency::Idempotent,
        ),
        op(
            "fingerprint_bank_refresh",
            &["fingerprint", "bank-refresh"],
            true,
            &[],
            Idempotency::None,
        ),
    ];
    registry
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct FingerprintModelInput {
    model_id: String,
}
#[derive(Serialize, ToSchema)]
struct FingerprintListResponse {
    data: HashMap<String, FingerprintStatusProjection>,
}
#[derive(Serialize, ToSchema)]
struct FingerprintDetailResponse {
    data: FingerprintDetail,
}
#[derive(Serialize, ToSchema)]
struct FingerprintStarted {
    active_probe: FingerprintActiveProbe,
}
#[derive(Serialize, ToSchema)]
struct FingerprintStartResponse {
    data: FingerprintStarted,
}
#[derive(Serialize, ToSchema)]
struct FingerprintBankResponse {
    data: FingerprintBankSummary,
}
fn reply<T: Serialize>(result: Result<T, FingerprintProbeError>) -> Response {
    use FingerprintProbeError::*;
    match result {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let status = match error {
                ProviderNotFound | ModelNotFound => StatusCode::NOT_FOUND,
                InvalidTarget | InvalidPolicy => StatusCode::BAD_REQUEST,
                RevisionConflict | InProgress | Ineligible | BankUnavailable => {
                    StatusCode::CONFLICT
                }
                RefreshFailed => StatusCode::BAD_GATEWAY,
                Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let message = match error {
                ProviderNotFound => "Provider not found.",
                ModelNotFound => "Provider model not found.",
                InvalidTarget => "Select a model from the reference bank.",
                InvalidPolicy => {
                    "Top K must be between 1 and 5 and minimum confidence between 0 and 1."
                }
                RevisionConflict => "The settings changed. Reload them before saving.",
                InProgress => "A fingerprint operation is already in progress.",
                Ineligible => "This model is not eligible for fingerprint verification.",
                BankUnavailable => "The reference bank is unavailable or read-only.",
                RefreshFailed => "Could not refresh the reference bank.",
                Internal(_) => "The fingerprint operation failed.",
            };
            (
                status,
                Json(ErrorEnvelope {
                    code: error.to_string(),
                    message: message.into(),
                    field: None,
                    params: None,
                    blockers: None,
                    commit_state: CommitState::None,
                    retryable: false,
                }),
            )
                .into_response()
        }
    }
}
#[utoipa::path(get,path="/providers/{provider_id}/fingerprints",operation_id="provider_fingerprint_list",tag="provider",params(("provider_id"=String,Path)),responses((status=200,description="Model fingerprints",body=FingerprintListResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn list(access: Access, State(gw): State<Gateway>, Path(id): Path<String>) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    reply(
        gw.list_fingerprints(&id)
            .await
            .map(|data| FingerprintListResponse { data }),
    )
}
#[utoipa::path(get,path="/providers/{provider_id}/fingerprints/detail",operation_id="provider_fingerprint_get",
    extensions(("x-stravia-domain-errors" = json!(["provider_model_not_found"]))),
    tag="provider",params(("provider_id"=String,Path),("model_id"=String,Query)),responses((status=200,description="Model fingerprint",body=FingerprintDetailResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn detail(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Query(input): Query<FingerprintModelInput>,
) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Read, Some(&id)).await {
        return super::err(error);
    }
    reply(
        gw.fingerprint_detail(&id, &input.model_id)
            .await
            .map(|data| FingerprintDetailResponse { data }),
    )
}
#[utoipa::path(put,path="/providers/{provider_id}/fingerprints/target",operation_id="provider_fingerprint_target_update",
    extensions(("x-stravia-domain-errors" = json!(["provider_model_not_found", "invalid_fingerprint_policy", "invalid_fingerprint_target", "fingerprint_revision_conflict"]))),
    tag="provider",params(("provider_id"=String,Path)),request_body=FingerprintTargetUpdate,responses((status=200,description="Updated fingerprint target",body=FingerprintDetailResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn update(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<FingerprintTargetUpdate>,
) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    reply(
        gw.update_fingerprint_target(&id, input)
            .await
            .map(|data| FingerprintDetailResponse { data }),
    )
}
#[utoipa::path(post,path="/providers/{provider_id}/fingerprints/actions/probe",operation_id="provider_fingerprint_probe",
    extensions(("x-stravia-domain-errors" = json!(["provider_model_not_found", "fingerprint_probe_in_progress", "fingerprint_model_ineligible"]))),
    tag="provider",params(("provider_id"=String,Path)),request_body=FingerprintModelInput,responses((status=202,description="Fingerprint probe accepted",body=FingerprintStartResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn probe(
    access: Access,
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<FingerprintModelInput>,
) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Write, Some(&id)).await {
        return super::err(error);
    }
    match gw.start_model_fingerprint_probe(&id, &input.model_id).await {
        Ok(active_probe) => (
            StatusCode::ACCEPTED,
            Json(FingerprintStartResponse {
                data: FingerprintStarted { active_probe },
            }),
        )
            .into_response(),
        Err(error) => reply::<()>(Err(error)),
    }
}
#[utoipa::path(get,path="/fingerprints/bank",operation_id="fingerprint_bank_get",tag="provider",responses((status=200,description="Fingerprint bank",body=FingerprintBankResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn bank(access: Access, State(gw): State<Gateway>) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Read, None).await {
        return super::err(error);
    }
    Json(FingerprintBankResponse {
        data: gw.fingerprint_bank(),
    })
    .into_response()
}
#[utoipa::path(post,path="/fingerprints/bank/actions/refresh",operation_id="fingerprint_bank_refresh",
    extensions(("x-stravia-domain-errors" = json!(["fingerprint_probe_in_progress", "fingerprint_bank_unavailable", "fingerprint_bank_refresh_failed"]))),
    tag="provider",responses((status=200,description="Refreshed fingerprint bank",body=FingerprintBankResponse),(status="default",description="Request failed",body=ErrorEnvelope)))]
async fn refresh(access: Access, State(gw): State<Gateway>) -> Response {
    if let Err(error) = authorize(&access, AdminAction::Write, None).await {
        return super::err(error);
    }
    reply(
        gw.refresh_fingerprint_bank()
            .await
            .map(|data| FingerprintBankResponse { data }),
    )
}
