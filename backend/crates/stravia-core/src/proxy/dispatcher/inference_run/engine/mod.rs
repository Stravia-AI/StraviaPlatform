//! Dispatcher: single orchestration point that drives a request through the
//! full proxy pipeline.
//!
//! `orchestrate` owns the internal Inference Run lifecycle. Ingress thin shells
//! call `dispatcher::dispatch_pipeline`, which submits normalized `RunInput`.
//!
//! Pipeline:
//!   1. Authenticate the caller and begin Generation Chain Write.
//!   2. Run Request hooks before resolving and authorizing the final model.
//!   3. Execute one shared Model Turn after hooks stabilize the effective request.
//!   4. Run response/tool/client-output hooks and deliver the committed result.

mod completion;
mod delivery;
mod errors;
mod followup;
mod ledger;
mod leg;
mod projection;
mod settlement;
mod stream;
#[cfg(test)]
pub(super) use stream::TerminalReceiptRecoveryGate;
mod util;
mod warmup;
use self::completion::*;
use self::delivery::{
    BufferedDeliveryProgress, DeliveryAdapter, DeliveryProgress, after_body_delivery,
};
use self::errors::*;
pub(super) use self::errors::{error_response, hook_failure_response};
use self::followup::{
    FollowupLeg, FollowupModelTurn, HookRespondError, HookRespondParts, HookResponsePlan,
    acquire_followup_model_turn, prepare_hook_response,
};
pub(super) use self::ledger::RunLedger;
use self::leg::*;
use self::projection::*;
use self::settlement::{
    CompletionSettlement, MarkerExecutions, PendingGenerationChainWrite, report_projected_delivery,
};
use self::util::forwarded_client_headers;
use super::{Phase, PhaseTracker, RunInput};
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;

use crate::Gateway;
use crate::agent::ModelTurn;
use crate::agent::ModelTurnExecutor;
use crate::agent::TurnInput;
use crate::error::{AccessDenial, AuthFailure, GatewayError};
use crate::instance_window::InferenceAdmission;
use crate::interaction_observation::{AdmissionFacts, IngressObserver, RunEvent, RunStart};
use crate::model_turn::support::ai_response_to_deltas as canonical_ai_response_to_deltas;
use crate::proxy::context::RequestContext;
use crate::proxy::ingress::admission::{self, Admission};
use crate::proxy::security::{ClientCredential, Security};
use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
use stravia_protocol_codec::codec::compaction;
use stravia_runtime_contract::model_turn::CanonicalEvent;
use stravia_runtime_contract::protocol::ids::ProtocolId;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::request::MediaRoutingMode;

/// Terminal result of the shared Model Turn path: the wire response plus how
/// the body was delivered. Hidden Model Legs continue inside
/// `execute_shared_model_turn`, so the outcome always reaches the caller as a
/// finished response.
pub(super) struct RoundOutcome {
    pub response: Box<Response>,
    pub delivery: DeliveryState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryState {
    Buffered,
    Live,
}

pub(super) fn buffered_response(response: Response) -> RoundOutcome {
    RoundOutcome {
        response: Box::new(response),
        delivery: DeliveryState::Buffered,
    }
}

pub(super) fn live_response(response: Response) -> RoundOutcome {
    RoundOutcome {
        response: Box::new(response),
        delivery: DeliveryState::Live,
    }
}

fn project_admission_rejection(
    ingress: ProtocolId,
    observer: &mut Option<IngressObserver>,
    stage: &str,
    code: &str,
    response: Response,
) -> Response {
    // 先投影，再包装真实交付流；拒绝记录仍保留稳定原因码。
    let mut response = crate::proxy::error_envelope::project(response, ingress.protocol);
    if matches!(code, "spend_limit" | "user_spend_limit")
        && let Some(mut diagnostic) = response
            .extensions()
            .get::<crate::interaction_observation::FailureDiagnostic>()
            .cloned()
    {
        diagnostic.code = Some(code.to_owned());
        response.extensions_mut().insert(diagnostic);
    }
    if let Some(observer) = observer.take() {
        return crate::proxy::ingress::observation::reject(observer, stage, code, response);
    }
    response
}

/// Standalone compaction output is an IR response encoded by the ordinary
/// ingress codec. The V2 client sees one native compaction item and a normal
/// completed response; no `response.compaction` resource or retained window.
fn compaction_response(
    ingress: ProtocolId,
    request: &AiRequest,
    response: stravia_runtime_contract::protocol::ir::NativeCompactionResponse,
) -> Response {
    let canonical = match compaction::compaction_response_ir(response, &request.model) {
        Ok(canonical) => canonical,
        Err(error) => {
            return coded_error_response(
                StatusCode::BAD_GATEWAY,
                "invalid_compaction_response",
                &error.to_string(),
            );
        }
    };
    let mut delivery = DeliveryAdapter::buffered_stream(ingress, Some(ingress));
    delivery.set_response_profile(request, None);
    delivery
        .deliver_canonical(&canonical, StatusCode::OK)
        .response
}

fn ai_response_to_deltas(
    response: &AiResponse,
) -> Vec<stravia_runtime_contract::protocol::ir::AiStreamDelta> {
    use stravia_runtime_contract::protocol::ir::AiStreamDelta;

    let mut deltas = canonical_ai_response_to_deltas(response);
    let mut response_profile = serde_json::Map::new();
    for key in [
        "__open_responses_effective_request",
        "__open_responses_response_profile",
    ] {
        if let Some(profile) = response
            .vendor
            .ingress
            .get(key)
            .and_then(serde_json::Value::as_object)
        {
            response_profile.extend(profile.clone());
        }
    }
    if !response_profile.is_empty() {
        deltas.insert(
            0,
            AiStreamDelta::ResponseMetadata {
                metadata: serde_json::Value::Object(response_profile),
            },
        );
    }
    let usage_index = deltas
        .iter()
        .position(|delta| matches!(delta, AiStreamDelta::Usage(_)))
        .unwrap_or_else(|| deltas.len().saturating_sub(1));
    if let Some(metadata) = response.vendor.ingress.get("__google_response_metadata") {
        deltas.insert(
            usage_index,
            AiStreamDelta::Unknown {
                raw: serde_json::json!({"__google_response_metadata": metadata}).to_string(),
            },
        );
    }
    if let Some(terminal) = response.vendor.egress.get("__open_responses_terminal")
        && let Some(status) = terminal.get("status").and_then(serde_json::Value::as_str)
    {
        let done_index = deltas.len().saturating_sub(1);
        deltas.insert(
            done_index,
            AiStreamDelta::ResponseTerminal {
                status: status.to_owned(),
                incomplete_details: terminal
                    .get("incomplete_details")
                    .filter(|value| !value.is_null())
                    .cloned(),
            },
        );
    }
    deltas
}
pub(super) fn visible_delta_text(
    delta: &stravia_runtime_contract::protocol::ir::AiStreamDelta,
) -> Option<&str> {
    match delta {
        stravia_runtime_contract::protocol::ir::AiStreamDelta::TextDelta(text)
        | stravia_runtime_contract::protocol::ir::AiStreamDelta::TextDeltaWithMetadata {
            text,
            ..
        }
        | stravia_runtime_contract::protocol::ir::AiStreamDelta::RefusalDelta(text)
        | stravia_runtime_contract::protocol::ir::AiStreamDelta::RefusalDeltaWithIndex {
            text,
            ..
        } => Some(text),
        _ => None,
    }
}

fn enter_phase(phase: &mut PhaseTracker, next: Phase) -> Result<(), Box<Response>> {
    phase
        .transition(next)
        .map_err(|error| Box::new(hook_failure_response(error)))
}

fn thinking_carrier_facts(
    ingress: ProtocolId,
    egress: Option<ProtocolId>,
) -> stravia_protocol_codec::transform::ThinkingCarrierFacts {
    match egress {
        Some(egress) => stravia_protocol_codec::transform::ProtocolTransform::global()
            .bind(ingress, egress)
            .expect("Inference Run uses a registered protocol pair")
            .thinking_carrier_facts(),
        None => stravia_protocol_codec::transform::ThinkingCarrierFacts {
            indexed: true,
            may_be_protected: true,
            stream_unprotected_summaries: false,
        },
    }
}

/// Materialized Generation Chain state owned by the Inference Run while the
/// Model Turn Executor prepares only the selected target's continuation.
#[derive(Clone)]
pub(super) struct GenerationChainRun {
    principal: stravia_runtime_contract::Principal,
    write: Option<crate::generation_chain::GenerationChainWrite>,
    client_request: Arc<AiRequest>,
    bridge_layout: stravia_media::ingest::BridgeLayout,
    previous_response_id: Option<String>,
    compaction_source_generation_id: Option<String>,
    vendor_publications: Vec<crate::plugin::VendorPublicationFence>,
    initial_lineage: Option<crate::generation_chain::TurnLineage>,
    marker_projection: crate::history_marker::MarkerProjection,
}

struct DispatchContext<'a> {
    gw: Gateway,
    executor: Arc<dyn ModelTurnExecutor>,
    headers: HeaderMap,
    request: &'a mut Arc<AiRequest>,
    ingress: ProtocolId,
    ctx: &'a mut RequestContext,
    inference_run: &'a mut Option<crate::hook::InferenceRun>,
    phase: &'a mut PhaseTracker,
    generation: &'a mut GenerationChainRun,
    projection: &'a mut Option<ClientProjectionSession>,
    ledger: &'a RunLedger,
}

