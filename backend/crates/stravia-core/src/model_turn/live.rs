use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{Stream, stream};
use tracing::Instrument;

mod lifecycle;
use lifecycle::OutputLifecycle;

use super::provider::{AttemptCostContext, AttemptObservation};
use super::{
    CanonicalEvent, ModelTurn, ModelTurnAuthorization, ModelTurnError, ModelTurnExecutor,
    TargetIdentity, TurnInput, VendorPublication,
};
use crate::Gateway;
use crate::error::GatewayError;
use crate::interaction_observation::RunEvent;
use crate::plugin::execution::{ModelTurnRegistration, PreparedVendorExecution};
use crate::plugin::{VendorCallContext, VendorExecution, VendorPublicationFence};
use crate::proxy::security::Security;
use crate::router::{
    AttemptFailureDisposition, RouteAttemptContext, RouteAttemptPolicy, RoutePolicyState,
    SelectedTarget, selected_target_key,
};
use crate::router::{ContinuationLookup, ContinuationTarget};
use stravia_runtime_contract::Deadline;
use stravia_runtime_contract::hook::{GenerateExposureScope, ReadExposureScope, RouteContext};
use stravia_runtime_contract::protocol::ir::AiError;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;
use stravia_runtime_contract::protocol::ir::request::MediaRoutingMode;
use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, ReasoningSummary};
use stravia_runtime_contract::thinking::ThinkingLevel;
use stravia_vendor_runtime::RuntimeError;
use stravia_vendor_sdk::{
    AiErrorKind, Capability, ErrorKind, TRANSPORT_PREFERENCE_METADATA_KEY, TransportFailure,
    TransportPreference,
};

#[derive(Clone)]
pub struct LiveModelTurnExecutor {
    gateway: Gateway,
    continuation: Arc<dyn ContinuationLookup>,
    selector: crate::router::RouteSelector,
}

impl LiveModelTurnExecutor {
    pub fn new(gateway: Gateway, continuation: Arc<dyn ContinuationLookup>) -> Self {
        let selector = crate::router::RouteSelector::new(
            gateway.storage.clone(),
            gateway.cache_affinity.clone(),
            continuation.clone(),
            gateway.route_policy_state.clone(),
            gateway.custom_currency.clone(),
        )
        .with_worker_registry(gateway.worker_connection_registry.clone());
        Self {
            gateway,
            continuation,
            selector,
        }
    }
}

#[async_trait]
impl ModelTurnExecutor for LiveModelTurnExecutor {
    #[tracing::instrument(
        target = "stravia::perf",
        name = "model_turn.execute",
        skip_all,
        fields(status)
    )]
    async fn execute(&self, mut input: TurnInput) -> Result<ModelTurn, ModelTurnError> {
        if input.cancellation.is_cancelled() {
            return Err(interruption_error(&input.deadline));
        }
        if !input.attachments_normalized {
            tokio::select! {
                biased;
                _ = input.cancellation.cancelled() => return Err(interruption_error(&input.deadline)),
                () = input.deadline.wait() => return Err(ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded")),
                result = crate::media::ingest::normalize_shared_request(&self.gateway, &input.principal, &mut input.request, &input.cancellation) => result.map_err(attachment_ingest_error)?,
            }
        }
        let admission_cancellation = input.cancellation.clone();
        let admission_deadline = input.deadline.clone();
        let prompt_admissions = self.gateway.storage.prompt_admissions();
        let admitted_lineage = tokio::select! {
            biased;
            _ = admission_cancellation.cancelled() => return Err(interruption_error(&admission_deadline)),
            () = admission_deadline.wait() => return Err(ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded")),
            result = crate::generation_chain::TurnLineage::admit_for_execution(
                input.lineage.take(),
                prompt_admissions.as_ref(),
                self.gateway.storage.vendor_plugins(),
                &self.gateway.compaction,
                &input.principal,
                &input.request,
                &input.cancellation,
            ) => result.map_err(crate::generation_chain::TurnLineageError::into_model_turn_error)?,
        };
        let estimated_input_tokens =
            crate::router::selection::estimate_uncached_input_tokens(&input.request);
        let model_turn_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::TRN,
        );
        let operation_started = Instant::now();
        let standalone = input.purpose == super::ModelTurnPurpose::Compact;
        let observer = input.observer.clone();
        if standalone && let Some(observer) = &observer {
            observer.record(RunEvent::CompactionOperation {
                operation_id: model_turn_id.clone(),
                model_turn_id: model_turn_id.clone(),
                attempt_id: None,
                mode: crate::interaction_observation::CompactionMode::Standalone,
                phase: crate::interaction_observation::CompactionPhase::Started,
                source_generation_id: None,
                source_operation_id: None,
                registration_id: None,
                duration_ms: None,
                error_code: None,
            });
        }
        if let Some(observer) = &observer {
            let (route_id, model_display_name, route_purpose) = self
                .gateway
                .model_cache
                .read()
                .await
                .resolve(&input.request.model)
                .map(|route| {
                    (
                        route.id.to_string(),
                        Some(route.effective_display_name().to_owned()),
                        route.purpose,
                    )
                })
                .unwrap_or_else(|| (input.request.model.clone(), None, None));
            observer.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: model_turn_id.clone(),
                route_id,
                model_display_name,
                route_purpose,
                estimated_input_tokens: i64::try_from(estimated_input_tokens).ok(),
            });
        }
        let mut terminal = Some(ModelTurnTerminal {
            observer: observer.clone(),
            model_turn_id: model_turn_id.clone(),
            standalone,
            operation_started,
            span: Some(tracing::Span::current()),
            finished: false,
        });
        let lease_failure = admitted_lineage.atomic_lease().cloned();
        let interruption = |deadline: &Deadline| {
            lease_failure
                .as_ref()
                .and_then(|lease| lease.failure())
                .map_or_else(
                    || interruption_error(deadline),
                    |failure| ModelTurnError::new("atomic_state_unavailable", failure.to_string()),
                )
        };
        let result = if input.cancellation.is_cancelled() {
            Err(interruption(&input.deadline))
        } else if input.deadline.is_exceeded() {
            Err(ModelTurnError::new(
                "deadline_exceeded",
                "Model Turn deadline exceeded",
            ))
        } else {
            let deadline = input.deadline.clone();
            let cancellation = input.cancellation.clone();
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    Err(interruption(&deadline))
                }
                () = deadline.wait() => {
                    Err(ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded"))
                }
                result = async {
                    let trace = input.request.meta.redaction.clone();
                    let principal = input.principal.clone();
                    let redaction = &self.gateway.redaction;
                    let (sealed_lineage, mappings) = admitted_lineage
                        .seal_before_redaction(
                            &mut input.request,
                            &self.gateway.compaction,
                            &principal,
                            async |request| redaction.protect(&principal, request, observer.as_ref()).await,
                        )
                        .await?;
                    if let Some(observer) = &observer {
                        observer.protect_secrets(mappings.iter().map(|mapping| mapping.secret.as_str()));
                        observer.publish_user_input();
                    }
                    // Redaction can change item bytes; otherwise reuse the serialized estimate
                    // from Model Turn start instead of serializing a large prompt twice.
                    let routing_estimate = if mappings.is_empty() {
                        estimated_input_tokens
                    } else {
                        crate::router::selection::estimate_uncached_input_tokens(&input.request)
                    };
                    let registrations = input.compaction_records.clone();
                    let compaction_facts = sealed_lineage.compaction_stream_facts();
                    let stream_lease = compaction_facts.atomic_lease.clone();
                    let mut turn = execute_inner(
                        self.clone(),
                        input,
                        sealed_lineage,
                        model_turn_id.clone(),
                        routing_estimate,
                    )
                    .await?;
                    turn.output = self.gateway.redaction.restore_stream(turn.output, mappings, trace.clone(), observer.as_ref());
                    let thinking_source = turn.target.thinking_source();
                    {
                        use futures::StreamExt;
                        turn.output = Box::pin(turn.output.map(move |mut event| {
                            match &mut event {
                                Ok(CanonicalEvent::Completed(response)) => {
                                    thinking_source.stamp_response(response);
                                }
                                Ok(CanonicalEvent::Delta(AiStreamDelta::ItemDone { item, .. }))
                                    if matches!(
                                    &item.content,
                                    stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks)
                                        if blocks.iter().any(|block| matches!(
                                            block,
                                            stravia_runtime_contract::protocol::ir::ContentBlock::Thinking { .. }
                                                | stravia_runtime_contract::protocol::ir::ContentBlock::Reasoning { .. }
                                                | stravia_runtime_contract::protocol::ir::ContentBlock::RedactedThinking { .. }
                                        ))
                                ) => thinking_source.stamp_item(item),
                                _ => {}
                            }
                            event
                        }));
                    }
                    turn.output = register_compaction_stream(CompactionStreamSpec {
                        output: turn.output,
                        compaction: self.gateway.compaction.clone(),
                        principal: principal.clone(),
                        target: crate::compaction::CompactionTarget { target_key: turn.target.target_id.clone(), namespace: turn.target.namespace.clone(), model: turn.target.actual_model.clone(), protocol: turn.target.protocol_hint.clone() },
                        source_generation_id: compaction_facts.source_generation_id,
                        source_record_ids: compaction_facts.source_record_ids,
                        model_turn_id: model_turn_id.clone(),
                        registrations,
                        atomic_lease: compaction_facts.atomic_lease,
                        user_prompt_metadata: compaction_facts.user_prompt_metadata,
                        source_window: compaction_facts.source_window,
                        logical_turn: compaction_facts.logical_turn,
                        source_history: compaction_facts.source_history,
                        observer: observer.clone(),
                        incoming_states: compaction_facts.incoming_states,
                        operation_started,
                        publication: turn.target.publication.clone(),
                    });
                    if let Some(lease) = stream_lease.clone() {
                        use futures::StreamExt;
                        turn.output = Box::pin(turn.output.map(move |event| match event {
                            Err(error) => Err(lease.failure().map_or(error, |failure| {
                                ModelTurnError::new("atomic_state_unavailable", failure.to_string())
                            })),
                            ok => ok,
                        }));
                    }
                    turn.output = completion_stream(CompletionStreamSpec {
                        output: turn.output,
                        redaction: self.gateway.redaction.clone(),
                        principal,
                        trace,
                        cancellation: cancellation.clone(),
                        deadline: deadline.clone(),
                        publication: turn.target.publication.clone(),
                        atomic_lease: stream_lease,
                        terminal: terminal.take().expect("Model Turn terminal owner"),
                    });
                    Ok::<_, ModelTurnError>(turn)
                } => result,
            }
        };
        if let Err(error) = &result {
            terminal
                .as_mut()
                .expect("Model Turn terminal owner")
                .finish(&error.code);
        }
        result
    }
}

struct CompactionStreamSpec {
    output: super::CanonicalEventStream,
    compaction: crate::compaction::Compaction,
    principal: stravia_runtime_contract::Principal,
    target: crate::compaction::CompactionTarget,
    source_generation_id: Option<String>,
    source_record_ids: Vec<String>,
    model_turn_id: String,
    registrations: super::CompactionPublications,
    atomic_lease: Option<crate::plugin::atomic_lease::AtomicLeaseGuard>,
    user_prompt_metadata: Option<crate::generation_chain::UserPromptMetadata>,
    source_window: Option<crate::generation_chain::VirtualWindow>,
    logical_turn: Option<crate::generation_chain::LogicalTurn>,
    source_history: crate::generation_chain::SourceHistoryProof,
    observer: Option<crate::interaction_observation::RunObserver>,
    incoming_states: Vec<serde_json::Value>,
    operation_started: Instant,
    publication: Option<VendorPublication>,
}

fn register_compaction_stream(spec: CompactionStreamSpec) -> super::CanonicalEventStream {
    use crate::interaction_observation::{CompactionMode, CompactionPhase};
    use futures::StreamExt;
    use stravia_runtime_contract::protocol::ir::canonical::native_compaction_item;
    let operation_started = spec.operation_started;
    let state = (
        spec.output,
        spec.compaction,
        spec.principal,
        spec.target,
        spec.source_generation_id,
        spec.source_record_ids,
        spec.model_turn_id,
        spec.registrations,
        spec.atomic_lease,
        spec.user_prompt_metadata,
        spec.source_window,
        spec.logical_turn,
        spec.source_history,
        spec.observer,
        spec.incoming_states,
        spec.publication,
        false,
    );
    Box::pin(stream::unfold(state, move |mut state| async move {
        let (
            output,
            compaction,
            principal,
            target,
            source_generation_id,
            source_record_ids,
            model_turn_id,
            registrations,
            atomic_lease,
            user_prompt_metadata,
            source_window,
            logical_turn,
            source_history,
            observer,
            seen,
            publication,
            failed,
        ) = &mut state;
        if *failed {
            return None;
        }
        let mut event = output.next().await?;
        let unseen = |item: &&stravia_runtime_contract::protocol::ir::AiItem| {
            item.is_compaction()
                && native_compaction_item(item).is_some_and(|wire| !seen.contains(&wire))
        };
        let (items, window, mode) = match &event {
            Ok(CanonicalEvent::Delta(AiStreamDelta::ItemDone { item, .. })) if unseen(&item) => {
                (vec![item.clone()], Vec::new(), CompactionMode::Inline)
            }
            Ok(CanonicalEvent::Compacted(response)) => (
                response.items.iter().filter(unseen).cloned().collect(),
                response.items.clone(),
                CompactionMode::Standalone,
            ),
            Ok(CanonicalEvent::Completed(response)) => (
                response.items.iter().filter(unseen).cloned().collect(),
                Vec::new(),
                CompactionMode::Inline,
            ),
            _ => (Vec::new(), Vec::new(), CompactionMode::Inline),
        };
        let groups = if matches!(mode, CompactionMode::Standalone) {
            if items.is_empty() {
                Vec::new()
            } else {
                vec![(items, window)]
            }
        } else {
            items
                .into_iter()
                .map(|item| (vec![item.clone()], vec![item]))
                .collect()
        };
        for (state_items, window) in groups {
            let operation_id = if matches!(mode, CompactionMode::Standalone) {
                model_turn_id.clone()
            } else {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::CMP,
                )
            };
            let operation_event =
                |phase, registration_id, error_code| RunEvent::CompactionOperation {
                    operation_id: operation_id.clone(),
                    model_turn_id: model_turn_id.clone(),
                    attempt_id: None,
                    mode: mode.clone(),
                    phase,
                    source_generation_id: source_generation_id.clone(),
                    source_operation_id: None,
                    registration_id,
                    duration_ms: matches!(mode, CompactionMode::Standalone)
                        .then(|| operation_started.elapsed().as_millis() as i64),
                    error_code,
                };
            if matches!(mode, CompactionMode::Inline)
                && let Some(observer) = observer
            {
                observer.record(operation_event(CompactionPhase::Started, None, None));
            }
            let native_states = state_items
                .iter()
                .filter_map(native_compaction_item)
                .collect::<Vec<_>>();
            let publication_state = state_items[0].clone();
            let _publication_guard = match publication.as_ref() {
                Some(publication) => match publication.write_fence().await {
                    Ok(guard) => guard,
                    Err(_) => {
                        event = Err(ModelTurnError::new(
                            "cancelled",
                            "Vendor result can no longer be published",
                        ));
                        *failed = true;
                        break;
                    }
                },
                None => {
                    event = Err(ModelTurnError::new(
                        "vendor_publication_missing",
                        "Vendor result has no publication fence",
                    ));
                    *failed = true;
                    break;
                }
            };
            let atomic_checkpoint_id = if let Some(lease) = atomic_lease.as_ref() {
                let checkpoint =
                    stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
                if let Err(error) = lease.checkpoint(&checkpoint).await {
                    event = Err(ModelTurnError::new(
                        "atomic_state_unavailable",
                        error.to_string(),
                    ));
                    *failed = true;
                    break;
                }
                Some(checkpoint)
            } else {
                None
            };
            let result = compaction
                .register(
                    principal,
                    crate::compaction::CompactionRegistration {
                        source_generation_id: source_generation_id.clone(),
                        source_record_ids: source_record_ids.clone(),
                        operation_id: operation_id.clone(),
                        atomic_checkpoint_id,
                        user_prompt_metadata: user_prompt_metadata.clone(),
                        source_window: *source_window,
                        logical_turn: *logical_turn,
                        source_history: Some(*source_history),
                        target: target.clone(),
                        window,
                        state_items,
                    },
                )
                .await;
            match result {
                Ok(record) => {
                    registrations.lock().push(super::CompactionPublication {
                        record_id: record.id.clone(),
                        operation_id: operation_id.clone(),
                        model_turn_id: model_turn_id.clone(),
                        mode: mode.clone(),
                        source_generation_id: source_generation_id.clone(),
                        state: publication_state,
                        receipt: super::CompactionReceipt::Pending,
                    });
                    seen.extend(native_states);
                    if let Some(observer) = observer {
                        observer.record(operation_event(
                            CompactionPhase::Registered,
                            Some(record.id.clone()),
                            None,
                        ));
                    }
                    // Each subsequent state is a new immutable boundary descending from this one.
                    source_record_ids.clear();
                    source_record_ids.push(record.id);
                }
                Err(error) => {
                    if let Some(observer) = observer {
                        observer.record(operation_event(
                            CompactionPhase::Failed,
                            None,
                            Some(error.code().to_owned()),
                        ));
                    }
                    event = Err(ModelTurnError::new(error.code(), error.to_string()));
                    *failed = true;
                    break;
                }
            }
        }
        Some((event, state))
    }))
}