struct SharedModelTurnInput<'a> {
    executor: Arc<dyn ModelTurnExecutor>,
    gateway: &'a Gateway,
    request: &'a mut Arc<AiRequest>,
    ingress: ProtocolId,
    request_context: &'a RequestContext,
    inference_run: &'a mut Option<crate::hook::InferenceRun>,
    phase: &'a mut PhaseTracker,
    generation: GenerationChainRun,
    headers: &'a HeaderMap,
    projection: &'a mut Option<ClientProjectionSession>,
    ledger: &'a RunLedger,
    lineage: crate::generation_chain::TurnLineage,
}

fn stabilize_media_generation_chain(
    generation: &GenerationChainRun,
    rewritten: &AiRequest,
) -> bool {
    let Some(plan) = rewritten.meta.media_routing.as_ref() else {
        return true;
    };
    if plan.mode != MediaRoutingMode::Bridge {
        return true;
    }
    generation
        .bridge_layout
        .matches(&rewritten.items, &plan.source_artifact_ids)
}

struct PreparedOrchestration {
    gw: Gateway,
    executor: Arc<dyn ModelTurnExecutor>,
    headers: HeaderMap,
    request: Arc<AiRequest>,
    ingress: ProtocolId,
    ctx: RequestContext,
    generation: GenerationChainRun,
    projection: Option<ClientProjectionSession>,
    ledger: RunLedger,
}

enum OrchestrationPreparation {
    Ready(Box<PreparedOrchestration>),
    Finished(Response),
}

struct PreAdmissionRejection {
    stage: &'static str,
    code: String,
    response: Response,
}

struct StandaloneCompactionInput<'a> {
    gw: &'a Gateway,
    executor: Arc<dyn ModelTurnExecutor>,
    headers: &'a HeaderMap,
    ingress: ProtocolId,
    request: &'a Arc<AiRequest>,
    principal: &'a stravia_runtime_contract::Principal,
    ctx: &'a RequestContext,
    observer: &'a crate::interaction_observation::RunObserver,
    compaction_records: &'a crate::model_turn::CompactionPublications,
    history_epoch: i64,
    prepared: Option<&'a crate::generation_chain::PreparedCompactionInput>,
    history_boundary_gaps: Vec<usize>,
    marker_projection: crate::history_marker::MarkerProjection,
    atomic_parent_checkpoint_id: Option<String>,
    compaction_source_generation_id: Option<String>,
    generation_root_id: Option<String>,
    parent_target: crate::router::GenerationParentTarget,
    phase: &'a mut PhaseTracker,
}

fn cancellation_pre_admission_rejection(ctx: &RequestContext) -> Box<PreAdmissionRejection> {
    let deadline = ctx.deadline.is_exceeded();
    let code = if deadline {
        "deadline_exceeded"
    } else {
        "cancelled"
    };
    let response = if deadline {
        error_response(504, "request deadline exceeded")
    } else {
        error_response(499, "request cancelled")
    };
    Box::new(PreAdmissionRejection {
        stage: "generation_chain",
        code: code.to_owned(),
        response,
    })
}

async fn begin_generation_chain(
    gw: &Gateway,
    principal: stravia_runtime_contract::Principal,
    request: Arc<AiRequest>,
    ctx: &RequestContext,
) -> Result<crate::generation_chain::GenerationChainWrite, Box<PreAdmissionRejection>> {
    let native_compaction_requested =
        stravia_protocol_codec::codec::compaction::native_compaction_requested(&request);
    let begin = tokio::select! {
        begin = async {
            if native_compaction_requested {
                gw.generation_chains
                    .begin_native_compaction(principal, request)
                    .await
            } else {
                gw.generation_chains.begin(principal, request).await
            }
        } => begin,
        _ = ctx.cancellation.cancelled() => {
            return Err(cancellation_pre_admission_rejection(ctx));
        }
    };
    begin.map_err(generation_rejection)
}

async fn prepare_compaction_chain(
    gw: &Gateway,
    principal: stravia_runtime_contract::Principal,
    request: Arc<AiRequest>,
    ctx: &RequestContext,
) -> Result<crate::generation_chain::PreparedCompactionInput, Box<PreAdmissionRejection>> {
    let prepare = tokio::select! {
        prepare = gw.generation_chains.prepare_compaction(principal, request) => prepare,
        _ = ctx.cancellation.cancelled() => {
            return Err(cancellation_pre_admission_rejection(ctx));
        }
    };
    prepare.map_err(generation_rejection)
}

struct CompactionSourceInput<'a> {
    gw: &'a Gateway,
    principal: &'a stravia_runtime_contract::Principal,
    client_request: &'a AiRequest,
    after_begin_input: Option<&'a Arc<AiRequest>>,
    discovery_workspace: Option<&'a mut crate::generation_chain::GenerationDiscoveryWorkspace>,
    ctx: &'a RequestContext,
}

async fn resolve_compaction_source(
    input: CompactionSourceInput<'_>,
) -> Result<Option<String>, Box<PreAdmissionRejection>> {
    let CompactionSourceInput {
        gw,
        principal,
        client_request,
        after_begin_input,
        discovery_workspace,
        ctx,
    } = input;
    let prepared_source = tokio::select! {
        source = async {
            if let Some(request) = after_begin_input {
                gw.generation_chains
                    .compaction_source_after_begin(principal, request, discovery_workspace)
                    .await
            } else {
                gw.generation_chains
                    .compaction_source(principal, client_request, discovery_workspace)
                    .await
            }
        } => source,
        _ = ctx.cancellation.cancelled() => {
            return Err(cancellation_pre_admission_rejection(ctx));
        }
    };
    prepared_source.map_err(generation_rejection)
}

async fn execute_standalone_compaction(input: StandaloneCompactionInput<'_>) -> Response {
    let StandaloneCompactionInput {
        gw,
        executor,
        headers,
        ingress,
        request,
        principal,
        ctx,
        observer,
        compaction_records,
        history_epoch,
        prepared,
        history_boundary_gaps,
        marker_projection,
        atomic_parent_checkpoint_id,
        compaction_source_generation_id,
        generation_root_id,
        parent_target,
        phase,
    } = input;
    let lineage = match crate::generation_chain::TurnLineage::for_compaction(
        gw.storage.prompt_admissions().as_ref(),
        gw.storage.vendor_plugins(),
        principal,
        &ctx.cancellation,
        history_epoch,
        prepared.expect("standalone compaction source was prepared before admission"),
        history_boundary_gaps,
        marker_projection,
        atomic_parent_checkpoint_id.as_deref(),
        compaction_source_generation_id,
        generation_root_id,
        parent_target,
    )
    .await
    {
        Ok(lineage) => lineage,
        Err(error) => {
            return coded_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.code(),
                &error.to_string(),
            );
        }
    };
    let mut turn_input = TurnInput::new(principal.clone(), Arc::clone(request))
        .with_execution(ctx.cancellation.clone(), ctx.deadline.clone())
        .with_observer(observer.clone())
        .with_extra_headers(forwarded_client_headers(headers))
        .with_lineage(lineage);
    turn_input.purpose = crate::model_turn::ModelTurnPurpose::Compact;
    turn_input.root_request = ctx
        .extensions
        .get::<crate::rpm::RootRequest>()
        .expect("admitted root RPM context");
    turn_input.compaction_records = compaction_records.clone();
    turn_input.inference_admission = ctx.extensions.get::<Arc<InferenceAdmission>>();
    let mut turn = match executor.execute(turn_input).await {
        Ok(turn) => turn,
        Err(error) => return model_turn_execute_failure(ctx, error),
    };
    let response = match turn.output.next().await {
        Some(Ok(CanonicalEvent::Compacted(response))) => {
            compaction_response(ingress, request.as_ref(), *response)
        }
        Some(Err(error)) => {
            return model_turn_error_response(error);
        }
        _ => {
            return coded_error_response(
                StatusCode::BAD_GATEWAY,
                "invalid_compaction_response",
                "Compact operation ended without a native result",
            );
        }
    };
    phase.finish();
    response
}