struct ModelTurnTerminal {
    observer: Option<crate::interaction_observation::RunObserver>,
    model_turn_id: String,
    standalone: bool,
    operation_started: Instant,
    // Model Turn 只有收到语义终态才结束；execute 返回的只是流头。
    span: Option<tracing::Span>,
    finished: bool,
}

impl ModelTurnTerminal {
    fn finish(&mut self, status: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(span) = self.span.take() {
            span.record(
                "status",
                match status {
                    "completed" => "completed",
                    "cancelled" => "cancelled",
                    _ => "error",
                },
            );
        }
        if let Some(observer) = &self.observer {
            observer.record(RunEvent::ModelTurnFinished {
                retention_detached: false,
                model_turn_id: self.model_turn_id.clone(),
                status: status.to_owned(),
            });
            if self.standalone && status != "completed" {
                observer.record(RunEvent::CompactionOperation {
                    operation_id: self.model_turn_id.clone(),
                    model_turn_id: self.model_turn_id.clone(),
                    attempt_id: None,
                    mode: crate::interaction_observation::CompactionMode::Standalone,
                    phase: crate::interaction_observation::CompactionPhase::Failed,
                    source_generation_id: None,
                    source_operation_id: None,
                    registration_id: None,
                    duration_ms: Some(self.operation_started.elapsed().as_millis() as i64),
                    error_code: Some(status.to_owned()),
                });
            }
        }
    }
}

impl Drop for ModelTurnTerminal {
    fn drop(&mut self) {
        self.finish("cancelled");
    }
}

struct CompletionStreamSpec {
    output: super::CanonicalEventStream,
    redaction: crate::reversible_redaction::ReversibleRedaction,
    principal: stravia_runtime_contract::Principal,
    trace: stravia_runtime_contract::redaction::RedactionTrace,
    cancellation: stravia_runtime_contract::CancellationToken,
    deadline: Deadline,
    publication: Option<VendorPublication>,
    atomic_lease: Option<crate::plugin::atomic_lease::AtomicLeaseGuard>,
    terminal: ModelTurnTerminal,
}

fn completion_stream(spec: CompletionStreamSpec) -> super::CanonicalEventStream {
    use futures::StreamExt;

    let CompletionStreamSpec {
        output,
        redaction,
        principal,
        trace,
        cancellation,
        deadline,
        publication,
        atomic_lease,
        terminal,
    } = spec;
    // Unfold retains its pending future in the stream, not in the caller's next()
    // future. Pausing consumption cannot restart a publication already in flight.
    let state = (
        output,
        redaction,
        principal,
        trace,
        cancellation,
        publication,
        atomic_lease,
        terminal,
    );
    Box::pin(stream::unfold(state, move |mut state| {
        let deadline = deadline.clone();
        async move {
        let (output, redaction, principal, trace, cancellation, publication, atomic_lease, terminal) =
            &mut state;
        if terminal.finished {
            return None;
        }
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(if deadline.is_exceeded() {
                ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded")
            } else {
                ModelTurnError::new("cancelled", "Model Turn cancelled")
            }),
            () = deadline.wait() => Err(ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded")),
            result = async {
                match output.next().await {
                    Some(Ok(CanonicalEvent::Completed(response))) => {
                        // restore_stream has already yielded every trailing delta.
                        // Read the shared trace here, not when the turn was constructed.
                        let _publication_guard = publication
                            .as_ref()
                            .ok_or_else(|| ModelTurnError::new(
                                "vendor_publication_missing",
                                "Vendor result has no publication fence",
                            ))?
                            .write_fence()
                            .await
                            .map_err(|_| ModelTurnError::new(
                                "cancelled",
                                "Vendor result can no longer be published",
                            ))?;
                        redaction.publish(principal, trace).await?;
                        Ok(CanonicalEvent::Completed(response))
                    }
                    Some(Ok(CanonicalEvent::Compacted(response))) => {
                        let _publication_guard = publication
                            .as_ref()
                            .ok_or_else(|| ModelTurnError::new(
                                "vendor_publication_missing",
                                "Vendor result has no publication fence",
                            ))?
                            .write_fence()
                            .await
                            .map_err(|_| ModelTurnError::new(
                                "cancelled",
                                "Vendor result can no longer be published",
                            ))?;
                        redaction.publish(principal, trace).await?;
                        Ok(CanonicalEvent::Compacted(response))
                    }
                    Some(result) => result,
                    None => Err(ModelTurnError::new("model_stream_incomplete", "Model Turn stream ended before completion")),
                }
            } => result,
        };
        // The publication future may have made cancellation/deadline ready during
        // its final poll. Success is still provisional until this last decision.
        let result = if deadline.is_exceeded() {
            Err(ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded"))
        } else if cancellation.is_cancelled() {
            Err(ModelTurnError::new("cancelled", "Model Turn cancelled"))
        } else {
            result
        };
        match &result {
            Ok(CanonicalEvent::Completed(_)) => {
                // 只采信脱敏发布与末次取消检查之后的推理终态，先于消费者建立 checkpoint。
                if let (Some(lease), Some(publication)) = (atomic_lease, publication) {
                    lease.complete_model_turn((*publication.provider).clone());
                }
                terminal.finish("completed");
            }
            Ok(CanonicalEvent::Compacted(_)) => terminal.finish("completed"),
            Err(error) => terminal.finish(&error.code),
            Ok(CanonicalEvent::Delta(AiStreamDelta::StreamError { .. })) => terminal.finish("failed"),
            Ok(CanonicalEvent::Delta(AiStreamDelta::UnexpectedEof)) => terminal.finish("model_stream_incomplete"),
            Ok(CanonicalEvent::Delta(_)) => {}
        }
        Some((result, state))
        }
    }).fuse())
}

fn execute_inner(
    executor: LiveModelTurnExecutor,
    input: TurnInput,
    lineage: crate::generation_chain::SealedTurnLineage,
    model_turn_id: String,
    routing_estimate: u64,
) -> impl Future<Output = Result<ModelTurn, ModelTurnError>> + Send {
    // 在构造边界装箱，避免把准备、重试和派发状态逐层嵌入外层 select 的栈帧。
    Box::pin(async move {
        let registration = lineage.model_turn_registration(model_turn_id.clone());
        let gateway = &executor.gateway;
        let route = {
            let cache = gateway.model_cache.read().await;
            match input.authorization {
                ModelTurnAuthorization::RouteBinding => cache.resolve(&input.request.model),
                ModelTurnAuthorization::CapabilityGrant | ModelTurnAuthorization::AdminInternal => {
                    cache
                        .models
                        .iter()
                        .find(|route| route.id.as_str() == input.request.model.as_str())
                }
            }
            .cloned()
        }
        .ok_or_else(|| ModelTurnError::new("model_not_found", "Model is unavailable"))?;

        if matches!(
            input.authorization,
            ModelTurnAuthorization::CapabilityGrant | ModelTurnAuthorization::AdminInternal
        ) && stravia_media::contains_images(&input.request)
            && !stravia_protocol_codec::codec::open_responses::hosted_image_generation_requested(
                &input.request,
            )
            && !crate::media::model_is_image_capable(gateway, &route).await
        {
            return Err(ModelTurnError::new(
                "media_understanding_unavailable",
                "Media Understanding is unavailable",
            ));
        }

        let security = Security::new(gateway.storage.auth());
        let _access = match input.authorization {
            ModelTurnAuthorization::RouteBinding => {
                security
                    .authorize_principal_model(&input.principal, &route)
                    .await
            }
            ModelTurnAuthorization::CapabilityGrant => {
                security
                    .authorize_principal_capability(&input.principal)
                    .await
            }
            ModelTurnAuthorization::AdminInternal => Ok(crate::proxy::security::ModelAccessGrant {
                api_key_id: None,
                api_key_name: None,
            }),
        }
        .map_err(model_turn_gateway_error)?;

        // 客户端推理只在最终模型通过授权后受理。内部能力调用不携带推理根。
        if let Some(admission) = &input.inference_admission {
            admission
                .admit()
                .await
                .map_err(|error| ModelTurnError::new(error.code(), error.to_string()))?;
        }

        let prefix_view = stravia_runtime_contract::protocol::ir::CanonicalPrefixView::for_request(
            lineage.prefix_view(),
            &input.request,
        );
        let native_compaction_requested = input.purpose == super::ModelTurnPurpose::Compact
            || stravia_protocol_codec::codec::compaction::native_compaction_requested(
                &input.request,
            );
        let mut last_error: Option<AttemptFailure> = None;
        let mut excluded = std::collections::HashSet::new();
        let mut excluded_vendors = std::collections::HashSet::<String>::new();
        'targets: loop {
            if input.cancellation.is_cancelled() {
                return Err(interruption_error(&input.deadline));
            }
            let mut attempts = match select_with_rpm(
                &executor,
                &route,
                &input,
                &prefix_view,
                &lineage,
                routing_estimate,
                &excluded,
                &excluded_vendors,
            )
            .await
            {
                Ok(attempts) => attempts,
                Err(error)
                    if last_error.is_some()
                        && matches!(
                            error.code.as_str(),
                            "model_unavailable"
                                | "provider_unavailable"
                                | "invalid_request"
                                | "allowance_suspended"
                        ) =>
                {
                    break;
                }
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "target_rpm_exceeded" | "deadline_exceeded"
                    ) && last_error.as_ref().is_some_and(|failure| {
                        failure.error.upstream_error_kind == Some(AiErrorKind::QuotaExceeded)
                    }) =>
                {
                    break;
                }
                Err(error) => return Err(error),
            };
            let Some(target) = attempts.next_healthy() else {
                break;
            };
            let mut transport_preference = TransportPreference::Automatic;
            let mut empty_stream_eof_retries = 0u8;
            loop {
                if input.cancellation.is_cancelled() {
                    return Err(interruption_error(&input.deadline));
                }
                // The target may have been re-cooled by another request while this
                // one prepared or backed off; never send on a stale generation.
                if !attempts.retry_current() {
                    break;
                }
                let mut sent = None;
                let result = match prepare_attempt(
                    &executor,
                    &route,
                    &target,
                    &input,
                    &lineage,
                    &model_turn_id,
                    registration.clone(),
                    attempts.current_is_probe(),
                    transport_preference,
                )
                .await
                {
                    // Preparation awaits storage/protocol work; another request may
                    // have cooled the target meanwhile — recheck right before the
                    // upstream send, not only before the backoff sleep.
                    Ok(_) if input.cancellation.is_cancelled() => {
                        return Err(interruption_error(&input.deadline));
                    }
                    Ok(_) if !attempts.retry_current() => break,
                    Ok(prepared) => {
                        let Some((provider_id, model_id)) = target.destination.as_provider() else {
                            attempts.release_unsent_exception();
                            attempts.skip_current();
                            excluded.insert(selected_target_key(&target));
                            continue 'targets;
                        };
                        if !gateway
                            .route_target_output_matches(
                                &route.model_id,
                                provider_id.as_str(),
                                model_id.as_str(),
                                stravia_vendor_sdk::Capability::Infer,
                            )
                            .await
                            .map_err(|error| {
                                ModelTurnError::new("route_purpose_unavailable", error.to_string())
                            })?
                        {
                            break;
                        }
                        sent = Some(prepared.sent.clone());
                        // If the outer deadline/cancellation select drops this
                        // attempt before first token, count a real deadline only
                        // after Vendor transport has started. Local preparation
                        // and user cancellation do not consume the failure budget.
                        let upstream_state = prepared.upstream_state.clone();
                        let deadline_guard = AttemptDeadlineGuard::armed(
                            &attempts,
                            &target,
                            input.deadline.clone(),
                            upstream_state,
                        );
                        if let Some(observer) = input.observer.as_ref() {
                            let candidates = route
                                .targets
                                .iter()
                                .map(|candidate| {
                                    let target_id =
                                        crate::router::selector::persisted_target_key(candidate);
                                    let is_disabled = !candidate.enabled;
                                    let is_excluded = excluded.contains(&target_id);
                                    let exclusion_reason = if is_disabled {
                                        Some("target_disabled".to_owned())
                                    } else if is_excluded {
                                        Some("excluded_after_failure".to_owned())
                                    } else {
                                        None
                                    };
                                    crate::flight_recorder::RoutingCandidateDecision {
                                        target_id,
                                        provider_id: candidate
                                            .provider_id()
                                            .map(ToString::to_string),
                                        model_id: Some(candidate.model_str().to_owned()),
                                        eligible: !is_disabled && !is_excluded,
                                        exclusion_reason,
                                    }
                                })
                                .collect();
                            let selected_target_id =
                                crate::router::selector::selected_target_key(&target);
                            let affinity_hit = attempts
                                .affinity_hit_for(&selected_target_id)
                                .map(str::to_owned);
                            observer.record_scoped_checkpoint(
                                Some(model_turn_id.clone()),
                                None,
                                crate::flight_recorder::DecisionCheckpoint::RoutingSelection {
                                    route_id: route.model_id.to_string(),
                                    strategy: Some(route.balance.clone()),
                                    affinity_hit,
                                    candidates,
                                    selected_target_id: Some(selected_target_id),
                                    failover_reason: last_error
                                        .as_ref()
                                        .map(|prev| prev.error.code.clone()),
                                },
                            );
                        }
                        begin_attempt(
                            gateway,
                            &route,
                            &target,
                            &input,
                            prefix_view.clone(),
                            prepared,
                            AttemptRoutePolicy {
                                state: attempts.state().clone(),
                                context: attempts.context().clone(),
                                epoch: attempts.current_epoch(),
                                probe: attempts.current_is_probe(),
                            },
                            deadline_guard,
                        )
                        .await
                    }
                    Err(failure) => Err(failure),
                };
                if input.cancellation.is_cancelled() {
                    return Err(interruption_error(&input.deadline));
                }
                let mut failure = match result {
                    Ok(turn) => {
                        attempts.accept_current();
                        return Ok(turn);
                    }
                    Err(failure) => {
                        if let Some(observer) = input.observer.as_ref() {
                            observer.record_error_cause(crate::flight_recorder::ErrorCause {
                                layer: "routing".into(),
                                component: crate::router::selector::selected_target_key(&target),
                                plugin_id: None,
                                plugin_digest: None,
                                code: failure.error.code.clone(),
                                kind: "attempt_failure".into(),
                                retryable: attempt_failure_retryable(&failure),
                                http_status: failure
                                    .error
                                    .upstream_status
                                    .or(failure.diagnostic.status_code),
                                upstream_code: None,
                                message: failure.error.message.clone(),
                            });
                        }
                        failure
                    }
                };
                if failure.error.code == "target_rpm_busy" {
                    attempts.release_unsent_exception();
                    attempts.skip_current();
                    continue 'targets;
                }
                if matches!(
                    failure.error.code.as_str(),
                    "target_ineligible"
                        | "target_purpose_mismatch"
                        | "native_image_generation_unsupported"
                ) {
                    if !sent
                        .as_ref()
                        .is_some_and(|sent| sent.load(Ordering::Acquire))
                    {
                        attempts.release_unsent_exception();
                    }
                    attempts.skip_current();
                    excluded.insert(selected_target_key(&target));
                    // 不适配的候选没有发送请求，不能将已发生的上游故障改报为客户端错误。
                    if !last_error.as_ref().is_some_and(AttemptFailure::is_upstream) {
                        last_error = Some(failure);
                    }
                    continue 'targets;
                }
                if failure.suspend_model_allowance(gateway, &target).await {
                    attempts.skip_current();
                    if native_compaction_requested {
                        return Err(failure.finish(input.observer.as_ref()));
                    }
                    last_error = Some(failure);
                    break;
                }
                if native_compaction_requested {
                    if failure.error.code == "vendor_operation_unsupported" {
                        failure = AttemptFailure::terminal(
                            "compaction_unsupported",
                            "Selected Target does not support native compaction",
                        );
                    }
                    record_upstream_failure(&attempts, &target, &failure);
                    return Err(failure.finish(input.observer.as_ref()));
                }
                // Local preparation/credential/storage failures may move this request
                // to another Target, but they are not evidence that the upstream
                // Target failed and must not consume its shared failure budget.
                if !failure.is_upstream() {
                    // Conversation 是上游持有的不透明历史，不能把本地不适配当作完整回放授权。
                    if failure.error.code == "vendor_operation_unsupported"
                        && input
                            .request
                            .parameters
                            .continuation
                            .as_ref()
                            .and_then(|continuation| continuation.conversation_id())
                            .is_some()
                    {
                        return Err(failure.finish(input.observer.as_ref()));
                    }
                    if failure.try_next_target {
                        attempts.skip_current();
                        last_error = Some(failure);
                        break;
                    }
                    return Err(failure.finish(input.observer.as_ref()));
                }
                if failure.vendor_invalid_request {
                    // Vendor 明确将该请求判定为对同类 Provider 非法：不计入重试/冷却，
                    // 跳过当前请求内所有同 vendor 目标，并缓存该精确请求指纹供后续请求排除。
                    attempts.skip_current();
                    if let Some(provider_id) = target.provider_id()
                        && let Some(vendor) = provider_vendor(gateway, provider_id.as_str()).await
                    {
                        excluded_vendors.insert(vendor.clone());
                        gateway
                            .route_policy_state
                            .record_vendor_rejection(
                                &input.principal,
                                &route.id,
                                &prefix_view,
                                &vendor,
                            )
                            .await;
                    }
                    last_error = Some(failure);
                    break;
                }
                let Some(kind) = failure_kind(&failure) else {
                    record_upstream_failure(&attempts, &target, &failure);
                    return Err(failure.finish(input.observer.as_ref()));
                };
                if request_level_failure(&failure) {
                    attempts.skip_current();
                    return Err(failure.finish(input.observer.as_ref()));
                }
                // 错误类别可能合并不同 HTTP 状态；共享计数不能扩大原有同目标重试范围。
                if kind.is_retryable()
                    && failure.transport_failure.is_none()
                    && failure
                        .diagnostic
                        .status_code
                        .is_some_and(|status| !super::is_retryable_same_target_status(status))
                {
                    record_upstream_failure(&attempts, &target, &failure);
                    attempts.skip_current();
                    last_error = Some(failure);
                    break;
                }
                // 上游返回 200 且在产出任何实质内容前即干净结束流（无传输错误、无 HTTP 错误状态），
                // 在长多轮工具历史下可能确定性复现；同目标最多重试一次后即切下一个 Target，
                // 避免在同一目标上反复消耗多轮 retry budget。
                let empty_stream_eof = is_empty_stream_eof(&kind, &failure);
                if empty_stream_eof
                    && empty_stream_eof_retries >= MAX_SAME_TARGET_EMPTY_STREAM_EOF_RETRIES
                {
                    record_upstream_failure(&attempts, &target, &failure);
                    attempts.skip_current();
                    last_error = Some(failure);
                    break;
                }
                let retry_over_http = matches!(
                    failure.transport_failure.as_ref(),
                    Some(TransportFailure::Websocket)
                );
                match attempts.record_failure(
                    &target,
                    crate::router::selector::AttemptFailureSignal {
                        kind,
                        client_output_committed: false,
                        retry_after: failure.retry_after,
                        now_ms: gateway.route_policy_state.now_ms(),
                        jitter_sample: rand::random(),
                    },
                ) {
                    AttemptFailureDisposition::RetrySame { delay } => {
                        // Retry-After 在首 Token 窗口内时完整等待；
                        // 总 deadline 仍是硬边界，不能将等待截短后提前重发。
                        if failure.retry_after.is_some() && delay >= input.deadline.remaining() {
                            attempts.skip_current();
                            last_error = Some(failure);
                            break;
                        }
                        if empty_stream_eof {
                            empty_stream_eof_retries = empty_stream_eof_retries.saturating_add(1);
                        }
                        if retry_over_http {
                            transport_preference = TransportPreference::HttpOnly;
                        }
                        tokio::select! {
                            biased;
                            _ = input.cancellation.cancelled() => return Err(interruption_error(&input.deadline)),
                            _ = input.deadline.wait() => return Err(interruption_error(&input.deadline)),
                            _ = async {
                                tokio::time::sleep(delay).await;
                            } => {}
                        }
                    }
                    AttemptFailureDisposition::TryNextTarget => {
                        last_error = Some(failure);
                        break;
                    }
                    AttemptFailureDisposition::Stop => {
                        return Err(failure.finish(input.observer.as_ref()));
                    }
                }
            }
            excluded.insert(crate::router::selector::selected_target_key(&target));
        }

        Err(last_error
            .unwrap_or_else(|| {
                AttemptFailure::terminal("provider_unavailable", "all Model Targets failed")
            })
            .finish(input.observer.as_ref()))
    })
}

#[allow(clippy::too_many_arguments)]
async fn select_with_rpm(
    executor: &LiveModelTurnExecutor,
    route: &crate::db::models::RouteConfig,
    input: &TurnInput,
    prefix_view: &stravia_runtime_contract::protocol::ir::CanonicalPrefixView,
    lineage: &crate::generation_chain::SealedTurnLineage,
    routing_estimate: u64,
    excluded: &std::collections::HashSet<String>,
    excluded_vendors: &std::collections::HashSet<String>,
) -> Result<crate::router::RouteAttemptPolicy, ModelTurnError> {
    executor
        .selector
        .select_with_worker_queue(
            &executor.gateway.model_cache,
            &executor.gateway.rpm_admission,
            &input.root_request,
            &input.principal,
            &route.id,
            prefix_view,
            input.request.meta.media_routing.as_ref(),
            input.observer.as_ref(),
            routing_estimate,
            lineage.generation_parent_target(),
            excluded,
            excluded_vendors,
            &input.cancellation,
            &input.deadline,
        )
        .await
}

const UPSTREAM_NOT_STARTED: u8 = 0;
const UPSTREAM_STARTED: u8 = 1;
const UPSTREAM_FINISHED: u8 = 2;
const UPSTREAM_LOCAL_WORK: u8 = 4;
const UPSTREAM_LOCAL_DEADLINE: u8 = 8;
const UPSTREAM_FAILURE_MASK: u8 =
    UPSTREAM_STARTED | UPSTREAM_FINISHED | UPSTREAM_LOCAL_WORK | UPSTREAM_LOCAL_DEADLINE;

/// 首 token 超时的 Drop 收尾没有 AttemptFailure 可带；用传输状态位判断
/// 上游请求是否真的发出过，避免把本地准备超时计成上游错误。
pub(super) fn upstream_request_started(state: &AtomicU8) -> bool {
    state.load(Ordering::Acquire) & UPSTREAM_STARTED == UPSTREAM_STARTED
}

struct UpstreamLocalWork<'a> {
    state: &'a AtomicU8,
    deadline: Deadline,
}

impl<'a> UpstreamLocalWork<'a> {
    fn begin(state: &'a AtomicU8, deadline: Deadline) -> Self {
        state.fetch_or(UPSTREAM_LOCAL_WORK, Ordering::AcqRel);
        Self { state, deadline }
    }
}

impl Drop for UpstreamLocalWork<'_> {
    fn drop(&mut self) {
        if self.deadline.is_exceeded() {
            self.state
                .fetch_or(UPSTREAM_LOCAL_DEADLINE, Ordering::AcqRel);
        }
        self.state.fetch_and(!UPSTREAM_LOCAL_WORK, Ordering::AcqRel);
    }
}

struct PreparedAttempt {
    read_scope: ReadExposureScope,
    generate_scope: GenerateExposureScope,
    model_turn_id: String,
    model_turn_registration: Option<Arc<ModelTurnRegistration>>,
    authorization: ModelTurnAuthorization,
    route: RouteContext,
    provider_name: String,
    /// Frozen price, cost basis, billing settings, root API Key and rate for
    /// this attempt's cost and billing calculation.
    pricing: Option<Arc<crate::provider_models::ModelCost>>,
    cost_basis: crate::pricing::CostBasis,
    billing: Option<crate::pricing::BillingConfig>,
    route_purpose: Option<crate::db::models::RoutePurpose>,

    compact: bool,
    preserve_upstream_error: bool,
    observer: Option<crate::interaction_observation::RunObserver>,
    request: Arc<AiRequest>,
    continuation_fallback: Option<Arc<AiRequest>>,
    boundaries: crate::generation_chain::AttemptBoundaries,
    continuation_send_reset: bool,
    dispatch_model: String,
    actual_model: String,
    namespace: String,
    thinking_source: stravia_runtime_contract::thinking_provenance::ThinkingSource,
    protocol_hint: String,
    egress_base_url: String,
    metadata: BTreeMap<String, serde_json::Value>,
    atomic_conversation: Option<crate::plugin::execution::AtomicConversationContext>,
    client_headers: Vec<(String, String)>,
    websocket_affinity: Option<String>,
    execution: Option<PreparedVendorExecution>,
    pinned_execution: PreparedVendorExecution,
    /// ADR-0073：最近一次实际执行的连接凭据代际；重试会重取快照，必须与
    /// 被拒的那次执行一致，不能复用首个 lease 的版本。
    attempt_credential_version: Option<crate::db::models::ProviderCredentialVersion>,
    /// ADR-0111：最近一次实际执行的账号挂起条件写上下文。
    attempt_account_hold: Option<AttemptAccountHoldContext>,
    response_continuation_available: Arc<AtomicBool>,
    first_token_timed_out: Option<Arc<AtomicBool>>,
    upstream_state: Arc<AtomicU8>,
    allow_recovery: bool,
    can_refresh_auth: bool,
    root_request: crate::rpm::RootRequest,
    send_failure: Arc<parking_lot::Mutex<Option<crate::rpm::runtime::AdmissionError>>>,
    sent: Arc<AtomicBool>,
}

#[derive(Clone)]
struct AttemptAccountHoldContext {
    provider_revision: i64,
    oauth_connection_id: Option<String>,
    started_at_micros: i64,
    source_operation: &'static str,
    account_label: Option<String>,
}

impl AttemptAccountHoldContext {
    fn from_execution(execution: &PreparedVendorExecution) -> Self {
        Self {
            provider_revision: execution.credential_version().provider_revision,
            oauth_connection_id: execution.oauth_connection_id().map(str::to_owned),
            started_at_micros: execution.started_at_micros(),
            source_operation: execution.operation_name(),
            account_label: execution.account_label_hint(),
        }
    }

    fn to_evidence(
        &self,
        signal: &stravia_vendor_sdk::AccountHoldSignal,
    ) -> crate::db::models::ProviderAccountHoldEvidence {
        crate::db::models::ProviderAccountHoldEvidence {
            provider_revision: self.provider_revision,
            oauth_connection_id: self.oauth_connection_id.clone(),
            started_at_micros: self.started_at_micros,
            reason: signal.reason,
            source_operation: self.source_operation.to_owned(),
            account_label: self.account_label.clone(),
            action_url: signal.action_url.clone(),
            learn_more_url: signal.learn_more_url.clone(),
        }
    }
}

struct AttemptFailure {
    error: Box<ModelTurnError>,
    diagnostic: Box<crate::interaction_observation::FailureDiagnostic>,
    // Local Target preparation failures may reroute, but must not masquerade as
    // a canonical upstream error merely to drive that routing decision.
    try_next_target: bool,
    retry_after: Option<Duration>,
    transport_failure: Option<TransportFailure>,
    account_hold: Option<stravia_vendor_sdk::AccountHoldSignal>,
    vendor_invalid_request: bool,
}

impl AttemptFailure {
    fn upstream_origin(mut self) -> Self {
        self.diagnostic.source = Some("upstream".into());
        self
    }

    /// `true` when the failure came from the upstream provider rather than
    /// local preparation or validation.
    fn is_upstream(&self) -> bool {
        self.diagnostic.source.as_deref() == Some("upstream")
    }