#[inline(never)]
fn prepare_orchestration<'a>(
    input: RunInput,
    inference_run: &'a mut Option<crate::hook::InferenceRun>,
    phase: &'a mut PhaseTracker,
) -> std::pin::Pin<Box<dyn Future<Output = OrchestrationPreparation> + Send + 'a>> {
    // 在构造边界装箱，避免把准入、取消选择与独立压缩分支的状态机栈帧滞留在派发链路中。
    Box::pin(async move {
        let RunInput {
            gateway: gw,
            executor,
            headers,
            envelope: _,
            request,
            ingress,
            context: mut ctx,
        } = input;
        let mut ingress_observer = ctx
            .extensions
            .take::<IngressObserver>()
            .expect("Inference Run ingress observer");
        ingress_observer.set_model(&request.model);
        let reject_before_admission =
            |observer: &mut Option<IngressObserver>, stage: &str, code: &str, response| {
                project_admission_rejection(ingress, observer, stage, code, response)
            };
        let reject_sealed_agent_message = |observer| {
            const CODE: &str = "sealed_agent_message_unsupported";
            OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(observer),
                "protocol",
                CODE,
                coded_error_response(
                    StatusCode::BAD_REQUEST,
                    CODE,
                    "This request contains a sealed sub-agent message bound to its original upstream. Tool argument encryption is disabled and the gateway cannot decrypt or replay this message. Start a new conversation to continue.",
                ),
            ))
        };
        let mut allowed = match crate::proxy::skip_injection::parse(&headers) {
            Ok(allowed) => allowed,
            Err(message) => {
                return OrchestrationPreparation::Finished(reject_before_admission(
                    &mut Some(ingress_observer),
                    "request",
                    "invalid_skip_injection",
                    coded_error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_skip_injection",
                        message,
                    ),
                ));
            }
        };
        let mut request = request;
        request.meta.source_protocol.get_or_insert(ingress);
        request.normalize_parameters();
        crate::model_turn::normalize_request_headers(&mut request, |name| {
            headers.get(name).and_then(|value| value.to_str().ok())
        });
        if request.parameters.background == Some(true) {
            // This ingress executes synchronously; omit unsupported background
            // delivery rather than rejecting otherwise representable inference.
            request.parameters.background = None;
        }
        let previous_response_id = request
            .parameters
            .continuation
            .as_ref()
            .and_then(stravia_runtime_contract::protocol::ir::Continuation::previous_response_id)
            .map(str::to_owned);
        let credential = ClientCredential::from_inference_headers(&headers);
        let authenticated_principal =
            match admission::authenticate(&gw, &mut ingress_observer, &credential).await {
                Ok(principal) => principal,
                Err(error) => {
                    let response = inference_access_error_response(error);
                    return OrchestrationPreparation::Finished(reject_before_admission(
                        &mut Some(ingress_observer),
                        "authentication",
                        "unauthorized",
                        response,
                    ));
                }
            };
        if request.has_sealed_agent_message() {
            return reject_sealed_agent_message(ingress_observer);
        }
        let execution_policy =
            match admission::model_policy(&gw, &authenticated_principal, &request.model).await {
                Ok(policy) => policy,
                Err(denial) => {
                    return OrchestrationPreparation::Finished(reject_before_admission(
                        &mut Some(ingress_observer),
                        "policy",
                        &denial.code,
                        coded_error_response(denial.status_code(), &denial.code, &denial.message),
                    ));
                }
            };
        let admission = Admission::new(
            authenticated_principal,
            execution_policy,
            crate::rpm::current_root_request(),
        );
        let api_key_name = admission.auth.api_key_name.clone();
        let principal = admission.auth.principal.clone();
        let key_id = principal.api_key_id().expect("authenticated API key");
        let compact = compaction::standalone_compaction_requested(&request);
        let warmup = ingress == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24
            && request.parameters.generate == Some(false);
        if warmup && compact {
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "protocol",
                "invalid_request",
                coded_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Warmup cannot request standalone compaction",
                ),
            ));
        }
        // Spend admission runs before attachment ingestion & RPM so a rejected root
        // request never downloads external attachments or consumes an RPM window.
        if let Err(error) = admission.check_spend(&gw).await {
            let code = match &error {
                GatewayError::ProjectSpendLimitReached => "project_spend_limit",
                GatewayError::UserSpendLimitReached => "user_spend_limit",
                _ => "spend_limit",
            };
            let response = inference_access_error_response(error);
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "admission",
                code,
                response,
            ));
        }
        // 预热不进入 Request Hook 和 Model Turn，只有它需要在此验证模型绑定。
        if warmup {
            let model = gw.model_cache.load().resolve(&request.model).cloned();
            let authorization = match model {
                Some(model) => Security::new(gw.storage.auth())
                    .authorize_principal_model(&principal, &model)
                    .await
                    .map(|_| ()),
                None => Err(GatewayError::ModelNotFound {
                    model: request.model.clone(),
                }),
            };
            if let Err(error) = authorization {
                return OrchestrationPreparation::Finished(reject_before_admission(
                    &mut Some(ingress_observer),
                    "authorization",
                    "warmup_model_unavailable",
                    inference_access_error_response(error),
                ));
            }
        }
        if let Err(error) = crate::media::ingest::normalize_request(
            &gw,
            &principal,
            &mut request,
            &ctx.cancellation,
        )
        .await
        {
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "attachments",
                "attachment_ingest_failed",
                attachment_ingest_error_response(error),
            ));
        }
        let mut request = Arc::new(request);
        ctx.auth_subject = Some(crate::proxy::context::AuthSubject {
            api_key_id: Some(key_id.to_owned()),
            label: Some(api_key_name.clone()),
        });
        let compact_history_epoch = if compact {
            match gw.storage.prompt_admissions().history_epoch().await {
                Ok(epoch) => Some(epoch),
                Err(error) => {
                    return OrchestrationPreparation::Finished(reject_before_admission(
                        &mut Some(ingress_observer),
                        "admission",
                        "atomic_state_unavailable",
                        coded_error_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "atomic_state_unavailable",
                            &error.to_string(),
                        ),
                    ));
                }
            }
        } else {
            None
        };
        // 普通生成由 begin 保存不可变入口快照。提前克隆 Arc 会让参数归一化
        // 触发一次完整历史的写时复制，随后设置会话又分叉一次。
        let (mut generation_chain_write, client_request) = if !compact {
            match begin_generation_chain(&gw, principal.clone(), request, &ctx).await {
                Ok(mut write) => {
                    if crate::generation_chain::generation_session_fingerprint(write.request())
                        .is_none()
                    {
                        let root_id = write.root_id().to_owned();
                        crate::generation_chain::set_generation_session_id(
                            write.request_mut(),
                            root_id,
                        );
                    }
                    request = write.request_shared();
                    let client_request = Arc::clone(write.admission_input());
                    (Some(write), client_request)
                }
                Err(rejection) => {
                    return OrchestrationPreparation::Finished(reject_before_admission(
                        &mut Some(ingress_observer),
                        rejection.stage,
                        &rejection.code,
                        rejection.response,
                    ));
                }
            }
        } else {
            (None, Arc::clone(&request))
        };
        let (
            compact_parent_id,
            compact_root_id,
            compact_has_new_user,
            compact_pending_tool_result,
            compact_parent_target,
            compact_prepared,
            compact_atomic_parent_checkpoint_id,
            mut discovery_workspace,
        ) = if compact {
            let mut prepared =
                match prepare_compaction_chain(&gw, principal.clone(), request, &ctx).await {
                    Ok(prepared) => prepared,
                    Err(rejection) => {
                        return OrchestrationPreparation::Finished(reject_before_admission(
                            &mut Some(ingress_observer),
                            rejection.stage,
                            &rejection.code,
                            rejection.response,
                        ));
                    }
                };
            request = Arc::clone(&prepared.request);
            let workspace = prepared.discovery_workspace.take();
            let atomic_parent_checkpoint_id = prepared.atomic_parent_checkpoint_id.clone();
            (
                prepared.parent_id.clone(),
                prepared.root_id.clone(),
                Some(prepared.has_new_user),
                prepared.has_matching_pending_tool_result,
                prepared.parent_target.clone(),
                Some(prepared),
                atomic_parent_checkpoint_id,
                workspace,
            )
        } else {
            (
                None,
                None,
                None,
                false,
                crate::router::GenerationParentTarget::Unresolved,
                None,
                None,
                generation_chain_write
                    .as_mut()
                    .and_then(|write| write.take_discovery_workspace()),
            )
        };
        // 普通续接与独立压缩都可能从父节点或引用中恢复客户端本轮未直传的密封项。
        if request.has_sealed_agent_message() {
            return reject_sealed_agent_message(ingress_observer);
        }
        let compaction_source_generation_id = if compact && compact_parent_id.is_some() {
            compact_parent_id.clone()
        } else if !compact
            && generation_chain_write
                .as_ref()
                .and_then(|write| write.parent_id())
                .is_some()
        {
            generation_chain_write
                .as_ref()
                .and_then(|write| write.parent_id())
                .map(str::to_owned)
        } else if compact
            || (ingress == stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24
                && client_request.items.iter().any(|item| {
                    item.role == stravia_runtime_contract::protocol::ir::Role::Assistant
                        || item.is_compaction()
                }))
        {
            let after_begin_input = if !compact {
                generation_chain_write
                    .as_ref()
                    .map(|write| Arc::clone(write.admission_input()))
            } else {
                None
            };
            match resolve_compaction_source(CompactionSourceInput {
                gw: &gw,
                principal: &principal,
                client_request: &client_request,
                after_begin_input: after_begin_input.as_ref(),
                discovery_workspace: discovery_workspace.as_mut(),
                ctx: &ctx,
            })
            .await
            {
                Ok(source) => source,
                Err(rejection) => {
                    return OrchestrationPreparation::Finished(reject_before_admission(
                        &mut Some(ingress_observer),
                        rejection.stage,
                        &rejection.code,
                        rejection.response,
                    ));
                }
            }
        } else {
            None
        };
        // Discovery materials belong only to admission preparation, not the
        // Generation write's later model legs or upstream stream lifetime.
        drop(discovery_workspace);
        let execution_window = ctx.deadline.remaining();
        let children = match crate::tool_composition::project(
            &gw,
            &principal,
            generation_chain_write.as_ref(),
            &mut request,
        )
        .await
        {
            Ok(projected) if !compact && !warmup || projected.receipts.is_none() => projected,
            _ => {
                return OrchestrationPreparation::Finished(reject_before_admission(
                    &mut Some(ingress_observer),
                    "restoration",
                    "invalid_child_receipts",
                    coded_error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_child_receipts",
                        "Invalid, expired or interrupted child tool exchange",
                    ),
                ));
            }
        };
        if !children.gaps.is_empty()
            && let Some(write) = generation_chain_write.as_mut()
        {
            // 生成链的原始 delta 仍用于验证交付关系；有效历史只保留已验证的父标记。
            write.observe_effective(Arc::clone(&request));
        }
        let (history_boundary_gaps, marker_projection) =
            if crate::history_marker::request_needs_marker_resolution(&request) {
                match crate::history_marker::MarkerProjection::resolve(
                    gw.history_markers.as_ref(),
                    &principal,
                    Arc::make_mut(&mut request),
                )
                .await
                {
                    Ok((resolution, projection)) => (resolution.source_item_gaps, projection),
                    Err(error) => {
                        let response = coded_error_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "history_marker_unavailable",
                            &error.to_string(),
                        );
                        return OrchestrationPreparation::Finished(reject_before_admission(
                            &mut Some(ingress_observer),
                            "restoration",
                            "history_marker_unavailable",
                            response,
                        ));
                    }
                }
            } else {
                ((0..=request.items.len()).collect(), Default::default())
            };
        let history_boundary_gaps = if children.gaps.is_empty() {
            history_boundary_gaps
        } else {
            children
                .gaps
                .into_iter()
                .map(|gap| history_boundary_gaps[gap])
                .collect()
        };
        if let Err(error) = crate::media::ingest::normalize_shared_attachments(
            &gw,
            &principal,
            &mut request,
            &ctx.cancellation,
        )
        .await
        {
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "attachments",
                "attachment_ingest_failed",
                attachment_ingest_error_response(error),
            ));
        }
        // Hook 收到的是恢复历史及附件后的完整窗口，不能用客户端 delta 核验历史切桥。
        let bridge_layout = match stravia_media::ingest::BridgeLayout::capture(&request.items) {
            Ok(layout) => layout,
            Err(error) => {
                return OrchestrationPreparation::Finished(reject_before_admission(
                    &mut Some(ingress_observer),
                    "attachments",
                    "attachment_ingest_failed",
                    coded_error_response(StatusCode::BAD_REQUEST, &error.code, &error.message),
                ));
            }
        };
        // 已满时不写提示、不执行 Hook。预检通过不保证后续取得名额。
        if !warmup && let Err(error) = gw.instance_window.check().await {
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "admission",
                error.code(),
                error.response(ingress.protocol.into()),
            ));
        }
        let rpm = match admission.reserve(&gw) {
            Ok(rpm) => rpm,
            Err(error) => {
                let code = match &error {
                    GatewayError::ProjectRpmExceeded { .. } => "project_rpm_limit",
                    GatewayError::UserRpmExceeded { .. } => "user_rpm_limit",
                    _ => "rpm_limit",
                };
                return OrchestrationPreparation::Finished(reject_before_admission(
                    &mut Some(ingress_observer),
                    "admission",
                    code,
                    inference_access_error_response(error),
                ));
            }
        };
        ctx.deadline
            .reset(std::time::Instant::now() + execution_window);
        if let Some(write) = generation_chain_write.as_mut()
            && let Err(error) = write.admit_user_prompt().await
        {
            return OrchestrationPreparation::Finished(reject_before_admission(
                &mut Some(ingress_observer),
                "admission",
                "user_prompt_admission_unavailable",
                coded_error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "user_prompt_admission_unavailable",
                    &error.to_string(),
                ),
            ));
        }
        ctx.extensions.insert(admission.root);
        if warmup {
            rpm.commit();
        } else {
            ctx.extensions.insert(InferenceAdmission::new(
                Arc::clone(&gw.instance_window),
                rpm,
            ));
        }
        let project_id = admission.auth.project_id;
        let admitted_lease = generation_chain_write
            .as_ref()
            .and_then(|write| write.atomic_lease());
        let inherited_media_turns = generation_chain_write
            .as_ref()
            .map(|write| write.inherited_media_turns().to_vec())
            .unwrap_or_default();
        let generation_root_id = generation_chain_write
            .as_ref()
            .map(|write| write.root_id().to_owned())
            .or(compact_root_id);
        let generation_parent_id = generation_chain_write
            .as_ref()
            .and_then(|write| write.parent_id().map(ToOwned::to_owned))
            .or(compact_parent_id);
        let generation_node_id = generation_chain_write
            .as_ref()
            .map(|write| write.id().to_owned());
        let has_new_user =
            compact_has_new_user.unwrap_or_else(|| {
                generation_chain_write.as_ref().map_or_else(
                    || {
                        request.items.iter().any(|item| {
                            item.role == stravia_runtime_contract::protocol::ir::Role::User
                        })
                    },
                    |write| {
                        write.request_delta().items.iter().any(|item| {
                            item.role == stravia_runtime_contract::protocol::ir::Role::User
                        })
                    },
                )
            });
        let (route_id, model_display_name) = gw
            .model_cache
            .load()
            .resolve(&request.model)
            .map(|model| {
                (
                    model.id.clone().into(),
                    Some(model.effective_display_name().to_owned()),
                )
            })
            .unwrap_or_else(|| (request.model.clone(), None));
        // Admission carries the received client items plus the facts Generation
        // Chain already confirmed; Run Attribution derives every grouping signal.
        let observer = ingress_observer.admit_with_prefix(
            RunStart {
                id: ctx.request_id.clone(),
                principal: key_id.to_owned(),
                api_key_id: Some(key_id.to_owned()),
                api_key_name: Some(api_key_name),
                route_id,
                model_display_name,
                ingress_protocol: ingress.to_string(),
            },
            AdmissionFacts {
                client_request: Arc::clone(&client_request),
                has_new_user,
                has_matching_pending_tool_result: has_new_user
                    && (compact_pending_tool_result
                        || generation_chain_write
                            .as_ref()
                            .is_some_and(|write| write.has_matching_pending_tool_result())),
                generation_root_id: generation_root_id.clone(),
                generation_parent_id,
            },
            generation_chain_write
                .as_ref()
                .and_then(|write| write.prefix_view()),
        );
        // Generation Chain has removed restored parent history from this verified
        // delta. Only newly submitted results belong to this run.
        let submitted_items = generation_chain_write
            .as_ref()
            .map_or(client_request.items.as_slice(), |write| {
                write.request_delta().items.as_slice()
            });
        observer.capture_client_tool_results(submitted_items);
        if has_new_user {
            observer.capture_user_input(&client_request.items);
        }
        if (compact
            || generation_chain_write
                .as_ref()
                .is_some_and(|write| write.crosses_compaction_boundary()))
            && client_request
                .items
                .iter()
                .any(stravia_runtime_contract::protocol::ir::AiItem::is_compaction)
        {
            match gw
                .compaction
                .resolve(&principal, &client_request.items)
                .await
            {
                Ok(Some(source)) => {
                    for registration_id in source.record_ids {
                        observer.record(RunEvent::NativeCompactionAssociated {
                            source_generation_id: source.source_generation_id.clone(),
                            source_operation_id: Some(source.operation_id.clone()),
                            registration_id,
                        });
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if let Some(lease) = admitted_lease {
                        lease.release_uncommitted_fork().await;
                    }
                    return OrchestrationPreparation::Finished(generation_error_response(
                        error.code(),
                        &error.to_string(),
                    ));
                }
            }
        }
        ctx.extensions.insert(observer.clone());
        let compaction_records = crate::model_turn::CompactionPublications::default();
        // The ledger is constructed once at admission; a malformed run fails here
        // instead of at later extension lookups.
        let ledger = RunLedger::new(
            super::RunTerminalContext::new(
                generation_node_id,
                generation_root_id.clone(),
                Arc::clone(&client_request),
                gw.compaction.clone(),
                principal.clone(),
                compaction_records.clone(),
            ),
            compaction_records.clone(),
        );
        *ledger.child_receipts.lock() = children.receipts;
        ctx.extensions.insert(ledger.clone());
        if compact {
            let epoch = compact_history_epoch.expect("standalone compact epoch");
            let response = execute_standalone_compaction(StandaloneCompactionInput {
                gw: &gw,
                executor,
                headers: &headers,
                ingress,
                request: &request,
                principal: &principal,
                ctx: &ctx,
                observer: &observer,
                compaction_records: &compaction_records,
                history_epoch: epoch,
                prepared: compact_prepared.as_ref(),
                history_boundary_gaps,
                marker_projection,
                atomic_parent_checkpoint_id: compact_atomic_parent_checkpoint_id,
                compaction_source_generation_id,
                generation_root_id,
                parent_target: compact_parent_target,
                phase,
            })
            .await;
            return OrchestrationPreparation::Finished(response);
        }
        let processed_source_items = generation_chain_write.as_ref().map_or(
            0,
            crate::generation_chain::GenerationChainWrite::processed_input_items,
        );
        let Some(&processed_input_items) = history_boundary_gaps.get(processed_source_items) else {
            if let Some(lease) = admitted_lease {
                lease.release_uncommitted_fork().await;
            }
            return OrchestrationPreparation::Finished(hook_failure_response(
                "processed history cannot be projected into the request",
            ));
        };
        let initial_lineage = Some(crate::generation_chain::TurnLineage::for_generation(
            &principal,
            generation_chain_write.as_ref(),
            compaction_source_generation_id.clone(),
            history_boundary_gaps,
        ));
        let mut generation = GenerationChainRun {
            principal: principal.clone(),
            write: generation_chain_write,
            client_request,
            bridge_layout,
            previous_response_id: previous_response_id.clone(),
            compaction_source_generation_id,
            vendor_publications: Vec::new(),
            initial_lineage,
            marker_projection,
        };
        if warmup {
            let response =
                warmup::complete(&gw, &request, &ctx, phase, &mut generation, &ledger).await;
            phase.finish();
            return OrchestrationPreparation::Finished(response);
        }
        // 生成链已恢复继承与重置。原生查询单独交由 WebSearchHook，不包含网页读取。
        if stravia_web_search::native_web_search_requested(&request) {
            allowed.read = allowed.read.intersection(
                stravia_runtime_contract::hook::ReadExposureScope::branches(
                    false, true, true, true,
                )
                .with_history(),
            );
        }
        // 同一次准入取得 Key 偏好和项目，避免请求中途改绑时混用两份配置。
        let transparent_injections = Some(allowed.intersection(admission.auth.injections.into()));
        let session_context = stravia_runtime_contract::hook::SessionContext {
            tools_fixed: false,
            request_id: ctx.request_id.clone(),
            run_id: stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::RUN,
            ),
            interaction_id: Some(observer.interaction_id()),
            ingress,
            transport: stravia_runtime_contract::hook::TransportKind::Http,
            inherited_media_turns,
            principal,
            project_id,
            transparent_injections,
            cancellation: ctx.cancellation.clone(),
            response_id: generation.write.as_ref().map(|write| write.id().to_owned()),
            previous_response_id,
        };
        *inference_run = Some(
            match gw.hook_runtime().begin(
                session_context,
                &request,
                stravia_runtime_contract::hook::ContextCompleteness::from_request(&request),
                processed_input_items,
            ) {
                Ok(run) => run,
                Err(error) => {
                    if let Some(lease) = admitted_lease {
                        lease.release_uncommitted_fork().await;
                    }
                    return OrchestrationPreparation::Finished(hook_failure_response(error));
                }
            },
        );
        let platform_tool_display = gw.load_platform_tool_display().await;
        if let Some(run) = inference_run.as_mut() {
            if ledger.child_receipts.lock().is_some() {
                run.resume_composition();
            }
            run.set_platform_tool_display(platform_tool_display);
        }
        let projection = Some(
            ClientProjectionSession::new(
                Arc::clone(&gw.history_markers),
                generation.principal.clone(),
                ingress,
            )
            .with_upload_gateway(gw.clone())
            .with_platform_tool_display(platform_tool_display),
        );
        OrchestrationPreparation::Ready(Box::new(PreparedOrchestration {
            gw,
            executor,
            headers,
            request,
            ingress,
            ctx,
            generation,
            projection,
            ledger,
        }))
    })
}

pub(super) async fn orchestrate(
    input: RunInput,
    inference_run: &mut Option<crate::hook::InferenceRun>,
    phase: &mut PhaseTracker,
) -> Response {
    let prepared = match prepare_orchestration(input, inference_run, phase).await {
        OrchestrationPreparation::Ready(prepared) => prepared,
        OrchestrationPreparation::Finished(response) => return response,
    };
    let PreparedOrchestration {
        gw,
        executor,
        headers,
        mut request,
        ingress,
        mut ctx,
        mut generation,
        mut projection,
        ledger,
    } = *prepared;
    // 覆盖首个 Model Turn 之前的 hook、媒体投影和取消错误；已执行的轮次由共享租约保护。
    let admitted_lease = generation
        .write
        .as_ref()
        .and_then(|write| write.atomic_lease());
    let response = dispatch_pipeline_inner(DispatchContext {
        gw: gw.clone(),
        executor,
        headers,
        request: &mut request,
        ingress,
        ctx: &mut ctx,
        inference_run: &mut *inference_run,
        phase: &mut *phase,
        generation: &mut generation,
        projection: &mut projection,
        ledger: &ledger,
    })
    .await;
    phase.finish();
    if response.status().is_success() {
        let store = Arc::clone(&gw.history_markers);
        let principal = generation.principal.clone();
        let lifecycle = gw.lifecycle.clone();
        after_body_delivery(response, async move {
            let references = ledger.published_executions();
            if references.is_empty() {
                return;
            }
            lifecycle.spawn(async move {
                for reference in references {
                    if let Err(error) = store.wait_terminal(&principal, &reference).await {
                        tracing::debug!(%reference, %error, "background execution wait failed");
                    }
                }
            });
        })
    } else {
        if let Some(lease) = admitted_lease {
            lease.release_uncommitted_fork().await;
        }
        response
    }
}