    async fn suspend_model_allowance(&self, gateway: &Gateway, target: &SelectedTarget) -> bool {
        if self.is_upstream()
            && !self.vendor_invalid_request
            && let Some(delay) = super::model_allowance_retry_after(
                target,
                self.error.upstream_error_kind.as_ref(),
                self.diagnostic.status_code,
                self.retry_after,
            )
            && !request_level_failure(self)
        {
            return super::suspend_model_allowance(gateway, target, delay).await;
        }
        false
    }

    fn reroutable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: Box::new(ModelTurnError::new(code, message)),
            diagnostic: Box::new(crate::interaction_observation::FailureDiagnostic {
                source: Some("platform".into()),
                ..Default::default()
            }),
            try_next_target: true,
            retry_after: None,
            transport_failure: None,
            account_hold: None,
            vendor_invalid_request: false,
        }
    }

    fn upstream(
        kind: stravia_runtime_contract::protocol::ir::AiErrorKind,
        status: Option<u16>,
        code: impl Into<String>,
        message: impl Into<String>,
        retry_after: Option<Duration>,
    ) -> Self {
        let mut error = ModelTurnError::new(code, message);
        error.upstream_error_kind = Some(kind);
        Self {
            error: Box::new(error),
            diagnostic: Box::new(crate::interaction_observation::FailureDiagnostic {
                source: Some("upstream".into()),
                status_code: status,
                ..Default::default()
            }),
            try_next_target: false,
            retry_after,
            transport_failure: None,
            account_hold: None,
            vendor_invalid_request: false,
        }
    }

    fn with_transport_failure(mut self, transport_failure: Option<TransportFailure>) -> Self {
        self.transport_failure = transport_failure;
        self
    }

    fn with_account_hold(mut self, signal: stravia_vendor_sdk::AccountHoldSignal) -> Self {
        self.account_hold = Some(signal);
        self
    }

    fn with_vendor_invalid_request(mut self) -> Self {
        self.vendor_invalid_request = true;
        self
    }

    fn with_client_status(mut self, status: Option<u16>) -> Self {
        self.error.upstream_status = status.filter(|status| *status >= 400);
        self
    }

    fn with_diagnostic_message(mut self, message: Option<String>) -> Self {
        if let Some(message) = message {
            self.diagnostic.message = Some(message);
        }
        self
    }

    fn with_status(mut self, status: Option<u16>) -> Self {
        self.diagnostic.status_code = status;
        self.error.upstream_status = status.filter(|status| *status >= 400);
        self
    }

    fn terminal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: Box::new(ModelTurnError::new(code, message)),
            diagnostic: Box::new(crate::interaction_observation::FailureDiagnostic {
                source: Some("platform".into()),
                ..Default::default()
            }),
            try_next_target: false,
            retry_after: None,
            transport_failure: None,
            account_hold: None,
            vendor_invalid_request: false,
        }
    }

    fn finish(
        mut self,
        observer: Option<&crate::interaction_observation::RunObserver>,
    ) -> ModelTurnError {
        if self.error.code != "cancelled" {
            self.diagnostic.code = Some(self.error.code.clone());
            if self.diagnostic.message.is_none() {
                self.diagnostic.message = Some(self.error.message.clone());
            }
            if let Some(observer) = observer {
                observer.record_failure(*self.diagnostic);
            }
        }
        *self.error
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_attempt(
    executor: &LiveModelTurnExecutor,
    route: &crate::db::models::RouteConfig,
    target: &SelectedTarget,
    input: &TurnInput,
    lineage: &crate::generation_chain::SealedTurnLineage,
    model_turn_id: &str,
    model_turn_registration: Option<Arc<ModelTurnRegistration>>,
    probe: bool,
    transport_preference: TransportPreference,
) -> Result<PreparedAttempt, AttemptFailure> {
    let gateway = &executor.gateway;
    let target_key = selected_target_key(target);
    let Some((target_provider_id, target_model_id)) = target.destination.as_provider() else {
        return Err(AttemptFailure::reroutable(
            "provider_unavailable",
            "Worker targets cannot execute chat inference",
        ));
    };
    let actual_model = match target_model_id.as_str().trim() {
        "*" => route.model_id.to_string(),
        model if !model.is_empty() => model.to_owned(),
        _ => {
            return Err(AttemptFailure::reroutable(
                "provider_model_unavailable",
                "Inference Target does not select an upstream model",
            ));
        }
    };
    let compact = input.purpose == super::ModelTurnPurpose::Compact;
    let response_continuation_available = Arc::new(AtomicBool::new(false));
    let mut preparation_context =
        VendorCallContext::new(input.cancellation.clone(), input.deadline.clone());
    preparation_context.observer = input.observer.clone();
    preparation_context.model_turn_id = Some(model_turn_id.to_owned());
    preparation_context.atomic_state = lineage.atomic_conversation().cloned();
    preparation_context.metadata.insert(
        TRANSPORT_PREFERENCE_METADATA_KEY.into(),
        serde_json::Value::String(transport_preference.as_metadata_value().into()),
    );
    preparation_context.client_headers = header_pairs(&input.extra_headers);
    preparation_context.response_continuation_available = response_continuation_available.clone();
    let mut execution = gateway
        .prepare_vendor_execution(
            target_provider_id.as_str(),
            Some(&actual_model),
            if compact {
                stravia_vendor_sdk::Operation::Compact
            } else {
                stravia_vendor_sdk::Operation::Infer
            },
            &preparation_context,
        )
        .await
        .map_err(|_| {
            if input.cancellation.is_cancelled() || input.deadline.is_exceeded() {
                AttemptFailure::terminal(
                    interruption_error(&input.deadline).code,
                    interruption_error(&input.deadline).message,
                )
            } else {
                AttemptFailure::reroutable(
                    "provider_unavailable",
                    "Vendor execution could not be prepared",
                )
            }
        })?;
    let supplier_id = execution.descriptor().provider_id.clone();
    let provider = gateway
        .storage
        .providers()
        .get(target_provider_id.as_str())
        .await
        .map_err(|_| {
            AttemptFailure::reroutable(
                "provider_unavailable",
                "Provider connection could not be read",
            )
        })?
        .ok_or_else(|| {
            AttemptFailure::reroutable(
                "provider_unavailable",
                format!("provider unavailable: {target_provider_id}"),
            )
        })?;
    let provider_model = execution.provider().model_metadata.as_ref();
    if !compact
        && !stravia_protocol_codec::codec::open_responses::hosted_image_generation_requested(
            &input.request,
        )
        && provider_model.is_some_and(vendor_metadata_declares_only_image_operation)
    {
        return Err(AttemptFailure::reroutable(
            "model_unavailable",
            "selected Provider Model supports image generation but not chat inference",
        ));
    }

    if request_contains_video(&input.request)
        && !provider_model.is_some_and(|model| vendor_metadata_supports_modality(model, "video"))
    {
        return Err(AttemptFailure::reroutable(
            "input_modality_unsupported",
            "selected provider model does not support native video input",
        ));
    }
    if input
        .request
        .meta
        .media_routing
        .as_ref()
        .is_some_and(|plan| plan.mode == MediaRoutingMode::Native)
        && !provider_model.is_some_and(|model| {
            model
                .capabilities
                .iter()
                .any(|capability| capability == "image_input")
        })
    {
        return Err(AttemptFailure::reroutable(
            "input_modality_unsupported",
            "selected provider model does not support native image input",
        ));
    }

    // 每次尝试都从原请求解析，避免前一个 Target 的钳制结果污染 failover。
    let mut provider_request = input.request.clone();
    // 向上映射强度时保留客户端关闭摘要的意图，不改变既有强度解析。
    if provider_request.reasoning.level == Some(ThinkingLevel::Off)
        && provider_request.reasoning.summary.is_none()
    {
        Arc::make_mut(&mut provider_request).reasoning.summary = Some(ReasoningSummary::None);
    }
    // 与 generation_chain 的继承判定一致：任何显式推理指令或重置都阻止默认档介入。
    if provider_request.reasoning.level.is_none()
        && provider_request.reasoning.summary.is_none()
        && provider_request.reasoning.target_control.is_none()
        && !provider_request
            .parameters
            .resets(stravia_runtime_contract::protocol::ir::ParameterReset::Reasoning)
        && !provider_request
            .parameters
            .resets(stravia_runtime_contract::protocol::ir::ParameterReset::ReasoningLevel)
        && let Some(value) = route.default_thinking_level.as_deref()
    {
        match ThinkingLevel::from_wire(value) {
            Ok(level) => {
                Arc::make_mut(&mut provider_request).reasoning.level = Some(level);
            }
            Err(_) => {
                tracing::warn!(
                    route = %route.model_id,
                    value,
                    "ignoring invalid Route default Thinking Level"
                );
            }
        }
    }
    // 保留本 Target 钳制之前的档位；选定实际协议后仍从原档位择邻。
    let requested_thinking_level = provider_request.reasoning.level;
    let has_configuration_updates = provider_request.has_configuration_updates();
    let any_config_update_thinking_level = has_configuration_updates
        && provider_request.items.iter().any(|item| {
            item.configuration_update_ref()
                .and_then(|update| update.reasoning.as_ref())
                .and_then(|reasoning| reasoning.level)
                .is_some()
        });
    // 无客户端档位或 Route 默认档位时，不克隆、反序列化整份模型 metadata。
    let canonical_model_metadata = (requested_thinking_level.is_some()
        || any_config_update_thinking_level)
        .then_some(provider_model)
        .flatten()
        .and_then(|metadata| {
            serde_json::from_value::<crate::provider_models::ProviderModelMetadata>(
                serde_json::Value::Object(metadata.extensions.clone().into_iter().collect()),
            )
            .ok()
        })
        .unwrap_or_default();
    let model_level = requested_thinking_level.and_then(|requested| {
        crate::thinking::resolve_runtime_thinking_level(
            &target.thinking_level_map,
            requested,
            &canonical_model_metadata,
            None,
        )
        .map(|(level, _)| level)
    });
    if model_level != provider_request.reasoning.level
        || provider_request.reasoning.target_control.is_some()
    {
        let reasoning = &mut Arc::make_mut(&mut provider_request).reasoning;
        reasoning.level = model_level;
        reasoning.target_control = None;
    }

    gateway
        .select_vendor_protocol(&mut execution, &provider_request, &preparation_context)
        .await
        .map_err(classify_vendor_error)?;
    let protocol_hint = execution.protocol().trim().to_owned();
    let provider_snapshot = execution.provider().clone();
    let ingress = input.request.meta.source_protocol;
    let egress =
        stravia_protocol_codec::registry::ProtocolRegistry::global().resolve_alias(&protocol_hint);
    // 先确定真实协议，再裁剪本 Target 的副本；续接证明和发送必须看到同一工具集合。
    let generate_scope = match &input.client_tools {
        Some(plan) => plan.project_generation(&execution, egress, &mut provider_request)?,
        None => GenerateExposureScope::default(),
    };
    let protocol_identity = egress
        .map(Into::into)
        .or_else(|| (!protocol_hint.is_empty()).then(|| protocol_hint.clone().into()));
    let egress_base_url = provider_snapshot.base_url.trim().to_owned();
    let can_refresh_auth = execution
        .descriptor()
        .channels
        .iter()
        .find(|channel| channel.id == provider_snapshot.channel)
        .is_some_and(|channel| channel.capabilities.contains(&Capability::AuthOauth));
    let target_namespace = target_namespace(
        target_provider_id.as_str(),
        &supplier_id,
        &provider_snapshot,
        execution.oauth_connection_id(),
        &target_key,
        &actual_model,
        execution.proxy_mode(),
    );
    let thinking_source = stravia_runtime_contract::thinking_provenance::ThinkingSource {
        namespace: target_namespace.clone(),
        protocol: protocol_identity.clone(),
        actual_model: actual_model.clone(),
        target_id: target_key.clone(),
        authority: Some(thinking_authority(
            &supplier_id,
            &protocol_hint,
            &provider_snapshot,
            execution.oauth_connection_id(),
            &actual_model,
        )),
        issued: Vec::new(),
    };
    // Plain text requests need no replay mutation or private history copy.
    let has_thinking = provider_request.items.iter().any(item_has_thinking);
    // 持久化证明必须绑定 stage 将采用的最终 Target controls。
    let preserve_configuration_updates = egress.is_some_and(|endpoint| {
        endpoint.protocol == stravia_runtime_contract::protocol::ids::Protocol::OpenResponses
    });
    if has_configuration_updates && !preserve_configuration_updates {
        if let Some(effective) = provider_request.effective_configuration_update() {
            let effective_requested_level = effective
                .reasoning
                .as_ref()
                .and_then(|reasoning| reasoning.level)
                .or(requested_thinking_level);
            let request_mut = Arc::make_mut(&mut provider_request);
            request_mut.apply_configuration_update(&effective);
            let resolved_thinking = effective_requested_level.and_then(|requested| {
                crate::thinking::resolve_runtime_thinking_level(
                    &target.thinking_level_map,
                    requested,
                    &canonical_model_metadata,
                    Some(&protocol_hint),
                )
            });
            let resolved_level = resolved_thinking.map(|(level, _)| level);
            request_mut.reasoning.level = resolved_level;
            request_mut.reasoning.target_control =
                resolved_thinking.map(|(_, control)| control.clone());
        }
    } else {
        let resolved_thinking = requested_thinking_level.and_then(|requested| {
            crate::thinking::resolve_runtime_thinking_level(
                &target.thinking_level_map,
                requested,
                &canonical_model_metadata,
                Some(&protocol_hint),
            )
        });
        let resolved_level = resolved_thinking.map(|(level, _)| level);
        if resolved_level != provider_request.reasoning.level || resolved_thinking.is_some() {
            let reasoning = &mut Arc::make_mut(&mut provider_request).reasoning;
            reasoning.level = resolved_level;
            reasoning.target_control = resolved_thinking.map(|(_, control)| control.clone());
        }
        if has_configuration_updates && preserve_configuration_updates {
            for item in &mut Arc::make_mut(&mut provider_request).items {
                if let Some(update) = item.configuration_update_mut()
                    && let Some(reasoning) = update.reasoning.as_mut()
                    && let Some(requested) = reasoning.level
                {
                    let resolved = crate::thinking::resolve_runtime_thinking_level(
                        &target.thinking_level_map,
                        requested,
                        &canonical_model_metadata,
                        Some(&protocol_hint),
                    );
                    reasoning.level = resolved.map(|(level, _)| level);
                    reasoning.target_control = resolved.map(|(_, control)| control.clone());
                }
            }
        }
    }
    let mut boundaries = lineage
        .prepare_attempt_boundaries(
            &gateway.vendor_plugins.store,
            &gateway.generation_chains,
            gateway.redaction.mappings.as_ref(),
            &input.principal,
            &supplier_id,
            target_provider_id.as_str(),
            &provider_request,
        )
        .await
        .map_err(|error| AttemptFailure::terminal(error.code(), error.to_string()))?;
    if has_configuration_updates && !preserve_configuration_updates {
        let mut config_removed_items = Vec::new();
        let mut index = 0;
        Arc::make_mut(&mut provider_request).items.retain(|item| {
            let original_index = index;
            index += 1;
            if item.is_configuration_update() {
                if boundaries.has_map() {
                    config_removed_items.push(original_index);
                }
                false
            } else {
                true
            }
        });
        boundaries.record_removed_items(&config_removed_items);
    }
    let thinking_replayed = has_thinking
        && prepare_protected_reasoning(
            Arc::make_mut(&mut provider_request),
            &thinking_source,
            Some(&mut boundaries),
        )
        .map_err(|error| AttemptFailure::terminal("invalid_request", error))?;
    let native_compaction_requested =
        stravia_protocol_codec::codec::compaction::native_compaction_requested(&provider_request);
    let binding = crate::compaction::CompactionTarget {
        target_key: target_key.clone(),
        namespace: target_namespace.clone(),
        model: actual_model.clone(),
        protocol: protocol_identity
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default(),
    };
    lineage
        .verify_compaction_target(&binding)
        .map_err(|error| AttemptFailure::reroutable(error.code(), error.to_string()))?;
    // 准备期间保留逻辑模型；仅在交给 guest 的请求副本上改写派发模型。
    stravia_runtime_contract::redaction::observe_provider_request(
        &input.request.meta.redaction,
        &provider_request,
    )
    .map_err(|_| {
        AttemptFailure::terminal(
            "reversible_redaction_failed",
            "Provider request redaction validation failed",
        )
    })?;
    let require_affinity = request_requires_affinity(&provider_request);
    let mut continuation_fallback = None;
    // 完整历史已恢复；关闭原生续接只跳过上游优化，不影响本地父链与缓存。
    let use_previous_response_id = provider_snapshot
        .options
        .get("use_previous_response_id")
        .and_then(serde_json::Value::as_bool)
        != Some(false);
    if compact || thinking_replayed || !use_previous_response_id {
        if crate::router::parent_id_from_request(&provider_request).is_some() {
            crate::router::clear_previous_response_id(Arc::make_mut(&mut provider_request));
        }
    } else {
        executor
            .continuation
            .prepare(
                &input.principal,
                ContinuationTarget {
                    namespace: &target_namespace,
                    protocol: egress,
                    actual_model: &actual_model,
                    allow_ephemeral_response: input.allow_responses_websocket
                        && transport_preference != TransportPreference::HttpOnly
                        && require_affinity,
                },
                lineage.generation_parent_target(),
                &mut provider_request,
                &mut continuation_fallback,
            )
            .await;
        if let Some(full) = &continuation_fallback {
            boundaries.trim_continuation_prefix(full.items.len(), provider_request.items.len());
        }
    }

    let session_affinity = crate::generation_chain::generation_session_fingerprint(&input.request);
    // A client session can span independent Generation Chain roots. Prefer its
    // canonical fingerprint for transport reuse; a new root or request
    // correlation must not discard an otherwise matching socket. This key is
    // still namespaced by Principal and Target, and the pool separately checks
    // credentials, plugin identity, effective proxy, and handshake identity.
    let websocket_affinity = namespace_fingerprint(&(
        input.principal.continuation_key(),
        target_key.as_str(),
        session_affinity
            .as_deref()
            .or_else(|| lineage.client_conversation().map(|c| c.id.as_str()))
            .or(lineage.generation_root_id())
            .unwrap_or(model_turn_id),
    ));
    let mut metadata = BTreeMap::new();
    if let Some(alias) = input.tool_feedback_alias.as_deref()
        && !compact
        && execution.supports_tool_feedback()
        && !provider_request
            .tools
            .iter()
            .flatten()
            .any(|tool| tool.name == alias)
        && !continuation_fallback
            .iter()
            .flat_map(|r| r.tools.iter().flatten())
            .any(|tool| tool.name == alias)
    {
        metadata.insert(
            stravia_vendor_sdk::tool_feedback::OPTION.into(),
            alias.into(),
        );
    }
    lineage.project_vendor_metadata(&mut metadata, &input.principal, target_key.as_str());
    metadata.insert(
        "transport_affinity".into(),
        serde_json::Value::String(websocket_affinity.clone()),
    );
    for (key, identifier) in [
        (
            "parent_transport_affinity",
            input.request.parameters.session.parent_id.as_deref(),
        ),
        (
            "parent_thread_transport_affinity",
            input.request.parameters.session.parent_id.as_deref(),
        ),
        (
            "forked_from_thread_transport_affinity",
            input.request.parameters.session.forked_from_id.as_deref(),
        ),
        (
            "context_window_transport_affinity",
            input
                .request
                .parameters
                .session
                .context_window_id
                .as_deref(),
        ),
    ] {
        if let Some(identifier) = identifier.filter(|value| !value.is_empty()) {
            let scoped = scoped_session_transport_affinity(
                &input.principal,
                target_key.as_str(),
                identifier,
            );
            // 非分叉自指（forked_from_id 与当前线程同源）不写入，避免轨迹轮换 transport_affinity 后误判为显式分叉。
            if key == "forked_from_thread_transport_affinity" && scoped == websocket_affinity {
                continue;
            }
            metadata.insert(key.into(), serde_json::Value::String(scoped));
        }
    }
    metadata.insert(
        TRANSPORT_PREFERENCE_METADATA_KEY.into(),
        serde_json::Value::String(transport_preference.as_metadata_value().into()),
    );
    if let Some(ingress) = ingress {
        metadata.insert(
            "ingress_protocol".into(),
            serde_json::Value::String(ingress.to_string()),
        );
    }
    if !protocol_hint.is_empty() {
        metadata.insert(
            "egress_protocol".into(),
            serde_json::Value::String(protocol_hint.to_owned()),
        );
    }
    if !egress_base_url.is_empty() {
        metadata.insert(
            "egress_base_url".into(),
            serde_json::Value::String(egress_base_url.clone()),
        );
    }

    Ok(PreparedAttempt {
        read_scope: input
            .client_tools
            .as_ref()
            .map_or(ReadExposureScope::NONE, |plan| plan.read),
        generate_scope,
        model_turn_id: model_turn_id.to_owned(),
        model_turn_registration,
        authorization: input.authorization,
        route: RouteContext {
            model_id: route.id.to_string(),
            provider_id: target_provider_id.to_string(),
            target_id: target_key,
            egress,
        },
        provider_name: provider.name,
        pricing: target.pricing.clone(),
        cost_basis: provider.cost_basis,
        billing: route.billing.clone(),
        route_purpose: route.purpose,

        compact,
        preserve_upstream_error: compact || native_compaction_requested,
        observer: input.observer.clone(),
        request: provider_request,
        continuation_fallback,
        boundaries,
        continuation_send_reset: false,
        dispatch_model: route.model_id.to_string(),
        actual_model,
        namespace: target_namespace,
        thinking_source,
        protocol_hint: protocol_hint.to_owned(),
        egress_base_url,
        metadata,
        atomic_conversation: lineage.atomic_conversation().cloned(),
        client_headers: header_pairs(&input.extra_headers),
        websocket_affinity: (input.allow_responses_websocket
            && transport_preference != TransportPreference::HttpOnly)
            .then_some(websocket_affinity),
        execution: Some(execution.clone()),
        pinned_execution: execution.clone(),
        attempt_credential_version: Some(execution.credential_version()),
        attempt_account_hold: Some(AttemptAccountHoldContext::from_execution(&execution)),
        response_continuation_available,
        first_token_timed_out: None,
        upstream_state: Arc::new(AtomicU8::new(UPSTREAM_NOT_STARTED)),
        allow_recovery: !compact && !native_compaction_requested && !probe,
        can_refresh_auth,
        root_request: input.root_request.clone(),
        send_failure: Arc::default(),
        sent: Arc::default(),
    })
}

#[derive(Clone)]
struct AttemptRoutePolicy {
    state: RoutePolicyState,
    context: RouteAttemptContext,
    /// Runtime generation of the selected target; guards the success write so
    /// a stale in-flight attempt can never clear a newer cooldown.
    epoch: u64,
    /// `true` while this attempt holds the target's half-open probe slot.
    probe: bool,
}

impl AttemptRoutePolicy {
    async fn record_success(&self, target: &SelectedTarget) {
        self.state
            .record_success(&self.context, &selected_target_key(target), self.epoch)
            .await;
    }

    fn record_failure(&self, target: &SelectedTarget, retry_after: Option<Duration>) {
        self.state
            .record_failure_with_retry_after(target, self.epoch, retry_after);
    }
}

/// Drop guard for an in-flight Provider attempt. It starts in `begin_attempt`
/// and transfers to the live driver after First Token, so either side can be
/// dropped by the outer deadline. Only an unresolved upstream operation at the
/// real deadline is a Target failure; local work and user cancellation are not.
struct AttemptDeadlineGuard {
    state: RoutePolicyState,
    target_key: String,
    epoch: u64,
    retry_budget: i32,
    cooldown_ms: i64,
    deadline: Deadline,
    upstream_state: Arc<AtomicU8>,
    armed: bool,
}

impl AttemptDeadlineGuard {
    fn armed(
        attempts: &RouteAttemptPolicy,
        target: &SelectedTarget,
        deadline: Deadline,
        upstream_state: Arc<AtomicU8>,
    ) -> Self {
        Self {
            state: attempts.state().clone(),
            target_key: selected_target_key(target),
            epoch: attempts.current_epoch(),
            retry_budget: target.target_retry_budget,
            cooldown_ms: target.target_cooldown_ms,
            deadline,
            upstream_state,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AttemptDeadlineGuard {
    fn drop(&mut self) {
        if self.armed
            && self.deadline.is_exceeded()
            && self.upstream_state.load(Ordering::Acquire) & UPSTREAM_FAILURE_MASK
                == UPSTREAM_STARTED
        {
            self.state.record_failure(
                &self.target_key,
                self.epoch,
                self.retry_budget,
                self.cooldown_ms,
            );
        }
    }
}

struct VendorDriverReady {
    streamed: bool,
}

struct VendorDriverHandle {
    join: Option<tokio::task::JoinHandle<()>>,
    cancellation: stravia_runtime_contract::CancellationToken,
    publication_completed: Arc<AtomicBool>,
    deadline_guard: Option<AttemptDeadlineGuard>,
}

impl VendorDriverHandle {
    fn resolve_failure(&mut self, error: &ModelTurnError) {
        if let Some(mut guard) = self.deadline_guard.take()
            && error.code != "deadline_exceeded"
        {
            guard.disarm();
        }
    }

    async fn wait(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for VendorDriverHandle {
    fn drop(&mut self) {
        // A consumed terminal still leaves the driver a short success tail: route
        // accounting and the attempt terminal observation. Detach that task so it
        // can finish, and preserve its publication fence for final history commit.
        // An incomplete consumer instead owns cancellation and must abort promptly.
        if self.publication_completed.load(Ordering::Acquire) {
            if let Some(mut guard) = self.deadline_guard.take() {
                guard.disarm();
            }
            return;
        }
        self.cancellation.cancel();
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

struct VendorPublishedResult {
    result: Result<CanonicalEvent, ModelTurnError>,
    publication: VendorPublicationFence,
}

const VENDOR_OUTPUT_BUFFER_SIZE: usize = 32;

struct VendorOutputStream {
    inner: Pin<Box<dyn Stream<Item = Result<CanonicalEvent, ModelTurnError>> + Send>>,
}

impl VendorOutputStream {
    fn new(
        receiver: tokio::sync::mpsc::Receiver<VendorPublishedResult>,
        driver: VendorDriverHandle,
        publication: VendorPublication,
    ) -> Self {
        let publication_completed = driver.publication_completed.clone();
        let inner = stream::unfold(
            (
                receiver,
                publication,
                publication_completed,
                Some(driver),
                false,
            ),
            |(mut receiver, publication, publication_completed, mut driver, finished)| async move {
                if finished {
                    return None;
                }
                let published = receiver.recv().await?;
                let fence = if published.result.is_err() {
                    published.publication.terminal_write_fence().await
                } else {
                    published.publication.write_fence().await
                };
                let result = match fence {
                    Ok(guard) => {
                        if published.result.is_ok() {
                            publication.publish(published.publication);
                        }
                        drop(guard);
                        published.result
                    }
                    Err(_) => Err(ModelTurnError::new(
                        "cancelled",
                        "Vendor result can no longer be published",
                    )),
                };
                if let Err(error) = &result
                    && let Some(driver) = driver.as_mut()
                {
                    driver.resolve_failure(error);
                }
                let terminal = matches!(
                    &result,
                    Ok(CanonicalEvent::Completed(_) | CanonicalEvent::Compacted(_))
                );
                if terminal {
                    publication_completed.store(true, Ordering::Release);
                    // The driver records route success and the attempt terminal after
                    // queueing this event. Join that bounded tail before exposing the
                    // semantic terminal, so Run finalization cannot discard it.
                    if let Some(driver) = driver.take() {
                        driver.wait().await;
                    }
                }
                let finished = result
                    .as_ref()
                    .is_err_and(|error| error.code == "cancelled");
                Some((
                    result,
                    (
                        receiver,
                        publication,
                        publication_completed,
                        driver,
                        finished,
                    ),
                ))
            },
        );
        Self {
            inner: Box::pin(inner),
        }
    }
}

impl Stream for VendorOutputStream {
    type Item = Result<CanonicalEvent, ModelTurnError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

#[allow(clippy::too_many_arguments)]
async fn begin_attempt(
    gateway: &Gateway,
    route: &crate::db::models::RouteConfig,
    target: &SelectedTarget,
    input: &TurnInput,
    canonical_prefix: stravia_runtime_contract::protocol::ir::CanonicalPrefixView,
    mut prepared: PreparedAttempt,
    policy: AttemptRoutePolicy,
    mut deadline_guard: AttemptDeadlineGuard,
) -> Result<ModelTurn, AttemptFailure> {
    // 非流式推理与独立压缩一次性返回结果，只受共享空闲 deadline 约束。
    let first_token_timeout_ms = if prepared.compact || !input.request.stream.enabled {
        0
    } else {
        target.first_token_timeout_ms
    };
    prepared.first_token_timed_out = (first_token_timeout_ms != 0 && input.observer.is_some())
        .then(|| Arc::new(AtomicBool::new(false)));
    let model_turn_id = prepared.model_turn_id.clone();
    let route_context = prepared.route.clone();
    let generate_scope = prepared.generate_scope;
    let publication = VendorPublication {
        provider: Arc::new(prepared.pinned_execution.effective_provider()),
        current: Default::default(),
    };
    // 提供方视图仅用于续接证明和 Target 控制，本地历史仍使用客户端视图。
    // 证明必须涵盖完整输入，不能把 continuation delta 当作完整历史。
    let effective_request = Arc::clone(
        prepared
            .continuation_fallback
            .as_ref()
            .unwrap_or(&prepared.request),
    );
    let tool_feedback_enabled = prepared
        .metadata
        .contains_key(stravia_vendor_sdk::tool_feedback::OPTION);
    let target_identity = TargetIdentity {
        actual_model: prepared.actual_model.clone(),
        provider_id: prepared.route.provider_id.clone(),
        target_id: prepared.route.target_id.clone(),
        namespace: prepared.namespace.clone(),
        thinking_authority: prepared
            .thinking_source
            .authority
            .clone()
            .expect("prepared Target always has a thinking authority"),
        protocol_hint: prepared
            .route
            .egress
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| prepared.protocol_hint.clone()),
        response_continuation_available: prepared.response_continuation_available.clone(),
        publication: Some(publication.clone()),
    };
    let timeout_signal = prepared.first_token_timed_out.clone();
    let upstream_state = prepared.upstream_state.clone();
    let (output_tx, output_rx) = tokio::sync::mpsc::channel(VENDOR_OUTPUT_BUFFER_SIZE + 1);
    // 普通内容保持有界背压；预留的终态槽让到期驱动无需等待慢消费者即可结束。
    let terminal_output = output_tx
        .clone()
        .try_reserve_owned()
        .expect("new vendor output queue has terminal capacity");
    let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
    let operation_cancellation = input.cancellation.child_token();
    let driver_cancellation = operation_cancellation.clone();
    let driver_gateway = gateway.clone();
    let driver_route_id = route.id.to_string();
    let driver_target = target.clone();
    let principal = input.principal.clone();
    // Affinity uses the immutable canonical input, not Target controls or the
    // independently materialized vendor wire request.
    let parent_cancellation = input.cancellation.clone();
    let deadline = input.deadline.clone();
    let observer = input.observer.clone();
    let first_token_window = Arc::new(tokio::sync::Notify::new());
    let driver_first_token_window = first_token_window.clone();
    use tracing::Instrument as _;
    let parent = tracing::Span::current();
    let join = tokio::spawn(
        async move {
            drive_vendor_attempt(
                driver_gateway,
                driver_route_id,
                driver_target,
                principal,
                canonical_prefix,
                parent_cancellation,
                operation_cancellation,
                deadline,
                observer,
                prepared,
                policy,
                output_tx,
                terminal_output,
                ready_tx,
                driver_first_token_window,
            )
            .await;
        }
        .instrument(parent),
    );
    let mut driver = VendorDriverHandle {
        join: Some(join),
        cancellation: driver_cancellation,
        publication_completed: Arc::new(AtomicBool::new(false)),
        deadline_guard: None,
    };

    let ready_result = if first_token_timeout_ms == 0 {
        ready_rx.await
    } else {
        let window = || {
            let percent = 95 + rand::random::<u64>() % 11;
            let nanos = first_token_timeout_ms as u128 * 1_000_000 * percent as u128 / 100;
            Duration::new(
                (nanos / 1_000_000_000) as u64,
                (nanos % 1_000_000_000) as u32,
            )
        };
        let expiry = tokio::time::sleep(window());
        tokio::pin!(expiry);
        loop {
            tokio::select! {
                result = &mut ready_rx => break result,
                // 真实上游数据和重放都重新获得独立抖动的空闲窗口。
                _ = first_token_window.notified() => {
                    expiry.as_mut().reset(tokio::time::Instant::now() + window());
                }
                _ = &mut expiry => {
                    if let Some(signal) = timeout_signal {
                        signal.store(true, Ordering::Release);
                    }
                    let upstream_timed_out = upstream_state.load(Ordering::Acquire)
                        & UPSTREAM_FAILURE_MASK
                        == UPSTREAM_STARTED;
                    driver.cancellation.cancel();
                    drop(output_rx);
                    driver.wait().await;
                    deadline_guard.disarm();
                    return Err(if upstream_timed_out {
                        AttemptFailure::upstream(
                            stravia_runtime_contract::protocol::ir::AiErrorKind::Timeout,
                            None,
                            "first_token_timeout",
                            "Target did not produce a First Token before its timeout",
                            None,
                        )
                    } else {
                        AttemptFailure::terminal(
                            "first_token_timeout",
                            "Local Provider preparation exceeded the First Token timeout",
                        )
                    });
                }
            }
        }
    };

    match ready_result {
        Ok(Ok(ready)) => {
            driver.deadline_guard = Some(deadline_guard);
            Ok(ModelTurn {
                generate_scope,
                tool_feedback_enabled,
                model_turn_id,
                provider_request: effective_request,
                route: route_context,
                target: target_identity,
                output: Box::pin(VendorOutputStream::new(output_rx, driver, publication)),
                streamed: ready.streamed,
            })
        }
        Ok(Err(failure)) => {
            deadline_guard.disarm();
            drop(output_rx);
            driver.wait().await;
            Err(failure)
        }
        Err(_) => {
            deadline_guard.disarm();
            drop(output_rx);
            driver.wait().await;
            Err(AttemptFailure::terminal(
                "vendor_runtime_failed",
                "Vendor operation ended before publishing a result",
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_vendor_attempt(
    gateway: Gateway,
    route_id: String,
    target: SelectedTarget,
    principal: stravia_runtime_contract::Principal,
    canonical_prefix: stravia_runtime_contract::protocol::ir::CanonicalPrefixView,
    parent_cancellation: stravia_runtime_contract::CancellationToken,
    operation_cancellation: stravia_runtime_contract::CancellationToken,
    deadline: Deadline,
    failure_observer: Option<crate::interaction_observation::RunObserver>,
    mut prepared: PreparedAttempt,
    policy: AttemptRoutePolicy,
    output: tokio::sync::mpsc::Sender<VendorPublishedResult>,
    terminal_output: tokio::sync::mpsc::OwnedPermit<VendorPublishedResult>,
    ready: tokio::sync::oneshot::Sender<Result<VendorDriverReady, AttemptFailure>>,
    first_token_window: Arc<tokio::sync::Notify>,
) {
    let mut lifecycle = OutputLifecycle::new(
        &gateway,
        &principal,
        &parent_cancellation,
        &operation_cancellation,
        &deadline,
        &first_token_window,
        &policy,
        &target,
        &output,
        ready,
    );
    let mut auth_recovered = false;
    let mut continuation_replayed = false;
    let mut pending_attempt = None;

    loop {
        if parent_cancellation.is_cancelled() || operation_cancellation.is_cancelled() {
            operation_cancellation.cancel();
            return;
        }
        let attempt = pending_attempt.take().unwrap_or_else(|| {
            AttemptObservation::new(
                failure_observer.clone(),
                prepared.model_turn_id.clone(),
                prepared.route.target_id.clone(),
                prepared.route.provider_id.clone(),
                prepared.provider_name.clone(),
                prepared.actual_model.clone(),
                prepared.protocol_hint.clone(),
                prepared.egress_base_url.clone(),
                prepared.first_token_timed_out.clone(),
                AttemptCostContext {
                    pricing: prepared.pricing.clone(),
                    worker_cost: None,
                    cost_basis: prepared.cost_basis,
                    billing: prepared.billing.clone(),
                    billable: prepared.authorization != ModelTurnAuthorization::AdminInternal,
                    currency: gateway.custom_currency_snapshot(),
                    route_purpose: prepared.route_purpose,
                },
            )
            .with_upstream_state(prepared.upstream_state.clone())
            .with_usage_ledger(prepared.root_request.confirmed_usage.clone())
        });
        let mut first_token_ms = None;
        let outcome = lifecycle
            .run(&mut prepared, &attempt, &mut first_token_ms)
            .instrument(attempt.span())
            .await;
        let outcome = if let Some(error) = prepared.send_failure.lock().take() {
            let error = error.model_error();
            let mut failure = AttemptFailure::terminal(&error.code, &error.message);
            failure.error = Box::new(error);
            Err(failure)
        } else {
            outcome
        };

        let committed_upstream_failure = !parent_cancellation.is_cancelled()
            && lifecycle.committed()
            && matches!(&outcome, Err(failure) if failure.is_upstream());
        if (parent_cancellation.is_cancelled() || operation_cancellation.is_cancelled())
            && !committed_upstream_failure
        {
            operation_cancellation.cancel();
            drop(attempt);
            if let Some(lease) = prepared
                .model_turn_registration
                .as_deref()
                .and_then(ModelTurnRegistration::atomic_lease)
                && let Err(flush_error) = lease.flush_pending_model_turns().await
            {
                tracing::debug!(
                    error = %flush_error,
                    "deferred base model turn cursor flush failed after cancellation"
                );
            }
            return;
        }

        match outcome {
            Ok(VendorTerminal::Infer(mut response, publication)) => {
                attempt.observe_response(&response);
                let normalization = tokio::select! {
                    biased;
                    _ = publication.cancelled() => {
                        finish_vendor_failure(
                            &mut lifecycle,
                            &policy,
                            &target,
                            &gateway,
                            AttemptFailure::terminal(
                                "cancelled",
                                "Vendor result can no longer be published",
                            ),
                            &attempt,
                            terminal_output,
                            failure_observer.as_ref(),
                            prepared.attempt_credential_version,
                            prepared.attempt_account_hold.as_ref(),
                            prepared
                                .model_turn_registration
                                .as_deref()
                                .and_then(ModelTurnRegistration::atomic_lease),
                        )
                        .await;
                        return;
                    }
                    result = crate::media::ingest::normalize_response(
                        &gateway,
                        &principal,
                        &mut response,
                        &operation_cancellation,
                    ) => result,
                };
                if let Err(error) = normalization {
                    let failure =
                        AttemptFailure::terminal("output_media_ingest_failed", error.to_string());
                    finish_vendor_failure(
                        &mut lifecycle,
                        &policy,
                        &target,
                        &gateway,
                        failure,
                        &attempt,
                        terminal_output,
                        failure_observer.as_ref(),
                        prepared.attempt_credential_version,
                        prepared.attempt_account_hold.as_ref(),
                        prepared
                            .model_turn_registration
                            .as_deref()
                            .and_then(ModelTurnRegistration::atomic_lease),
                    )
                    .await;
                    return;
                }
                let published = lifecycle
                    .publish_terminal(
                        VendorTerminal::Infer(response, publication),
                        &attempt,
                        &mut first_token_ms,
                    )
                    .await;
                if let Some(first_token_ms) = published {
                    if policy.context.allows_cache_affinity() {
                        gateway
                            .cache_affinity
                            .record_success(
                                &principal,
                                &route_id,
                                &canonical_prefix,
                                &prepared.route.target_id,
                            )
                            .await;
                    }
                    policy.record_success(&target).await;
                    lifecycle.complete();
                    attempt.finish("completed", None, None, Some(first_token_ms), None);
                }
                return;
            }
            Ok(VendorTerminal::Compact(response, publication)) => {
                let published = lifecycle
                    .publish_terminal(
                        VendorTerminal::Compact(response, publication),
                        &attempt,
                        &mut first_token_ms,
                    )
                    .await;
                if let Some(first_token_ms) = published {
                    policy.record_success(&target).await;
                    lifecycle.complete();
                    attempt.finish("completed", None, None, Some(first_token_ms), None);
                }
                return;
            }
            Err(failure)
                if !lifecycle.committed()
                    && failure.error.code == "provider_auth_error"
                    && prepared.allow_recovery
                    && prepared.can_refresh_auth
                    && !auth_recovered
                    && policy.state.try_record_recovery_failure(
                        &selected_target_key(&target),
                        policy.epoch,
                        target.target_retry_budget,
                        target.target_cooldown_ms,
                    ) =>
            {
                attempt.finish(
                    "failed",
                    failure.diagnostic.status_code,
                    Some("provider_auth_error".into()),
                    None,
                    Some(&failure.diagnostic),
                );
                let admin_runtime = gateway.admin_runtime();
                let refresh = admin_runtime.recover_provider_auth_with_lease(
                    &gateway,
                    &prepared.route.provider_id,
                    &prepared.pinned_execution,
                    operation_cancellation.clone(),
                    deadline.clone(),
                    failure_observer.as_ref(),
                );
                let refreshed = tokio::select! {
                    biased;
                    _ = parent_cancellation.cancelled() => {
                        operation_cancellation.cancel();
                        Err(RuntimeError::Cancelled.into())
                    }
                    () = deadline.wait() => {
                        operation_cancellation.cancel();
                        Err(RuntimeError::DeadlineExceeded.into())
                    }
                    result = refresh => result,
                };
                let error = match refreshed {
                    Ok(()) => {
                        auth_recovered = true;
                        continue;
                    }
                    Err(error) => error,
                };
                // 刷新服务的网络故障不是凭据撤销证据，保持其真实错误分类。
                finish_vendor_failure(
                    &mut lifecycle,
                    &policy,
                    &target,
                    &gateway,
                    classify_vendor_error(error),
                    &attempt,
                    terminal_output,
                    failure_observer.as_ref(),
                    prepared.attempt_credential_version,
                    prepared.attempt_account_hold.as_ref(),
                    prepared
                        .model_turn_registration
                        .as_deref()
                        .and_then(ModelTurnRegistration::atomic_lease),
                )
                .await;
                return;
            }
            Err(failure)
                if !lifecycle.committed()
                    && !prepared.compact
                    && !continuation_replayed
                    && matches!(
                        failure.error.code.as_str(),
                        "continuation_unavailable" | "continuation_not_found"
                    )
                    && (prepared.continuation_fallback.is_some()
                        || failure.error.code == "continuation_not_found") =>
            {
                // 明确未执行的续接拒绝只让优化失效，不提前结算 attempt 或健康。
                // 恢复仍经完整媒体交付、固定组件租约和发送门禁，真实失败才结算。
                if let Some(fallback) = prepared.continuation_fallback.take() {
                    prepared.request = fallback;
                    prepared.boundaries.restore_continuation_fallback();
                }
                crate::router::clear_previous_response_id(Arc::make_mut(&mut prepared.request));
                prepared
                    .metadata
                    .insert("continuation_replay".into(), serde_json::Value::Bool(true));
                prepared.continuation_send_reset = true;
                continuation_replayed = true;
                pending_attempt = Some(attempt);
                first_token_window.notify_one();
            }
            Err(failure) => {
                if failure.error.upstream_error_kind == Some(AiErrorKind::ContentFiltered)
                    && !prepared.compact
                {
                    policy
                        .state
                        .record_content_filter(&principal, &route_id, &canonical_prefix)
                        .await;
                }
                finish_vendor_failure(
                    &mut lifecycle,
                    &policy,
                    &target,
                    &gateway,
                    failure,
                    &attempt,
                    terminal_output,
                    failure_observer.as_ref(),
                    prepared.attempt_credential_version,
                    prepared.attempt_account_hold.as_ref(),
                    prepared
                        .model_turn_registration
                        .as_deref()
                        .and_then(ModelTurnRegistration::atomic_lease),
                )
                .await;
                return;
            }
        }
    }
}

enum VendorTerminal {
    Infer(
        Box<stravia_runtime_contract::protocol::ir::AiResponse>,
        VendorPublicationFence,
    ),
    Compact(
        stravia_runtime_contract::protocol::ir::NativeCompactionResponse,
        VendorPublicationFence,
    ),
}

fn mark_upstream_operation_finished(
    upstream_state: &AtomicU8,
    result: &anyhow::Result<VendorExecution>,
    deadline: &Deadline,
) {
    let ended_by_deadline =
        deadline.is_exceeded() && result.as_ref().err().is_some_and(runtime_error_is_deadline);
    if !ended_by_deadline {
        upstream_state.fetch_or(UPSTREAM_FINISHED, Ordering::AcqRel);
    }
}

fn runtime_error_is_deadline(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<RuntimeError>(),
        Some(RuntimeError::DeadlineExceeded)
            | Some(RuntimeError::Plugin {
                kind: ErrorKind::DeadlineExceeded,
                ..
            })
    )
}

fn classify_vendor_operation_error(
    error: anyhow::Error,
    upstream_state: &AtomicU8,
    deadline: &Deadline,
) -> AttemptFailure {
    if deadline.is_exceeded()
        && upstream_state.load(Ordering::Acquire) & UPSTREAM_FAILURE_MASK == UPSTREAM_STARTED
        && runtime_error_is_deadline(&error)
    {
        AttemptFailure::upstream(
            stravia_runtime_contract::protocol::ir::AiErrorKind::Timeout,
            None,
            "deadline_exceeded",
            "Model Turn deadline exceeded",
            None,
        )
    } else {
        classify_vendor_error(error)
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_vendor_failure(
    lifecycle: &mut OutputLifecycle<'_>,
    policy: &AttemptRoutePolicy,
    target: &SelectedTarget,
    gateway: &Gateway,
    mut failure: AttemptFailure,
    attempt: &AttemptObservation,
    terminal_output: tokio::sync::mpsc::OwnedPermit<VendorPublishedResult>,
    observer: Option<&crate::interaction_observation::RunObserver>,
    credential_version: Option<crate::db::models::ProviderCredentialVersion>,
    account_hold_context: Option<&AttemptAccountHoldContext>,
    atomic_lease: Option<&crate::plugin::atomic_lease::AtomicLeaseGuard>,
) {
    // ADR-0111：上游确定性账号受限/需验证证据 → 持久化账号挂起，不走凭据失效。
    if let Some(signal) = failure.account_hold.as_ref()
        && let Some(context) = account_hold_context
        && let Some(provider_id) = target.provider_id()
    {
        gateway
            .record_provider_account_hold(provider_id.as_str(), context.to_evidence(signal))
            .await;
    } else if failure.error.code == "provider_auth_error"
        && failure.is_upstream()
        && let Some(version) = credential_version
        && let Some(provider_id) = target.provider_id()
    {
        // ADR-0073：上游确认的凭据拒绝 → 持久化 Provider 失效。OAuth 恢复路径
        // 在此之前已尝试刷新；走到这里的拒绝即恢复耗尽后的终态。条件写失败只
        // 记 warn，不改变本失败的既有处理。
        gateway
            .mark_provider_credential_invalid(provider_id.as_str(), version)
            .await;
    }
    if lifecycle.committed() && failure.is_upstream() && failure.error.code == "upstream_error" {
        failure.error.code = "upstream_stream_error".into();
        failure.error.message = "Vendor upstream stream error".into();
    }
    let status = failure.diagnostic.status_code;
    let code = failure.error.code.clone();
    if lifecycle.committed()
        && failure.is_upstream()
        && failure.error.code != "deadline_exceeded"
        && !failure.vendor_invalid_request
        && !request_level_failure(&failure)
        && !failure.suspend_model_allowance(gateway, target).await
    {
        policy.record_failure(target, failure.retry_after);
    }
    attempt.finish(
        "failed",
        status,
        Some(code),
        None,
        Some(&failure.diagnostic),
    );
    if let Some(lease) = atomic_lease
        && let Err(flush_error) = lease.flush_pending_model_turns().await
    {
        tracing::debug!(
            error = %flush_error,
            "deferred base model turn cursor flush failed after vendor failure"
        );
    }
    lifecycle
        .publish_failure(failure, terminal_output, observer)
        .await;
}

fn classify_vendor_error(error: anyhow::Error) -> AttemptFailure {
    match error.downcast::<RuntimeError>() {
        Ok(error) => {
            if let Some(signal) = error.account_hold_signal() {
                return AttemptFailure::upstream(
                    stravia_runtime_contract::protocol::ir::AiErrorKind::AuthorizationError,
                    error.upstream_status(),
                    "provider_account_held",
                    "Provider account requires manual intervention",
                    None,
                )
                .with_status(error.upstream_status())
                .with_diagnostic_message(error.diagnostic_message().map(str::to_owned))
                .with_account_hold(signal);
            }
            if error.is_vendor_invalid_request() {
                return AttemptFailure::upstream(
                    stravia_runtime_contract::protocol::ir::AiErrorKind::InvalidRequest,
                    error.upstream_status(),
                    "upstream_invalid_request",
                    "Vendor rejected request as invalid",
                    None,
                )
                .with_client_status(Some(400))
                .with_diagnostic_message(error.diagnostic_message().map(str::to_owned))
                .with_vendor_invalid_request();
            }
            if error.is_upstream_failure() {
                return classify_upstream_failure(
                    error.model_error_kind(),
                    error.upstream_status(),
                    error.retry_after(),
                    error.transport_failure(),
                    error.diagnostic_message().map(str::to_owned),
                );
            }
            match error {
                RuntimeError::Plugin {
                    kind,
                    diagnostic_message,
                    upstream_status,
                    ..
                } => classify_vendor_kind(
                    kind,
                    upstream_status,
                    (!diagnostic_message.trim().is_empty()).then_some(diagnostic_message),
                ),
                RuntimeError::Cancelled => {
                    AttemptFailure::terminal("cancelled", "Vendor operation was cancelled")
                }
                RuntimeError::DeadlineExceeded => AttemptFailure::terminal(
                    "deadline_exceeded",
                    "Vendor operation exceeded its deadline",
                ),
                RuntimeError::ResourceExhausted => AttemptFailure::terminal(
                    "vendor_resource_exhausted",
                    "Vendor plugin exceeded a resource limit",
                ),
                RuntimeError::Trapped => AttemptFailure::terminal(
                    "vendor_plugin_trapped",
                    "Vendor plugin execution failed",
                ),
                RuntimeError::InvalidOutput => AttemptFailure::terminal(
                    "vendor_output_invalid",
                    "Vendor plugin returned an invalid typed result",
                ),
            }
        }
        Err(_) => AttemptFailure::terminal(
            "vendor_runtime_failed",
            "Vendor operation could not be executed",
        ),
    }
}

fn classify_upstream_failure(
    model_error_kind: Option<stravia_runtime_contract::protocol::ir::AiErrorKind>,
    upstream_status: Option<u16>,
    retry_after: Option<Duration>,
    transport_failure: Option<TransportFailure>,
    diagnostic_message: Option<String>,
) -> AttemptFailure {
    use stravia_runtime_contract::protocol::ir::{AiError, AiErrorKind};

    let kind = match (upstream_status, model_error_kind) {
        (Some(401), _) => AiErrorKind::AuthenticationError,
        (_, Some(kind)) => kind,
        (Some(status), None) => AiError::kind_from_status(status, None),
        (None, None) => AiErrorKind::Unknown,
    };
    if kind == AiErrorKind::ContentFiltered {
        return AttemptFailure::upstream(
            kind,
            upstream_status,
            "content_filtered",
            "The upstream content policy blocked this request.",
            None,
        )
        .with_client_status(Some(400))
        .with_diagnostic_message(diagnostic_message);
    }
    let authentication_failed =
        upstream_status != Some(403) && kind == AiErrorKind::AuthenticationError;
    let (code, message) = if authentication_failed {
        ("provider_auth_error", "Vendor authentication failed")
    } else {
        ("upstream_error", "Vendor upstream request failed")
    };
    AttemptFailure::upstream(kind, upstream_status, code, message, retry_after)
        .with_status(upstream_status)
        .with_transport_failure(transport_failure)
        .with_diagnostic_message(diagnostic_message)
}

fn classify_vendor_kind(
    kind: ErrorKind,
    upstream_status: Option<u16>,
    diagnostic_message: Option<String>,
) -> AttemptFailure {
    if let Some(signal) = kind.account_hold_signal() {
        return AttemptFailure::upstream(
            stravia_runtime_contract::protocol::ir::AiErrorKind::AuthorizationError,
            upstream_status,
            "provider_account_held",
            "Provider account requires manual intervention",
            None,
        )
        .with_status(upstream_status)
        .with_diagnostic_message(diagnostic_message)
        .with_account_hold(signal);
    }
    if kind.is_vendor_invalid_request() {
        return AttemptFailure::upstream(
            stravia_runtime_contract::protocol::ir::AiErrorKind::InvalidRequest,
            upstream_status,
            "upstream_invalid_request",
            "Vendor rejected request as invalid",
            None,
        )
        .with_client_status(Some(400))
        .with_diagnostic_message(diagnostic_message)
        .with_vendor_invalid_request();
    }
    let model_error_kind = kind.model_error_kind();
    let retry_after = kind.retry_after();
    let transport_failure = kind.transport_failure();
    match kind {
        ErrorKind::Upstream(_) => classify_upstream_failure(
            model_error_kind,
            upstream_status,
            retry_after,
            transport_failure,
            diagnostic_message,
        ),
        ErrorKind::ContinuationUnavailable => AttemptFailure::terminal(
            "continuation_unavailable",
            "Vendor continuation transport is no longer available",
        ),
        ErrorKind::ContinuationNotFound => AttemptFailure::terminal(
            "continuation_not_found",
            "Vendor continuation is no longer available",
        )
        .upstream_origin()
        .with_status(upstream_status),
        ErrorKind::ProtectedReasoningRejected => AttemptFailure::terminal(
            "protected_reasoning_rejected",
            "Vendor rejected protected reasoning replay",
        )
        .upstream_origin()
        .with_status(upstream_status),
        ErrorKind::Auth => {
            AttemptFailure::terminal("provider_auth_error", "Vendor authentication failed")
                .upstream_origin()
                .with_status(upstream_status)
        }
        ErrorKind::Unsupported => AttemptFailure::reroutable(
            "vendor_operation_unsupported",
            "Vendor operation is not supported",
        ),
        ErrorKind::Invalid => AttemptFailure::terminal(
            "vendor_request_invalid",
            "Vendor operation input was rejected",
        )
        .with_diagnostic_message(diagnostic_message),
        ErrorKind::InvalidResponse => AttemptFailure::terminal(
            "vendor_response_invalid",
            "Vendor upstream response could not be parsed",
        ),
        ErrorKind::Trapped => {
            AttemptFailure::terminal("vendor_plugin_trapped", "Vendor plugin execution failed")
        }
        ErrorKind::Cancelled => {
            AttemptFailure::terminal("cancelled", "Vendor operation was cancelled")
        }
        ErrorKind::DeadlineExceeded => AttemptFailure::terminal(
            "deadline_exceeded",
            "Vendor operation exceeded its deadline",
        ),
        ErrorKind::ResourceExhausted => AttemptFailure::terminal(
            "vendor_resource_exhausted",
            "Vendor plugin exceeded a resource limit",
        )
        .with_diagnostic_message(diagnostic_message),
        ErrorKind::ProviderNotFound => AttemptFailure::terminal(
            "vendor_provider_not_found",
            "Vendor provider profile is no longer available",
        ),
    }
}

fn stream_delta_failure(delta: &AiStreamDelta, preserve_upstream_error: bool) -> AttemptFailure {
    match delta {
        AiStreamDelta::StreamError { error } => {
            let mut failure = classify_upstream_failure(
                Some(error.kind.clone()),
                error.status_code,
                None,
                None,
                Some(error.message.clone()),
            );
            if failure.error.code == "upstream_error" {
                failure.error.code = "upstream_stream_error".into();
                failure.error.message = "Vendor upstream stream error".into();
            }
            if preserve_upstream_error {
                if let Some(status) = error.status_code.filter(|status| *status >= 400) {
                    failure.error.upstream_status = Some(status);
                }
                failure.error.upstream_body = error.raw.clone().map(|mut body| {
                    crate::interaction_observation::redact_value(&mut body);
                    Box::new(body)
                });
            }
            failure
        }
        AiStreamDelta::UnexpectedEof => AttemptFailure::terminal(
            "upstream_stream_incomplete",
            "Vendor upstream stream ended unexpectedly",
        )
        .upstream_origin(),
        _ => unreachable!("only terminal stream failures are classified"),
    }
}

async fn provider_vendor(gateway: &Gateway, provider_id: &str) -> Option<String> {
    gateway
        .storage
        .providers()
        .get(provider_id)
        .await
        .ok()
        .flatten()
        .and_then(|provider| {
            crate::router::vendor_rejection::normalize_vendor(provider.vendor.as_deref())
        })
}

/// Records an upstream failure on an early-return path that never reaches
/// `RouteAttemptPolicy::record_failure`. Local preparation/validation failures
/// are excluded; dropping/skipping the policy only releases their reservation.
fn record_upstream_failure(
    attempts: &RouteAttemptPolicy,
    target: &SelectedTarget,
    failure: &AttemptFailure,
) {
    if failure.is_upstream() && !failure.vendor_invalid_request && !request_level_failure(failure) {
        attempts.state().record_failure_with_retry_after(
            target,
            attempts.current_epoch(),
            failure.retry_after,
        );
    }
}

const MAX_SAME_TARGET_EMPTY_STREAM_EOF_RETRIES: u8 = 1;

fn is_empty_stream_eof(kind: &AiErrorKind, failure: &AttemptFailure) -> bool {
    matches!(kind, AiErrorKind::UnexpectedEof)
        && failure.transport_failure.is_none()
        && failure.diagnostic.status_code.is_none()
}

/// 路由判定使用的上游错误类别。Vendor 直接声明的凭据拒绝与流中断没有 canonical
/// `upstream_error_kind`，但同样是上游失败，必须按对应类别换 Target。
fn failure_kind(failure: &AttemptFailure) -> Option<AiErrorKind> {
    if let Some(kind) = &failure.error.upstream_error_kind {
        return Some(kind.clone());
    }
    if !failure.is_upstream() {
        return None;
    }
    match failure.error.code.as_str() {
        "provider_auth_error" => Some(AiErrorKind::AuthenticationError),
        "upstream_stream_incomplete" => Some(AiErrorKind::UnexpectedEof),
        _ => None,
    }
}

fn request_level_failure(failure: &AttemptFailure) -> bool {
    if matches!(
        failure.error.code.as_str(),
        "protected_reasoning_rejected" | "continuation_not_found"
    ) {
        return true;
    }
    failure
        .error
        .upstream_error_kind
        .as_ref()
        .is_some_and(|kind| {
            let diagnostic = failure.diagnostic.message.as_ref().map(|message| {
                serde_json::from_str::<serde_json::Value>(message)
                    .unwrap_or_else(|_| serde_json::json!({"message": message}))
            });
            AiError::is_request_error_evidence(kind, failure.error.upstream_body.as_deref())
                || AiError::is_request_error_evidence(kind, diagnostic.as_ref())
        })
}

fn attempt_failure_retryable(failure: &AttemptFailure) -> bool {
    if matches!(
        failure.error.code.as_str(),
        "target_rpm_busy" | "target_ineligible" | "target_purpose_mismatch"
    ) {
        return true;
    }
    if !failure.is_upstream() {
        return failure.try_next_target;
    }
    if failure.vendor_invalid_request || request_level_failure(failure) {
        return false;
    }
    failure_kind(failure).is_some_and(|kind| kind.is_retryable())
}

fn target_namespace(
    provider_id: &str,
    supplier_id: &str,
    provider: &stravia_vendor_sdk::ProviderSnapshot,
    oauth_connection_id: Option<&str>,
    target_key: &str,
    actual_model: &str,
    proxy_mode: &str,
) -> String {
    let credential_identity = oauth_connection_id
        .map(|connection_id| namespace_fingerprint(&("oauth", connection_id)))
        .unwrap_or_else(|| namespace_fingerprint(&provider.credentials));
    // 兼容 0060 迁移前按 use_proxy: bool 编码的持久化指纹：直连（none）继续序列化为 false，
    // system 与命名代理 ID 序列化为字符串，JSON 布尔与字符串互不碰撞。
    let proxy_identity = if proxy_mode == crate::outbound_proxy::PROXY_MODE_NONE {
        serde_json::Value::Bool(false)
    } else {
        serde_json::Value::String(proxy_mode.to_owned())
    };
    namespace_fingerprint(&(
        target_key,
        provider_id,
        supplier_id,
        provider.channel.as_str(),
        provider.protocol.as_str(),
        proxy_identity,
        provider.base_url.as_str(),
        actual_model,
        credential_identity,
        &provider.options,
    ))
}

// Chat 的 reasoning_content 与 Gemini 延迟签名之前的思考都解为无签名 Thinking。
// 在出站副本上区分两者；恢复的历史以条目实际来源为准，不能用本次入口覆盖。
fn project_chat_reasoning_for_gemini(request: &mut AiRequest) -> bool {
    use stravia_runtime_contract::protocol::ids::Protocol;
    use stravia_runtime_contract::protocol::ir::Role;
    let ingress = request
        .meta
        .source_protocol
        .map(|endpoint| endpoint.protocol);
    let mut changed = false;
    for item in &mut request.items {
        if item.role != Role::Assistant || !matches!(&item.content, MessageContent::Blocks(_)) {
            continue;
        }
        let origin = stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(item)
            .map(|source| source.protocol.and_then(|id| id.protocol()))
            .unwrap_or(ingress);
        if origin != Some(Protocol::OpenAICompatible) {
            continue;
        }
        let MessageContent::Blocks(blocks) = &mut item.content else {
            unreachable!()
        };
        for block in blocks {
            if let ContentBlock::Thinking {
                thinking,
                signature: None,
            } = block
                && !thinking.is_empty()
            {
                *block = ContentBlock::Reasoning {
                    summary: Vec::new(),
                    content: vec![std::mem::take(thinking)],
                    encrypted_content: None,
                };
                changed = true;
            }
        }
    }
    changed
}

fn item_has_thinking(item: &stravia_runtime_contract::protocol::ir::AiItem) -> bool {
    matches!(&item.content, MessageContent::Blocks(blocks) if blocks.iter().any(|block| {
        matches!(
            block,
            ContentBlock::Thinking { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::RedactedThinking { .. }
        )
    }))
}

/// 只改出站副本；在续接、压缩和插件派发前逐载荷核验签发域。
fn prepare_protected_reasoning(
    request: &mut AiRequest,
    source: &stravia_runtime_contract::thinking_provenance::ThinkingSource,
    boundaries: Option<&mut crate::generation_chain::AttemptBoundaries>,
) -> Result<bool, &'static str> {
    use stravia_runtime_contract::protocol::ids::Protocol;
    use stravia_runtime_contract::protocol::ir::Role;
    use stravia_runtime_contract::protocol::ir::instructions::project_instructions;
    use stravia_runtime_contract::protocol::ir::vendor_ext::STRIPPED_THINKING_ORDINALS;
    let gemini =
        source.protocol.as_ref().and_then(|id| id.protocol()) == Some(Protocol::GoogleGemini);
    let (leading, projected) = project_instructions(&request.items);
    let leading = leading.len();
    for (original, item) in request.items[leading..].iter().zip(projected) {
        // 只拦截回放会转成正文或移除的指令块；原生多模态能力由出口判断。
        if matches!(original.role, Role::System | Role::Developer)
            && !original.is_configuration_update()
            && item_has_thinking(original)
        {
            item?;
        }
    }
    // 必须先于剥签：不要将上次已剥签的块误认作原本无签名的 Chat 明文，也不改变其序号。
    let projected = gemini
        && !request
            .meta
            .vendor
            .egress
            .contains_key(STRIPPED_THINKING_ORDINALS)
        && project_chat_reasoning_for_gemini(request);
    let track_removals = boundaries
        .as_deref()
        .is_some_and(crate::generation_chain::AttemptBoundaries::has_map);
    let mut removed = Vec::new();
    let changed = stravia_protocol_codec::transform::prepare_thinking_replay_with_removals(
        request,
        |item, block| {
            source.provenance(item, block)
                == stravia_runtime_contract::thinking_provenance::ThinkingProvenance::Own
        },
        |index| {
            if track_removals {
                removed.push(index);
            }
        },
    );
    if let Some(boundaries) = boundaries {
        boundaries.record_removed_items(&removed);
    }
    // 插件仍按原角色计步；把边界系在幸存条目上，后续切片或裁剪不依赖绝对索引。
    if changed {
        stravia_runtime_contract::protocol::ir::instructions::preserve_inline_boundary(
            &mut request.items[leading..],
        )?;
    }
    Ok(changed || projected)
}

/// 受保护推理签发作用域：签名/密文由部署按凭据签发，是否再绑定模型由出口协议决定。
/// 不含路由 Target、代理开关与 vendor 选项——它们变化不会让签名失效。
fn thinking_authority(
    supplier_id: &str,
    protocol_hint: &str,
    provider: &stravia_vendor_sdk::ProviderSnapshot,
    oauth_connection_id: Option<&str>,
    actual_model: &str,
) -> String {
    let credential_identity = oauth_connection_id
        .map(|connection_id| namespace_fingerprint(&("oauth", connection_id)))
        .unwrap_or_else(|| namespace_fingerprint(&provider.credentials));
    // 只有已知可跨模型回放的协议才省略模型；私有协议没有这项保证。
    let model =
        stravia_runtime_contract::protocol::ids::ProtocolEndpoint::from_identifier(protocol_hint)
            .is_none_or(|endpoint| {
                stravia_protocol_codec::transform::protected_thinking_binds_model(endpoint.protocol)
            })
            .then_some(actual_model);
    namespace_fingerprint(&(
        supplier_id,
        provider.channel.as_str(),
        protocol_hint,
        provider.base_url.trim(),
        credential_identity,
        model,
    ))
}

fn request_requires_affinity(request: &AiRequest) -> bool {
    !crate::generation_chain::request_preserves_upstream_response(request)
}

fn header_pairs(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

pub(crate) fn generation_session_affinity(
    principal: &stravia_runtime_contract::Principal,
    target_key: &str,
    root_id: &str,
) -> String {
    namespace_fingerprint(&("session", principal.continuation_key(), target_key, root_id))
}

fn namespace_fingerprint<T: serde::Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(
        &stravia_runtime_contract::protocol::ir::canonical::hash_bytes(&bytes),
    )
}

fn scoped_session_transport_affinity(
    principal: &stravia_runtime_contract::Principal,
    target_key: &str,
    identifier: &str,
) -> String {
    let fingerprint = crate::generation_chain::generation_session_id_fingerprint(identifier);
    namespace_fingerprint(&(
        principal.continuation_key(),
        target_key,
        fingerprint.as_str(),
    ))
}

fn request_contains_video(request: &AiRequest) -> bool {
    request.items.iter().any(|message| {
        let stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) =
            &message.content
        else {
            return false;
        };
        blocks.iter().any(|block| {
            matches!(
                block,
                stravia_runtime_contract::protocol::ir::ContentBlock::Video { .. }
            )
        })
    })
}

impl super::ClientToolPlan {
    /// 续请求尚未发送模型请求。只有原生图像声明会令当轮工具随目标变化；此时复用
    /// 相同的选路、协议选择和裁剪，不发送模型请求，也不消耗目的地请求额度。
    pub(crate) async fn project_for_children(
        &self,
        gateway: &Gateway,
        principal: &stravia_runtime_contract::Principal,
        request: &mut Arc<AiRequest>,
        headers: &reqwest::header::HeaderMap,
        cancellation: &stravia_runtime_contract::CancellationToken,
        deadline: &Deadline,
    ) -> Result<GenerateExposureScope, ModelTurnError> {
        let route = gateway
            .model_cache
            .read()
            .await
            .resolve(&request.model)
            .cloned()
            .ok_or_else(|| ModelTurnError::new("model_not_found", "Model is unavailable"))?;
        Security::new(gateway.storage.auth())
            .authorize_principal_model(principal, &route)
            .await
            .map_err(model_turn_gateway_error)?;
        if self.native_image == super::NativeImageIntent::Absent {
            return Ok(self.generation_scope());
        }
        let executor = LiveModelTurnExecutor::new(
            gateway.background_clone(),
            gateway.generation_chains.continuation_lookup(),
        );
        let prefix_view =
            stravia_runtime_contract::protocol::ir::CanonicalPrefixView::new(Arc::clone(request));
        let mut attempts = executor
            .selector
            .select_with_worker_queue(
                &gateway.model_cache,
                &gateway.rpm_admission,
                &crate::rpm::current_root_request(),
                principal,
                &route.id,
                &prefix_view,
                request.meta.media_routing.as_ref(),
                None,
                crate::router::selection::estimate_uncached_input_tokens(request),
                &crate::router::GenerationParentTarget::Unresolved,
                &Default::default(),
                &Default::default(),
                cancellation,
                deadline,
            )
            .await?;
        let unavailable =
            || ModelTurnError::new("model_unavailable", "Tool plan target unavailable");
        let target = attempts.next_healthy().ok_or_else(unavailable)?;
        let (provider, model) = target.destination.as_provider().ok_or_else(unavailable)?;
        let actual = match model.as_str().trim() {
            "*" => route.model_id.as_str(),
            "" => return Err(unavailable()),
            model => model,
        };
        let mut context = VendorCallContext::new(cancellation.clone(), deadline.clone());
        context.client_headers = header_pairs(headers);
        let mut execution = gateway
            .prepare_vendor_execution(
                provider.as_str(),
                Some(actual),
                stravia_vendor_sdk::Operation::Infer,
                &context,
            )
            .await
            .map_err(|_| unavailable())?;
        gateway
            .select_vendor_protocol(&mut execution, request, &context)
            .await
            .map_err(|_| unavailable())?;
        let egress = stravia_protocol_codec::registry::ProtocolRegistry::global()
            .resolve_alias(execution.protocol().trim());
        self.project_generation(&execution, egress, request)
            .map_err(|failure| *failure.error)
    }

    pub(crate) fn generation_scope(&self) -> GenerateExposureScope {
        let models = self.generation_models.as_deref();
        GenerateExposureScope {
            image: models.is_some_and(|m| !m.image.is_empty()),
            speech: models.is_some_and(|m| !m.speech.is_empty()),
        }
    }

    /// 只修改当前 Target 的工具。确定不编码时保留原自动候选；未知或无法满足强制选择时换目标。
    fn project_generation(
        &self,
        execution: &PreparedVendorExecution,
        egress: Option<stravia_runtime_contract::protocol::ids::ProtocolId>,
        request: &mut Arc<AiRequest>,
    ) -> Result<GenerateExposureScope, AttemptFailure> {
        use super::NativeImageIntent;
        use crate::media_generation::platform;
        use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
        use stravia_runtime_contract::protocol::ir::NativeTool;

        let models = self.generation_models.as_deref();
        let generate = self.generation_scope();
        if self.native_image == NativeImageIntent::Absent {
            return Ok(generate);
        }
        let model = execution.provider().model_metadata.as_ref();
        let delivery = match (execution.forwards_responses_image_generation(), egress) {
            _ if model.is_some_and(vendor_metadata_declares_only_image_operation) => None,
            (Some(false), _) => Some(false),
            (Some(true), Some(protocol)) if protocol != OPEN_RESPONSES_2026_04_24 => Some(false),
            (Some(true), Some(_)) => model.map(|_| true),
            _ => None,
        };
        match delivery {
            Some(false) if self.native_image == NativeImageIntent::Optional => {
                Arc::make_mut(request).parameters.native_tools.retain(|tool| !matches!(tool, NativeTool::ImageGeneration(_)));
                Ok(generate)
            }
            Some(true) if stravia_protocol_codec::codec::open_responses::hosted_image_generation_requested(request) => {
                // 唯一声明工具的 required 不能被后来注入的平台工具满足。
                use stravia_runtime_contract::protocol::ir::{NativeToolKind, ToolChoice};
                if self.native_image == NativeImageIntent::Forced
                    && matches!(request.tool_choice, Some(ToolChoice::Required))
                    && request.tools.as_ref().is_some_and(|tools| !tools.is_empty())
                {
                    Arc::make_mut(request).tool_choice = Some(ToolChoice::Native(NativeToolKind::ImageGeneration));
                }
                if self.generate_declared || !generate.image {
                    return Ok(generate);
                }
                let scope = GenerateExposureScope { image: false, ..generate };
                let tools = &mut Arc::make_mut(request).tools;
                if let Some(list) = tools {
                    if let Some(models) = models.filter(|m| !m.speech.is_empty()) {
                        if let Some(spec) = list.iter_mut().find(|t| t.name == platform::TOOL_NAME) {
                            platform::apply_scope(spec, &[], &models.speech, self.activity_title);
                        }
                    } else {
                        list.retain(|t| t.name != platform::TOOL_NAME);
                        if list.is_empty() {
                            *tools = None;
                        }
                    }
                }
                Ok(scope)
            }
            _ => Err(AttemptFailure::reroutable(
                "native_image_generation_unsupported",
                "No eligible Target can forward the requested native image_generation tool and choice",
            )),
        }
    }
}

fn vendor_metadata_declares_only_image_operation(
    metadata: &stravia_vendor_sdk::ModelMetadata,
) -> bool {
    let mut declares_image = false;
    for capability in &metadata.capabilities {
        if matches!(capability.as_str(), "media_image" | "image_output") {
            declares_image = true;
        } else if stravia_vendor_sdk::Capability::parse(capability).is_some() {
            return false;
        }
    }
    declares_image
}

fn vendor_metadata_supports_modality(
    metadata: &stravia_vendor_sdk::ModelMetadata,
    modality: &str,
) -> bool {
    metadata
        .extensions
        .get("modalities")
        .and_then(serde_json::Value::as_object)
        .and_then(|modalities| modalities.get("input"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|inputs| {
            inputs.iter().any(|value| {
                value
                    .as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case(modality))
            })
        })
}

fn interruption_error(deadline: &Deadline) -> ModelTurnError {
    if deadline.is_exceeded() {
        ModelTurnError::new("deadline_exceeded", "Model Turn deadline exceeded")
    } else {
        ModelTurnError::new("cancelled", "Model Turn cancelled")
    }
}

fn attachment_ingest_error(
    error: stravia_runtime_contract::artifact::ArtifactError,
) -> ModelTurnError {
    let mapping = crate::agent::artifact::artifact_error_mapping(&error);
    let mut error = ModelTurnError::new("attachment_ingest_failed", mapping.diagnostic_message);
    // ModelTurnError has one status carrier; the response renderer keeps this code platform-owned.
    error.upstream_status = Some(mapping.status);
    error
}

fn model_turn_gateway_error(error: GatewayError) -> ModelTurnError {
    ModelTurnError::new(error.stable_code(), error.message())
}

#[cfg(test)]
mod tests;