async fn dispatch_pipeline_inner(context: DispatchContext<'_>) -> Response {
    let DispatchContext {
        gw,
        executor,
        headers,
        request,
        ingress,
        ctx,
        inference_run,
        phase,
        generation,
        projection,
        ledger,
    } = context;
    let mut delivery = DeliveryState::Buffered;
    let response = Box::pin(dispatch_round(
        DispatchContext {
            gw: gw.clone(),
            executor,
            headers,
            request: &mut *request,
            ingress,
            ctx: &mut *ctx,
            inference_run: &mut *inference_run,
            phase: &mut *phase,
            generation: &mut *generation,
            projection: &mut *projection,
            ledger,
        },
        &mut delivery,
    ))
    .await;
    if delivery == DeliveryState::Buffered
        && let Some(inference_run) = inference_run.as_mut()
        && let Err(error) = inference_run.flush_stream()
    {
        return hook_failure_response(error);
    }
    response
}

// 只投影可能不同的字段。保留原键、数组下标和缺省规则，让统一 diff 负责
// 新增键的顺序、指针转义和全局路径上限，而不是逐字段重建这些规则。
fn diff_ai_request_pointer_paths(before: &AiRequest, after: &AiRequest) -> Vec<String> {
    use serde_json::{Map, Value, to_value};
    use stravia_runtime_contract::protocol::ir::{AiItem, MessageContent};

    fn unchanged(a: &AiItem, b: &AiItem) -> bool {
        let (MessageContent::Text(x), MessageContent::Text(y)) = (&a.content, &b.content) else {
            // ContentBlock 没有 PartialEq，交给局部 JSON 投影比较。
            return false;
        };
        (Arc::ptr_eq(x, y) || x == y)
            && a.role == b.role
            && a.tool_calls == b.tool_calls
            && a.tool_call_id == b.tool_call_id
            && a.meta == b.meta
    }

    fn fields(a: &AiRequest, b: &AiRequest) -> serde_json::Result<Map<String, Value>> {
        let mut out = Map::new();
        if a.model != b.model {
            out.insert("model".into(), to_value(&a.model)?);
        }
        if a.instructions != b.instructions && a.instructions.is_some() {
            out.insert("instructions".into(), to_value(&a.instructions)?);
        }
        // 这些配置没有 PartialEq；按序列化语义比较（包括浮点数的符号）。
        out.insert("generation".into(), to_value(&a.generation)?);
        if a.stream.enabled != b.stream.enabled || a.stream.include_usage != b.stream.include_usage
        {
            out.insert("stream".into(), to_value(&a.stream)?);
        }
        if a.tools != b.tools {
            out.insert("tools".into(), to_value(&a.tools)?);
        }
        if a.tool_choice.is_some() || b.tool_choice.is_some() {
            out.insert("tool_choice".into(), to_value(&a.tool_choice)?);
        }
        if a.parallel_tool_calls != b.parallel_tool_calls && a.parallel_tool_calls.is_some() {
            out.insert(
                "parallel_tool_calls".into(),
                to_value(a.parallel_tool_calls)?,
            );
        }
        if a.reasoning.level != b.reasoning.level
            || a.reasoning.summary != b.reasoning.summary
            || a.reasoning.target_control != b.reasoning.target_control
        {
            out.insert("reasoning".into(), to_value(&a.reasoning)?);
        }
        if let Some(format) = &a.response_format {
            out.insert("response_format".into(), to_value(format)?);
        }
        out.insert("parameters".into(), to_value(&a.parameters)?);
        if a.provider_options != b.provider_options && !a.provider_options.is_empty() {
            out.insert("provider_options".into(), to_value(&a.provider_options)?);
        }
        if a.meta.source_protocol != b.meta.source_protocol
            || a.meta.media_routing != b.meta.media_routing
            || a.meta.vendor.ingress != b.meta.vendor.ingress
            || a.meta.vendor.egress != b.meta.vendor.egress
            || a.meta.vendor.passthrough_safe != b.meta.vendor.passthrough_safe
        {
            out.insert("meta".into(), to_value(&a.meta)?);
        }
        Ok(out)
    }

    fn project(a: &AiRequest, b: &AiRequest) -> serde_json::Result<(Value, Value)> {
        let mut left = fields(a, b)?;
        let mut right = fields(b, a)?;
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for (i, (x, y)) in a.items.iter().zip(&b.items).enumerate() {
            if !unchanged(x, y) {
                xs.resize(i, Value::Null);
                ys.resize(i, Value::Null);
                xs.push(to_value(x)?);
                ys.push(to_value(y)?);
            }
        }
        // 尾部增删只记录下标，不需要序列化新增或删除的项。
        if a.items.len() != b.items.len() {
            xs.resize(a.items.len(), Value::Null);
            ys.resize(b.items.len(), Value::Null);
        }
        if !xs.is_empty() || !ys.is_empty() {
            left.insert("items".into(), Value::Array(xs));
            right.insert("items".into(), Value::Array(ys));
        }
        Ok((Value::Object(left), Value::Object(right)))
    }

    match project(before, after) {
        Ok((left, right)) => crate::flight_recorder::diff_json_pointer_paths(&left, &right),
        Err(error) => {
            tracing::debug!(%error, "request hook diff serialization failed");
            Vec::new()
        }
    }
}

#[test]
fn diff_ai_request_pointer_paths_matches_full_value_diff() {
    use stravia_runtime_contract::protocol::ir::{
        AiItem, MessageContent, ResponseFormat, Role, ToolCall, ToolChoice,
    };
    let item = AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new("hello".into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let before = AiRequest::new("model", vec![item.clone(); 3]);
    let check = |after: &AiRequest| {
        let a = serde_json::to_value(&before).unwrap();
        let b = serde_json::to_value(after).unwrap();
        assert_eq!(
            diff_ai_request_pointer_paths(&before, after),
            crate::flight_recorder::diff_json_pointer_paths(&a, &b)
        );
        assert_eq!(
            diff_ai_request_pointer_paths(after, &before),
            crate::flight_recorder::diff_json_pointer_paths(&b, &a)
        );
    };
    let mut after = before.clone();
    check(&after);
    after.items.push(item.clone());
    check(&after);
    after = before.clone();
    after.generation.temperature = Some(0.7);
    after.parameters.top_k = Some(5);
    check(&after);
    after.items[1].content = MessageContent::Text(Arc::new("edited".into()));
    check(&after);
    after.items[2].tool_calls = Some(vec![ToolCall::json("id", "search", "{}")]);
    check(&after);
    after.items.push(item.clone());
    check(&after);
    after
        .meta
        .vendor
        .ingress
        .insert("a/b~c".into(), true.into());
    after.instructions = Some("test".into());
    after.parallel_tool_calls = Some(false);
    after.model = "other".into();
    after.stream.enabled = true;
    after.tool_choice = Some(ToolChoice::Auto);
    after.response_format = Some(ResponseFormat::JsonObject);
    after.items[0].content = MessageContent::Blocks(Vec::new());
    check(&after);
    after.items.extend(vec![item; 70]);
    check(&after);
}

async fn dispatch_round(
    context: DispatchContext<'_>,
    delivery_state: &mut DeliveryState,
) -> Response {
    let DispatchContext {
        gw,
        executor,
        headers,
        request,
        ingress,
        ctx,
        inference_run,
        phase,
        generation: generation_chain,
        projection,
        ledger,
    } = context;
    let fixed_media_plan = request.meta.media_routing.clone();
    // Request hooks run before the route is selected so a hook may change the
    // model or synthesize a response. Authorization is applied to the resulting
    // model below.
    let request_hook_pending = match phase.current() {
        Phase::Request => true,
        Phase::HiddenRound => true,
        current => {
            return hook_failure_response(format!(
                "Inference Run entered request handling in {current:?}"
            ));
        }
    };
    // 只有最初的请求阶段拒绝属于「错误的请求」；隐藏轮次/后续跟进的拒绝
    // 发生在目标选择与输出之后，仍按失败请求处理。
    let request_phase = matches!(phase.current(), Phase::Request);
    if ctx.cancellation.is_cancelled() {
        return error_response(499, "request cancelled");
    }
    let mut lineage = generation_chain.initial_lineage.take().unwrap_or_else(|| {
        crate::generation_chain::TurnLineage::for_generation(
            &generation_chain.principal,
            generation_chain.write.as_ref(),
            generation_chain.compaction_source_generation_id.clone(),
            Vec::new(),
        )
    });
    if request_hook_pending {
        let active_hook_ids = inference_run
            .as_ref()
            .map(|run| run.active_request_hook_ids())
            .unwrap_or_default();
        let observer = ctx
            .extensions
            .get::<crate::interaction_observation::RunObserver>();
        let before_snapshot =
            (observer.is_some() && !active_hook_ids.is_empty()).then(|| Arc::clone(request));
        let hook_started = std::time::Instant::now();
        let request_hook_result = inference_run
            .as_mut()
            .expect("buffered Inference Run")
            .on_request_arc_with_provenance(request)
            .await;
        let hook_duration_ms = hook_started.elapsed().as_millis() as u64;
        let request_hook_result = request_hook_result.map(|outcome| {
            lineage.after_hook(request, &outcome, &mut generation_chain.marker_projection);
            outcome.control
        });
        if let Some(observer) = observer {
            let action = match &request_hook_result {
                Ok(stravia_runtime_contract::hook::HookControl::Continue) => "continue",
                Ok(stravia_runtime_contract::hook::HookControl::Respond(_)) => "respond",
                Ok(stravia_runtime_contract::hook::HookControl::Reject(_)) => "reject",
                Ok(stravia_runtime_contract::hook::HookControl::StreamAbort { .. }) => {
                    "stream_abort"
                }
                Err(_) => "error",
            };
            let modified_pointer_paths = match before_snapshot {
                Some(before) if !Arc::ptr_eq(&before, request) => {
                    diff_ai_request_pointer_paths(&before, request)
                }
                _ => Vec::new(),
            };
            let hooks = if active_hook_ids.is_empty() {
                vec![crate::flight_recorder::HookCheckpoint {
                    hook_id: "request_pipeline".into(),
                    duration_ms: hook_duration_ms,
                    action: action.into(),
                    modified_pointer_paths,
                }]
            } else {
                let last_idx = active_hook_ids.len().saturating_sub(1);
                active_hook_ids
                    .into_iter()
                    .enumerate()
                    .map(|(idx, hook_id)| crate::flight_recorder::HookCheckpoint {
                        hook_id,
                        duration_ms: hook_duration_ms,
                        action: action.into(),
                        modified_pointer_paths: if idx == last_idx {
                            modified_pointer_paths.clone()
                        } else {
                            Vec::new()
                        },
                    })
                    .collect()
            };
            observer.record_checkpoint(
                crate::flight_recorder::DecisionCheckpoint::HookAndRedaction {
                    hooks,
                    redaction_rule_hits: Vec::new(),
                },
            );
        }
        let receipts = ledger.child_receipts.lock().take();
        let request_hook_result =
            if let (Ok(stravia_runtime_contract::hook::HookControl::Continue), Some(receipts)) =
                (&request_hook_result, receipts)
            {
                let run = inference_run.as_mut().expect("admitted run");
                let observer = ctx
                    .extensions
                    .get::<crate::interaction_observation::RunObserver>()
                    .expect("admitted observer");
                let parent = generation_chain
                    .write
                    .as_ref()
                    .expect("verified child exchange");
                run.set_route(stravia_runtime_contract::hook::RouteContext {
                    model_id: request.model.clone(),
                    provider_id: "hook".into(),
                    target_id: "hook".into(),
                    egress: Some(ingress),
                });
                let mut projected = request.clone();
                let scope = match Box::pin(run.client_tool_plan().project_for_children(
                    &gw,
                    &generation_chain.principal,
                    &mut projected,
                    &forwarded_client_headers(&headers),
                    &ctx.cancellation,
                    &ctx.deadline,
                ))
                .await
                {
                    Ok(scope) => scope,
                    Err(error) => return errors::model_turn_error_response(error),
                };
                run.select_generate_scope(scope);
                let plan = run.child_plan(&projected);
                let admission = ctx
                    .extensions
                    .get::<Arc<InferenceAdmission>>()
                    .expect("inference root admission");
                let (calls, completed) = match Box::pin(crate::tool_composition::resume(
                    &gw,
                    run,
                    plan,
                    &observer,
                    &ledger.child_delivery,
                    parent,
                    receipts,
                    &admission,
                ))
                .await
                {
                    Ok(next) => next,
                    Err(error) => {
                        return errors::composition_error_response(error, ingress);
                    }
                };
                if !completed.is_empty() {
                    let mut terminal = AiRequest::new(
                        request.model.clone(),
                        completed
                            .iter()
                            .map(|id| crate::tool_composition::carrier(id))
                            .collect(),
                    );
                    generation_chain
                        .write
                        .as_mut()
                        .expect("verified child exchange")
                        .request_mut()
                        .items
                        .extend(terminal.items.iter().cloned());
                    if let Err(error) = crate::history_marker::resolve_request_markers(
                        gw.history_markers.as_ref(),
                        &generation_chain.principal,
                        &mut terminal,
                    )
                    .await
                    {
                        return hook_failure_response(error);
                    }
                    Arc::make_mut(request).items.extend(terminal.items);
                }
                if calls.is_empty() {
                    request_hook_result
                } else {
                    ledger.terminal.mark_waiting_client();
                    let mut response = AiResponse::new(
                        stravia_runtime_contract::identifier::new_id(),
                        request.model.clone(),
                    );
                    response.stop_reason = Some("tool_calls".into());
                    response.items = calls
                        .into_iter()
                        .map(stravia_runtime_contract::protocol::ir::AiItem::function_call)
                        .collect();
                    Ok(stravia_runtime_contract::hook::HookControl::Respond(
                        Box::new(response),
                    ))
                }
            } else {
                request_hook_result
            };
        match request_hook_result {
            Ok(stravia_runtime_contract::hook::HookControl::Continue) => {}
            Ok(stravia_runtime_contract::hook::HookControl::Respond(response)) => {
                let run = inference_run.as_mut().expect("buffered Inference Run");
                let observer = ctx
                    .extensions
                    .get::<crate::interaction_observation::RunObserver>()
                    .expect("admitted Inference Run observer");
                if request_phase
                    && let Err(error) = ctx
                        .extensions
                        .get::<Arc<InferenceAdmission>>()
                        .expect("inference root admission")
                        .admit()
                        .await
                {
                    observer.mark_rejected_before_target();
                    return error.response(ingress.protocol.into());
                }
                let plan = match prepare_hook_response(
                    *response,
                    HookRespondParts {
                        request,
                        ingress,
                        inference_run: run,
                        projection: projection
                            .as_mut()
                            .expect("buffered Client Projection session"),
                        generation: generation_chain,
                        ledger,
                        phase,
                    },
                )
                .await
                {
                    Ok(plan) => plan,
                    Err(HookRespondError::Control(control)) => {
                        return render_hook_control(*control, ingress, request.stream.enabled);
                    }
                    Err(HookRespondError::Failure(message)) => {
                        return hook_failure_response(message);
                    }
                };
                let HookResponsePlan {
                    response,
                    staged_delivery,
                    pending_generation_chain,
                } = plan;
                let response = match projection
                    .as_mut()
                    .expect("buffered Client Projection session")
                    .prepare_upload_delivery(&response)
                    .await
                {
                    Ok(std::borrow::Cow::Borrowed(_)) => response,
                    Ok(std::borrow::Cow::Owned(delivered)) => delivered,
                    Err(error) => return hook_failure_response(error),
                };
                ledger.stage_visible_response(ingress, &response);
                let response = render_hook_control(
                    stravia_runtime_contract::hook::HookControl::Respond(Box::new(response)),
                    ingress,
                    request.stream.enabled,
                );
                let projection = projection
                    .take()
                    .expect("delivered Hook Client Projection session");
                return CompletionSettlement::buffered(
                    staged_delivery,
                    pending_generation_chain.map(|chain| *chain),
                    MarkerExecutions::default(),
                )
                .bind_buffered(
                    response,
                    gw.clone(),
                    projection,
                    ledger.clone(),
                    observer.clone(),
                )
                .await;
            }
            Ok(control) => {
                if request_phase
                    && matches!(
                        control,
                        stravia_runtime_contract::hook::HookControl::Reject(_)
                    )
                {
                    // 请求 Hook 拒绝的错误码由 Hook 任意指定，无法按固定码集合
                    // 归类；必须在拒绝路径显式标记「未进入 Target 选择」。
                    if let Some(observer) = ctx
                        .extensions
                        .get::<crate::interaction_observation::RunObserver>()
                    {
                        observer.mark_rejected_before_target();
                    }
                }
                return render_hook_control(control, ingress, request.stream.enabled);
            }
            Err(error) => return hook_failure_response(error),
        }
    }
    // Pin the entry media plan: hidden Model Legs re-apply it inside the
    // leg loop rather than letting per-leg stripping leak back.
    if let Some(plan) = &fixed_media_plan {
        Arc::make_mut(request).meta.media_routing = Some(plan.clone());
    }
    if request
        .meta
        .media_routing
        .as_ref()
        .is_some_and(|plan| plan.mode == MediaRoutingMode::Bridge)
        && !stabilize_media_generation_chain(generation_chain, Arc::make_mut(request))
    {
        return coded_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "media_response_chain_invalid",
            "Media bridge could not prepare the request",
        );
    }
    if let Err(response) = enter_phase(phase, Phase::Selecting) {
        return *response;
    }

    let outcome = Box::pin(execute_shared_model_turn(SharedModelTurnInput {
        executor: Arc::clone(&executor),
        gateway: &gw,
        request,
        ingress,
        request_context: ctx,
        inference_run,
        phase,
        generation: generation_chain.clone(),
        headers: &headers,
        projection,
        ledger,
        lineage,
    }))
    .await;
    *delivery_state = outcome.delivery;
    *outcome.response
}

struct AcquireTurnInput<'a> {
    executor: &'a dyn ModelTurnExecutor,
    headers: &'a HeaderMap,
    request: &'a Arc<AiRequest>,
    request_context: &'a RequestContext,
    ledger: &'a RunLedger,
    generation: &'a mut GenerationChainRun,
    lineage: crate::generation_chain::TurnLineage,
    run: &'a mut crate::hook::InferenceRun,
}

async fn acquire_turn_raw(
    input: AcquireTurnInput<'_>,
) -> Result<ModelTurn, stravia_runtime_contract::model_turn::ModelTurnError> {
    let AcquireTurnInput {
        executor,
        headers,
        request,
        request_context,
        ledger,
        generation,
        mut lineage,
        run,
    } = input;
    lineage.set_exposed_tools(run.exposed_tool_names().collect());
    let mut turn_input = TurnInput::new(generation.principal.clone(), run.model_request(request))
        .with_execution(
            request_context.cancellation.clone(),
            request_context.deadline.clone(),
        )
        .with_observer(
            request_context
                .extensions
                .get::<crate::interaction_observation::RunObserver>()
                .expect("admitted Inference Run observer"),
        )
        .with_extra_headers(forwarded_client_headers(headers))
        .with_lineage(lineage);
    turn_input.client_tools = Some(run.client_tool_plan());
    if let Some(alias) = run.offer_tool_feedback(request) {
        turn_input = turn_input.with_tool_feedback_alias(alias);
    }
    turn_input.compaction_records = ledger.compaction_records.clone();
    turn_input.root_request = request_context
        .extensions
        .get::<crate::rpm::RootRequest>()
        .expect("admitted root RPM context");

    turn_input.inference_admission = request_context.extensions.get::<Arc<InferenceAdmission>>();
    let effective_request = Arc::clone(request);
    use tracing::Instrument as _;
    let span = tracing::info_span!(target: "stravia::perf", "proxy.model_turn.acquire", status = tracing::field::Empty);
    let first_attempt = executor.execute(turn_input).instrument(span.clone()).await;
    span.record(
        "status",
        if first_attempt.is_ok() {
            "completed"
        } else {
            "error"
        },
    );
    drop(span);
    let turn = first_attempt?;
    if let Some(write) = generation.write.as_mut() {
        let mut client_view = generation
            .marker_projection
            .client_shaped_request(effective_request, write.request());
        run.restore_client_tools(&mut client_view, write.request());
        write.observe_effective(client_view);
    }
    Ok(turn)
}

async fn acquire_turn(input: AcquireTurnInput<'_>) -> Result<ModelTurn, RoundOutcome> {
    let request_context = input.request_context;
    acquire_turn_raw(input)
        .await
        .map_err(|error| buffered_response(model_turn_execute_failure(request_context, error)))
}

async fn execute_shared_model_turn(input: SharedModelTurnInput<'_>) -> RoundOutcome {
    let SharedModelTurnInput {
        executor,
        gateway,
        request,
        ingress,
        request_context,
        inference_run,
        phase,
        mut generation,
        headers,
        projection,
        ledger,
        lineage,
    } = input;
    let turn = match Box::pin(acquire_turn(AcquireTurnInput {
        executor: executor.as_ref(),
        headers,
        request,
        request_context,
        ledger,
        generation: &mut generation,
        lineage,
        run: inference_run
            .as_mut()
            .expect("Inference Run before Model Turn"),
    }))
    .await
    {
        Ok(turn) => turn,
        Err(outcome) => return outcome,
    };
    inference_run
        .as_mut()
        .expect("Inference Run before Model Turn output")
        .set_route(turn.route.clone());
    if let Err(response) = enter_phase(phase, Phase::Calling) {
        return buffered_response(*response);
    }

    if request.stream.enabled {
        return Box::pin(stream::handle_model_turn_stream(
            stream::ModelTurnStreamInput {
                turn,
                executor: Arc::clone(&executor),
                gateway: gateway.clone(),
                headers: headers.clone(),
                ingress,
                request_context: request_context.clone(),
                request: request.clone(),
                generation,
                inference_run: inference_run.take().expect("live Inference Run"),
                phase: std::mem::replace(phase, PhaseTracker::at(Phase::Finished)),
                projection: projection.take().expect("live Client Projection session"),
                ledger: ledger.clone(),
            },
        ))
        .await;
    }

    let fixed_media_plan = request.meta.media_routing.clone();
    let observer = request_context
        .extensions
        .get::<crate::interaction_observation::RunObserver>()
        .expect("admitted Inference Run observer")
        .clone();
    let mut turn = turn;
    let prepared = 'legs: loop {
        let projection_session = projection
            .as_mut()
            .expect("buffered Client Projection session");
        let run = inference_run.as_mut().expect("buffered Inference Run");
        let mut leg = ModelLegConsume::begin(
            LegEnv {
                gateway,
                generation: &generation,
                ingress,
                observer: &observer,
            },
            &turn,
            run,
            projection_session,
            LegPolicy {
                emit_live: false,
                early_platform: true,
            },
        );
        let mut hook_leg = HookLegGuard::new(run);
        let mut ops = LegOps::Buffered(BufferedLegOps { ledger });
        let mut output = turn.output;
        while let Some(event) = output.next().await {
            match leg.feed(hook_leg.run_mut(), event) {
                LegReaction::Absorbed => {}
                LegReaction::Emit(deltas) => {
                    match leg
                        .perform_emit(&mut ops, hook_leg.run_mut(), projection_session, deltas)
                        .await
                    {
                        LegFlow::Failed(failure) => {
                            return render_leg_failure(
                                failure,
                                request,
                                ingress,
                                false,
                                ClientOutputCommit::Pending,
                            );
                        }
                        LegFlow::Open | LegFlow::Disrupted(_) | LegFlow::Faulted => {}
                    }
                }
                LegReaction::Ended => break,
                LegReaction::Failed(failure) => {
                    return render_leg_failure(
                        failure,
                        request,
                        ingress,
                        false,
                        ClientOutputCommit::Pending,
                    );
                }
            }
        }
        match leg
            .seal(&mut ops, projection_session, hook_leg.close().await, false)
            .await
        {
            SealOutcome::Ready => {}
            SealOutcome::Failed(failure) => {
                return render_leg_failure(
                    failure,
                    request,
                    ingress,
                    false,
                    ClientOutputCommit::Pending,
                );
            }
            SealOutcome::Disrupted(_) | SealOutcome::Aborted => {
                unreachable!("buffered Model Leg emit cannot disrupt")
            }
        }
        match leg
            .advance(
                &mut ops,
                LegParts {
                    request: &mut *request,
                    run: hook_leg.run_mut(),
                    phase: &mut *phase,
                    projection: &mut *projection_session,
                    ledger,
                },
                FollowupEnv {
                    executor: executor.as_ref(),
                    headers,
                    request_context,
                    generation: &mut generation,
                    fixed_media_plan: fixed_media_plan.as_ref(),
                },
            )
            .await
        {
            LegAdvance::Ready(prepared) => break 'legs *prepared,
            LegAdvance::NextLeg(next) => {
                turn = *next;
            }
            LegAdvance::HookResponse(plan) => {
                let HookResponsePlan {
                    response,
                    staged_delivery,
                    pending_generation_chain,
                } = *plan;
                let response = match projection_session.prepare_upload_delivery(&response).await {
                    Ok(std::borrow::Cow::Borrowed(_)) => response,
                    Ok(std::borrow::Cow::Owned(delivered)) => delivered,
                    Err(error) => return buffered_response(hook_failure_response(error)),
                };
                ledger.stage_visible_response(ingress, &response);
                let response = render_hook_control(
                    stravia_runtime_contract::hook::HookControl::Respond(Box::new(response)),
                    ingress,
                    false,
                );
                let projection_session = projection
                    .take()
                    .expect("delivered Hook Client Projection session");
                return buffered_response(
                    CompletionSettlement::buffered(
                        staged_delivery,
                        pending_generation_chain.map(|chain| *chain),
                        MarkerExecutions::default(),
                    )
                    .bind_buffered(
                        response,
                        gateway.clone(),
                        projection_session,
                        ledger.clone(),
                        observer.clone(),
                    )
                    .await,
                );
            }
            LegAdvance::StreamError(error) => {
                return buffered_response(buffered_stream_error_response(&error));
            }
            LegAdvance::Outcome(outcome) => return outcome,
            LegAdvance::Failed(failure) => {
                return render_leg_failure(
                    failure,
                    request,
                    ingress,
                    false,
                    ClientOutputCommit::Pending,
                );
            }
            LegAdvance::Disrupted(_) | LegAdvance::Aborted => {
                unreachable!("buffered Model Leg emit cannot disrupt")
            }
        }
    };
    let route = turn.route.clone();

    let PreparedDelivery {
        response: prepared_response,
        staged_delivery,
        pending_generation_chain,
        background_executions,
        started_executions,
    } = prepared;
    let projection_session = projection
        .as_mut()
        .expect("buffered Client Projection session");
    let mut delivery = if request.stream.enabled {
        DeliveryAdapter::buffered_stream(ingress, route.egress)
    } else {
        DeliveryAdapter::non_stream(ingress, route.egress)
    };
    let client_response = match projection_session
        .prepare_upload_delivery(&prepared_response)
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return buffered_response(render_completion_failure(
                CompletionFailure::hook(error, ClientOutputCommit::Pending),
                ingress,
                request.stream.enabled,
            ));
        }
    };
    ledger.stage_visible_response(ingress, client_response.as_ref());
    let mut delivered = delivery.deliver_canonical(client_response.as_ref(), StatusCode::OK);
    if delivered.progress != BufferedDeliveryProgress::Prepared {
        return buffered_response(delivered.response);
    }
    {
        let observer = request_context
            .extensions
            .get::<crate::interaction_observation::RunObserver>()
            .expect("admitted Inference Run observer");
        let projection_session = projection
            .take()
            .expect("delivered buffered Client Projection session");
        delivered.response = CompletionSettlement::buffered(
            staged_delivery,
            pending_generation_chain,
            MarkerExecutions::take(background_executions, started_executions, inference_run),
        )
        .bind_buffered(
            delivered.response,
            gateway.clone(),
            projection_session,
            ledger.clone(),
            observer,
        )
        .await;
    }
    buffered_response(delivered.response)
}
