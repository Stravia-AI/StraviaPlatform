use crate::Gateway;
use crate::history_marker::{HiddenHistorySegment, HistoryMarker, HistoryMarkerError};
use crate::model_turn::ModelTurn;
use crate::tool_execution::DetachedPlatformExecution;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
use stravia_runtime_contract::protocol::ir::AiItem;
use stravia_runtime_contract::protocol::ir::AiItemAudience;
use stravia_runtime_contract::protocol::ir::AiItemProvenance;
use stravia_runtime_contract::protocol::ir::AiItemStatus;
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::protocol::ir::AiResponse;
use stravia_runtime_contract::protocol::ir::ContentBlock;
use stravia_runtime_contract::protocol::ir::MessageContent;
use stravia_runtime_contract::protocol::ir::vendor_ext::OPEN_RESPONSES_PROVIDER_STORE_META;

use super::ledger::RunLedger;
use super::projection::ProjectedDeltaBatch;
use super::{ClientProjectionSession, Phase, PhaseTracker};

/// Stream hooks may edit semantic deltas, but structural media events are
/// read-only. Reconcile by media order rather than item offsets: dropping text
/// may shift offsets, and replacing the whole Completed response would undo
/// those edits. The producer already stored these leaves; do not ingest again.
pub(super) fn reconcile_completed_media(
    response: &mut AiResponse,
    completed_items: Vec<AiItem>,
) -> Result<(), String> {
    let mut media = std::collections::VecDeque::new();
    for mut item in completed_items {
        if let MessageContent::Blocks(blocks) = &mut item.content {
            visit_completion_media(blocks, &mut |block| {
                media.push_back(std::mem::replace(
                    block,
                    ContentBlock::Text {
                        text: std::sync::Arc::new(String::new()),
                        cache_control: None,
                    },
                ));
                Ok(())
            })?;
        }
    }
    for item in &mut response.items {
        if let MessageContent::Blocks(blocks) = &mut item.content {
            visit_completion_media(blocks, &mut |block| {
                let normalized = media
                    .pop_front()
                    .ok_or("stream media missing from Model Turn completion")?;
                if std::mem::discriminant(block) != std::mem::discriminant(&normalized) {
                    return Err("stream media differs from Model Turn completion".into());
                }
                *block = normalized;
                Ok(())
            })?;
        }
    }
    if !media.is_empty() {
        return Err("Model Turn completion media missing from stream".into());
    }
    Ok(())
}

fn visit_completion_media(
    blocks: &mut [ContentBlock],
    visit: &mut impl FnMut(&mut ContentBlock) -> Result<(), String>,
) -> Result<(), String> {
    use stravia_runtime_contract::protocol::ir::{DocumentSource, ToolResultContentKind};
    for block in blocks {
        match block {
            ContentBlock::Image { .. }
            | ContentBlock::Audio { .. }
            | ContentBlock::File { .. }
            | ContentBlock::Video { .. }
            | ContentBlock::Document {
                source: DocumentSource::Base64Pdf { .. } | DocumentSource::Url(_),
                ..
            } => visit(block)?,
            ContentBlock::Document {
                source: DocumentSource::Blocks { content },
                ..
            }
            | ContentBlock::SearchResult { content, .. } => visit_completion_media(content, visit)?,
            ContentBlock::ToolResult {
                content,
                content_kind: Some(ToolResultContentKind::ContentBlocks),
                ..
            }
            | ContentBlock::ServerToolResult {
                content,
                content_kind: Some(ToolResultContentKind::ContentBlocks),
                ..
            } => {
                let mut nested: Vec<ContentBlock> = serde_json::from_value(std::mem::take(content))
                    .map_err(|error| error.to_string())?;
                visit_completion_media(&mut nested, visit)?;
                *content = serde_json::to_value(nested).map_err(|error| error.to_string())?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone)]
struct GenerationChainCompletion {
    write: crate::generation_chain::GenerationChainWrite,
    provider_request: std::sync::Arc<AiRequest>,
    source: crate::generation_chain::GenerationSource,
    owns_response_identity: bool,
    response_continuation_available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    prior_publications: Vec<crate::plugin::VendorPublicationFence>,
    publication: Option<crate::model_turn::VendorPublication>,
}

#[derive(Clone)]
pub(super) struct CompletionContext {
    gateway: Gateway,
    actual_model: String,
    thinking_source: stravia_runtime_contract::thinking_provenance::ThinkingSource,
    logical_model: String,
    principal: Principal,
    generation_chain: Option<GenerationChainCompletion>,
    model_turn_id: String,
    observer: crate::interaction_observation::RunObserver,
}

impl CompletionContext {
    pub(super) fn from_model_turn(
        gateway: Gateway,
        generation: super::GenerationChainRun,
        ingress: stravia_runtime_contract::protocol::ids::ProtocolId,
        turn: &ModelTurn,
        observer: crate::interaction_observation::RunObserver,
    ) -> Self {
        let target = &turn.target;
        let owns_response_identity = ingress == OPEN_RESPONSES_2026_04_24;
        let logical_model = generation.write.as_ref().map_or_else(
            || generation.client_request.model.clone(),
            |write| write.request().model.clone(),
        );
        let prior_publications = generation.vendor_publications.clone();
        let generation_chain = generation.write.map(|write| GenerationChainCompletion {
            write,
            provider_request: std::sync::Arc::clone(&turn.provider_request),
            source: crate::generation_chain::GenerationSource::Target(target.thinking_source()),
            owns_response_identity,
            response_continuation_available: target.response_continuation_available.clone(),
            prior_publications: prior_publications.clone(),
            publication: target.publication.clone(),
        });
        Self {
            gateway,
            actual_model: target.actual_model.clone(),
            thinking_source: target.thinking_source(),
            logical_model,
            principal: generation.principal,
            generation_chain,
            model_turn_id: turn.model_turn_id.clone(),
            observer,
        }
    }

    pub(super) fn generation_chain_id(&self) -> Option<&str> {
        self.generation_chain
            .as_ref()
            .filter(|chain| chain.owns_response_identity)
            .map(|chain| chain.write.id())
    }

    pub(super) fn generation_chain_identity(&self) -> Option<(&str, &str)> {
        self.generation_chain_id()
            .map(|id| (id, self.logical_model.as_str()))
    }

    pub(super) fn principal(&self) -> &Principal {
        &self.principal
    }

    pub(super) fn gateway(&self) -> &Gateway {
        &self.gateway
    }

    pub(super) fn current_vendor_publication(
        &self,
    ) -> anyhow::Result<Option<crate::plugin::VendorPublicationFence>> {
        self.generation_chain
            .as_ref()
            .and_then(|chain| chain.publication.as_ref())
            .map(crate::model_turn::VendorPublication::current)
            .transpose()
    }

    pub(super) fn empty_response(&self) -> AiResponse {
        let model = if self.generation_chain.is_some() {
            &self.logical_model
        } else {
            &self.actual_model
        };
        AiResponse::new("", model)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientOutputCommit {
    Pending,
    Committed,
}

impl ClientOutputCommit {
    /// Client Output Commit is owned by the projection session: it flips when
    /// `report_delivery` confirms a `Sent` delivery, so the commit observed at
    /// any completion stage is the session's current value.
    pub(super) fn of(committed: bool) -> Self {
        if committed {
            Self::Committed
        } else {
            Self::Pending
        }
    }
}

pub(super) enum CompletionOutcome {
    PlatformOnly {
        continuation: Box<PlatformOnlyContinuation>,
        staged_delivery: ProjectedDeltaBatch,
    },
    Ready(Box<CompletionLease>),
    Failed(CompletionFailure),
}

pub(super) struct PlatformOnlyContinuation {
    projected_response: AiResponse,
    canonical_response: AiResponse,
    markers: Vec<PreparedPlatformMarker>,
    jobs: Vec<crate::PreparedMarkerExecution>,
    started_executions: Vec<crate::StartedMarkerDelivery>,
    commit: ClientOutputCommit,
}

impl PlatformOnlyContinuation {
    async fn record_and_emit_progress(
        &mut self,
        event: crate::hook::activity::PlatformToolProgressEvent,
        ops: &mut super::leg::LegOps<'_>,
        projection: &mut ClientProjectionSession,
        emit_live: bool,
        progress_disrupted: &mut bool,
    ) {
        if let Some(activity) = self
            .projected_response
            .items
            .iter_mut()
            .filter_map(AiItem::platform_tool_activity_mut)
            .find(|activity| activity.activity_id == event.activity_id)
        {
            activity.steps.push(
                stravia_runtime_contract::protocol::ir::PlatformToolActivityStep {
                    phase: event.phase.clone(),
                    message: event.message.clone(),
                },
            );
        }
        if emit_live && !*progress_disrupted {
            let batch = projection.project_platform_activity_progress(event);
            if !matches!(
                ops.emit_staged(projection, batch, true).await,
                super::leg::LegFlow::Open
            ) {
                *progress_disrupted = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish(
        mut self,
        context: &CompletionContext,
        ledger: &RunLedger,
        request: &mut AiRequest,
        marker_projection: &mut crate::history_marker::MarkerProjection,
        run: &mut crate::hook::InferenceRun,
        phase: &mut PhaseTracker,
        ops: &mut super::leg::LegOps<'_>,
        projection: &mut ClientProjectionSession,
        progress_rx: &mut Option<
            tokio::sync::mpsc::Receiver<crate::hook::activity::PlatformToolProgressEvent>,
        >,
        emit_live: bool,
    ) -> Result<(usize, Option<String>), CompletionFailure> {
        let mut executions = context.gateway.start_history_marker_executions(
            context.principal.clone(),
            std::mem::take(&mut self.jobs),
        );
        executions.extend(std::mem::take(&mut self.started_executions));

        let mut progress_disrupted = false;
        let mut completed_results = std::collections::HashMap::with_capacity(executions.len());
        for mut execution in executions {
            let marker_ref = execution.marker_reference().to_owned();
            let raw_result = loop {
                if let Some(rx) = progress_rx.as_mut() {
                    tokio::select! {
                        biased;
                        maybe_event = rx.recv() => {
                            if let Some(event) = maybe_event {
                                self.record_and_emit_progress(
                                    event,
                                    ops,
                                    projection,
                                    emit_live,
                                    &mut progress_disrupted,
                                )
                                .await;
                            } else {
                                *progress_rx = None;
                            }
                        }
                        res = execution.result() => {
                            break res.map_err(|error| CompletionFailure::hook(error, self.commit))?;
                        }
                    }
                } else {
                    break execution
                        .result()
                        .await
                        .map_err(|error| CompletionFailure::hook(error, self.commit))?;
                }
            };
            if let Some(completed) = run
                .complete_marker_delivery(execution, raw_result)
                .await
                .map_err(|error| CompletionFailure::hook(error, self.commit))?
            {
                completed_results.insert(marker_ref, completed);
            }
        }
        if let Some(rx) = progress_rx.as_mut() {
            while let Ok(event) = rx.try_recv() {
                self.record_and_emit_progress(
                    event,
                    ops,
                    projection,
                    emit_live,
                    &mut progress_disrupted,
                )
                .await;
            }
        }

        let terminal = wait_platform_markers(context, &self.markers)
            .await
            .map_err(|error| CompletionFailure::hook(error, self.commit))?;

        let hidden = projection.platform_tool_display()
            == stravia_runtime_contract::hook::PlatformToolDisplay::Off;
        for (prepared, segment) in self.markers.iter().zip(terminal.iter()) {
            let marker_hidden = hidden || prepared.is_always_hidden();
            let reference = prepared.marker.reference.as_str();
            let elapsed_ms = prepared.started_at.elapsed().as_millis() as u64;
            let (is_error, activity_result) = if let Some(result) = completed_results.get(reference)
            {
                (
                    result.is_error,
                    run.platform_activity_result(
                        &prepared.tool_id,
                        &prepared.raw_arguments,
                        result,
                    ),
                )
            } else if let HiddenHistorySegment::Platform {
                result: ContentBlock::ToolResult { is_error, .. },
                ..
            } = segment
            {
                (is_error.unwrap_or(false), None)
            } else {
                (false, None)
            };
            let status = if is_error {
                stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Failed
            } else {
                stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Completed
            };
            let mut updated_activity = None;
            if let Some(activity) = self
                .projected_response
                .items
                .iter_mut()
                .filter_map(AiItem::platform_tool_activity_mut)
                .find(|activity| activity.activity_id == reference)
            {
                activity.status = status;
                activity.result = activity_result;
                activity.elapsed_ms = Some(elapsed_ms);
                activity.hidden = marker_hidden;
                updated_activity = Some(activity.clone());
            }
            if let Some(activity) = updated_activity {
                let done_batch =
                    projection.project_platform_activity_done(&activity, marker_hidden);
                if progress_disrupted
                    || !matches!(
                        ops.emit_staged(projection, done_batch, emit_live).await,
                        super::leg::LegFlow::Open
                    )
                {
                    return Err(CompletionFailure::hook(
                        "failed to publish platform tool activity completion",
                        self.commit,
                    ));
                }
            }
        }

        ledger.record_hidden_round(&self.projected_response);
        let mut result_gap =
            append_restored_platform_round(request, &self.canonical_response, terminal);
        {
            let states = ledger
                .compaction_records
                .lock()
                .iter()
                .filter(|publication| {
                    publication.model_turn_id == context.model_turn_id
                        && matches!(
                            publication.mode,
                            crate::interaction_observation::CompactionMode::Inline
                        )
                })
                .map(|publication| publication.state.clone())
                .collect::<Vec<_>>();
            if let Some(start) =
                stravia_protocol_codec::codec::open_responses::inline_compaction_boundary(
                    &request.items,
                    &states,
                )
            {
                request.items.drain(..start);
                marker_projection.trim_prefix(start);
                result_gap = result_gap.saturating_sub(start);
                crate::router::clear_previous_response_id(request);
            }
        }
        run.next_round();
        phase
            .transition(Phase::HiddenRound)
            .map_err(|error| CompletionFailure::hook(error, self.commit))?;
        // 仅单个已持久化的成功调用可结束循环，不替其他并行调用决定最终答复。
        let direct_delivery = match self.markers.as_slice() {
            [only] => run.take_direct_delivery(&only.marker.reference),
            _ => None,
        };
        Ok((result_gap, direct_delivery))
    }
}

pub(super) struct CompletionLease {
    response: Box<AiResponse>,
    staged_delivery: ProjectedDeltaBatch,
    pending_generation_chain: Option<Box<super::PendingGenerationChainWrite>>,
    background_executions: Vec<crate::PreparedMarkerExecution>,
    started_executions: Vec<crate::StartedMarkerDelivery>,
    commit: ClientOutputCommit,
}

pub(super) struct PreparedDelivery {
    pub(super) response: AiResponse,
    pub(super) staged_delivery: ProjectedDeltaBatch,
    pub(super) pending_generation_chain: Option<super::PendingGenerationChainWrite>,
    pub(super) background_executions: Vec<crate::PreparedMarkerExecution>,
    pub(super) started_executions: Vec<crate::StartedMarkerDelivery>,
}

impl CompletionLease {
    pub(super) fn prepare(
        self,
        phase: &mut PhaseTracker,
    ) -> Result<PreparedDelivery, CompletionFailure> {
        phase
            .transition(Phase::AwaitingDelivery)
            .map_err(|error| CompletionFailure::hook(error, self.commit))?;
        Ok(PreparedDelivery {
            response: *self.response,
            staged_delivery: self.staged_delivery,
            pending_generation_chain: self.pending_generation_chain.map(|pending| *pending),
            background_executions: self.background_executions,
            started_executions: self.started_executions,
        })
    }
}

pub(super) enum CompletionFailure {
    Composition(crate::tool_composition::CompositionError),
    Control(Box<stravia_runtime_contract::hook::HookControl>),
    Hook(String),
    AfterCommit(String),
}

impl CompletionFailure {
    pub(super) fn hook(error: impl std::fmt::Display, commit: ClientOutputCommit) -> Self {
        let message = error.to_string();
        match commit {
            ClientOutputCommit::Pending => Self::Hook(message),
            ClientOutputCommit::Committed => Self::AfterCommit(message),
        }
    }

    fn control(
        control: stravia_runtime_contract::hook::HookControl,
        commit: ClientOutputCommit,
    ) -> Self {
        match commit {
            ClientOutputCommit::Pending => Self::Control(Box::new(control)),
            ClientOutputCommit::Committed => Self::AfterCommit(
                "completion Hook controlled output after Client Output Commit".into(),
            ),
        }
    }

    fn hook_outcome(
        outcome: stravia_runtime_contract::hook::ResponseHookOutcome,
        commit: ClientOutputCommit,
        stage: &str,
    ) -> Result<(), Self> {
        if commit == ClientOutputCommit::Committed && outcome.modified {
            return Err(Self::AfterCommit(format!(
                "{stage} Hook modified output after Client Output Commit"
            )));
        }
        match outcome.control {
            stravia_runtime_contract::hook::HookControl::Continue => Ok(()),
            control => Err(Self::control(control, commit)),
        }
    }
}

pub(super) struct CompletionInput<'a> {
    pub(super) request: &'a mut AiRequest,
    pub(super) run: &'a mut crate::hook::InferenceRun,
    pub(super) phase: &'a mut PhaseTracker,
    pub(super) response: AiResponse,
    pub(super) upstream_response_id: Option<String>,
    pub(super) early_platform_executions: Vec<EarlyPlatformExecution>,
    pub(super) progress_tx:
        Option<tokio::sync::mpsc::Sender<crate::hook::activity::PlatformToolProgressEvent>>,
    pub(super) projection: &'a mut ClientProjectionSession,
    pub(super) ledger: &'a RunLedger,
}

pub(super) struct PreparedPlatformMarker {
    call_id: stravia_runtime_contract::protocol::ir::ToolCallId,
    tool_id: stravia_runtime_contract::hook::ToolId,
    tool_name: String,
    raw_arguments: String,
    marker: HistoryMarker,
    activity: crate::hook::activity::ResolvedPlatformToolActivity,
    started_at: std::time::Instant,
    always_hidden: bool,
}

impl PreparedPlatformMarker {
    #[cfg(test)]
    pub(super) fn for_test(call_id: &str, tool_name: &str, marker: HistoryMarker) -> Self {
        Self {
            call_id: call_id.to_owned().into(),
            tool_id: stravia_runtime_contract::hook::ToolId::new(tool_name),
            tool_name: tool_name.to_owned(),
            raw_arguments: "{}".to_owned(),
            marker,
            activity: crate::hook::activity::ResolvedPlatformToolActivity {
                title: "Running a platform tool".to_owned(),
                kind: stravia_runtime_contract::protocol::ir::PlatformToolActivityKind::Generic,
                query: None,
                url: None,
            },
            started_at: std::time::Instant::now(),
            always_hidden: false,
        }
    }

    pub(super) fn is_always_hidden(&self) -> bool {
        self.always_hidden
    }

    pub(super) fn call_id(&self) -> &str {
        &self.call_id
    }

    pub(super) fn marker(&self) -> &HistoryMarker {
        &self.marker
    }

    pub(super) fn to_start_delta(&self) -> stravia_runtime_contract::protocol::ir::AiStreamDelta {
        stravia_runtime_contract::protocol::ir::AiStreamDelta::PlatformToolActivityStart {
            activity_id: self.marker.reference.clone(),
            tool_name: self.tool_name.clone(),
            title: self.activity.title.clone(),
            kind: self.activity.kind,
            query: self.activity.query.clone(),
            url: self.activity.url.clone(),
            history_marker: Some(crate::history_marker::render_history_marker(&self.marker)),
            output_index: None,
        }
    }

    pub(super) fn to_running_done_delta(
        &self,
        hidden: bool,
    ) -> stravia_runtime_contract::protocol::ir::AiStreamDelta {
        stravia_runtime_contract::protocol::ir::AiStreamDelta::PlatformToolActivityDone {
            activity_id: self.marker.reference.clone(),
            tool_name: Some(self.tool_name.clone()),
            title: Some(self.activity.title.clone()),
            kind: Some(self.activity.kind),
            status: stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running,
            result: None,
            elapsed_ms: self.started_at.elapsed().as_millis() as u64,
            history_marker: Some(crate::history_marker::render_history_marker(&self.marker)),
            hidden,
            output_index: None,
        }
    }

    pub(super) fn to_running_activity(
        &self,
        hidden: bool,
    ) -> stravia_runtime_contract::protocol::ir::PlatformToolActivity {
        stravia_runtime_contract::protocol::ir::PlatformToolActivity {
            activity_id: self.marker.reference.clone(),
            tool_name: self.tool_name.clone(),
            title: self.activity.title.clone(),
            kind: self.activity.kind,
            status: stravia_runtime_contract::protocol::ir::PlatformToolActivityStatus::Running,
            query: self.activity.query.clone(),
            url: self.activity.url.clone(),
            steps: Vec::new(),
            result: None,
            elapsed_ms: None,
            history_marker: Some(crate::history_marker::render_history_marker(&self.marker)),
            hidden,
        }
    }
}

pub(super) struct EarlyPlatformExecution {
    pub(super) marker: PreparedPlatformMarker,
    pub(super) execution: crate::StartedMarkerDelivery,
}

pub(super) async fn prepare_platform_markers(
    context: &CompletionContext,
    executions: Vec<DetachedPlatformExecution>,
    progress_tx: Option<
        tokio::sync::mpsc::Sender<crate::hook::activity::PlatformToolProgressEvent>,
    >,
) -> Result<
    (
        Vec<PreparedPlatformMarker>,
        Vec<crate::PreparedMarkerExecution>,
    ),
    HistoryMarkerError,
> {
    let vendor_publication = context
        .current_vendor_publication()
        .map_err(|error| HistoryMarkerError::Storage(error.to_string()))?;
    let _vendor_guard = match vendor_publication.as_ref() {
        Some(publication) => Some(
            publication
                .write_fence()
                .await
                .map_err(|error| HistoryMarkerError::Storage(error.to_string()))?,
        ),
        None => None,
    };
    let mut prepared = Vec::with_capacity(executions.len());
    let mut jobs = Vec::with_capacity(executions.len());
    for execution in executions {
        let call_id = execution.call().call.id.clone();
        let tool_id = execution.call().tool_id.clone();
        let tool_name = execution.call().call.name.clone();
        let raw_arguments = execution.call().call.arguments.clone();
        let activity = execution.describe_activity();
        let always_hidden = execution.is_always_hidden();
        let started_at = std::time::Instant::now();
        let (marker, execution) = context
            .gateway
            .prepare_marker_execution(
                &context.principal,
                execution,
                Some(context.observer.clone()),
                context.model_turn_id.clone(),
                progress_tx.clone(),
            )
            .await?;
        jobs.push(execution);
        prepared.push(PreparedPlatformMarker {
            call_id,
            tool_id,
            tool_name,
            raw_arguments,
            marker,
            activity,
            started_at,
            always_hidden,
        });
    }
    Ok((prepared, jobs))
}

async fn wait_platform_markers(
    context: &CompletionContext,
    markers: &[PreparedPlatformMarker],
) -> Result<Vec<HiddenHistorySegment>, HistoryMarkerError> {
    let mut terminal = Vec::with_capacity(markers.len());
    for prepared in markers {
        let resolved = context
            .gateway
            .history_markers
            .wait_terminal(&context.principal, &prepared.marker.reference)
            .await?
            .ok_or_else(|| {
                HistoryMarkerError::Storage(
                    "published Platform History Marker became unavailable".into(),
                )
            })?;
        let segment = resolved.segment.ok_or(HistoryMarkerError::InvalidPayload)?;
        if !matches!(segment, HiddenHistorySegment::Platform { .. }) {
            return Err(HistoryMarkerError::InvalidPayload);
        }
        terminal.push(segment);
    }
    Ok(terminal)
}

fn append_restored_platform_round(
    request: &mut AiRequest,
    response: &AiResponse,
    terminal: Vec<HiddenHistorySegment>,
) -> usize {
    let output_start = request.items.len();
    request.items.extend(response.items.iter().cloned());
    crate::model_turn::support::restore_response_history(
        &mut request.items,
        output_start,
        &stravia_runtime_contract::identifier::new_id(),
        response
            .vendor
            .ingress
            .get(stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META),
    );
    let result_gap = request.items.len();
    request.items.extend(terminal.into_iter().map(|segment| {
        let HiddenHistorySegment::Platform { result, .. } = segment else {
            unreachable!("terminal Platform markers contain Platform segments");
        };
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            content_kind,
            is_error,
            cache_control,
        } = result
        else {
            unreachable!("Platform segments contain ToolResult blocks");
        };
        AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::Tool,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: tool_use_id.clone(),
                content,
                content_kind,
                is_error,
                cache_control,
            }]),
            tool_calls: None,
            tool_call_id: Some(tool_use_id),
            meta: None,
        }
    }));
    crate::history_marker::mark_current_run_projected(&mut request.items[output_start..]);
    request
        .meta
        .vendor
        .ingress
        .remove("__anthropic_raw_messages");
    result_gap
}

/// 组合在终态前不能发布父 Marker；否则续请求会先等待自己即将交付的回执。
async fn drive_composites(
    context: &CompletionContext,
    run: &mut crate::hook::InferenceRun,
    response: &mut AiResponse,
    ledger: &RunLedger,
) -> Result<Vec<PreparedPlatformMarker>, crate::tool_composition::CompositionError> {
    let mut completed = Vec::new();
    let mut replaced = std::collections::HashSet::new();
    let mut native = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for call in run.classify_tool_calls(response).platform {
        if !run.is_composite(&call.tool_id) {
            continue;
        }
        if !seen.insert(call.call.id.clone()) {
            return Err(HistoryMarkerError::InvalidPayload.into());
        }
        if !native.is_empty() {
            // 下一父调用可能等待同一资源，先交付已形成的批次。只保留从未启动的意图。
            replaced.insert(call.call.id.clone());
            ledger.child_delivery.defer(call)?;
            continue;
        }
        let chain = context
            .generation_chain
            .as_ref()
            .ok_or(HistoryMarkerError::InvalidPayload)?;
        let admission = chain
            .write
            .composition_admission()
            .ok_or(HistoryMarkerError::InvalidPayload)?;
        let plan = run.child_plan(&chain.provider_request);
        let (mut driver, host, cancellation) = crate::tool_composition::Driver::new(
            &plan,
            call.tool_id.clone(),
            run.composite_loader(&call.call.name),
            admission,
            &context.gateway,
        );
        let call_id = call.call.id.clone();
        let execution = run
            .detached_platform_execution(call, cancellation.clone())
            .with_composition(host, cancellation);
        let (mut prepared, jobs) = prepare_platform_markers(context, vec![execution], None).await?;
        let mut started = context
            .gateway
            .start_history_marker_executions(context.principal.clone(), jobs);
        driver.attach(started.pop().expect("single composition"));
        let calls = driver
            .drive(
                &context.gateway,
                run,
                &plan,
                &context.observer,
                &ledger.child_delivery,
            )
            .await?;
        if calls.is_empty() {
            completed.append(&mut prepared);
        } else {
            replaced.insert(call_id);
            native.extend(calls);
        }
    }
    if !native.is_empty() {
        response.items.retain_mut(|item| {
            let mut changed = false;
            if let Some(calls) = &mut item.tool_calls {
                calls.retain(|call| {
                    let remove = replaced.contains(&call.id);
                    changed |= remove;
                    !remove
                });
                if calls.is_empty() { item.tool_calls = None; }
            }
            let empty = match &mut item.content {
                MessageContent::Text(text) => text.is_empty(),
                MessageContent::Blocks(blocks) => {
                    blocks.retain(|block| !matches!(block,ContentBlock::ToolUse{id,..} if replaced.contains(id)));
                    blocks.is_empty()
                }
            };
            !changed || !empty || item.tool_calls.is_some()
        });
        response
            .items
            .extend(native.into_iter().map(AiItem::function_call));
        response.stop_reason = Some("tool_calls".into());
    }
    Ok(completed)
}

pub(super) async fn complete_canonical_response(
    context: &CompletionContext,
    input: CompletionInput<'_>,
) -> CompletionOutcome {
    let CompletionInput {
        request,
        run,
        phase,
        mut response,
        upstream_response_id,
        early_platform_executions,
        progress_tx,
        projection,
        ledger,
    } = input;
    let commit = ClientOutputCommit::of(projection.client_output_committed());
    context.thinking_source.stamp_response(&mut response);
    fill_canonical_defaults(context, &mut response);
    let upstream_response = response.clone();

    if let Err(error) = phase.transition(Phase::Inspecting) {
        return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
    }
    match run
        .on_upstream_response_outcome(request, &mut response)
        .await
    {
        Ok(outcome) => {
            if let Err(failure) =
                CompletionFailure::hook_outcome(outcome, commit, "UpstreamResponse")
            {
                return CompletionOutcome::Failed(failure);
            }
        }
        Err(error) => {
            return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
        }
    }

    match run.on_client_output_outcome(&mut response).await {
        Ok(outcome) => {
            if let Err(failure) = CompletionFailure::hook_outcome(outcome, commit, "ClientOutput") {
                return CompletionOutcome::Failed(failure);
            }
        }
        Err(error) => {
            return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
        }
    }
    let observer = context.observer.clone();
    let mut composed = match Box::pin(drive_composites(context, run, &mut response, ledger)).await {
        Ok(composed) => composed,
        Err(error) => return CompletionOutcome::Failed(CompletionFailure::Composition(error)),
    };
    let classified = run.classify_tool_calls(&response);
    let has_platform_calls = !classified.platform.is_empty();
    let has_client_calls = !classified.client.is_empty();
    if has_platform_calls && !has_client_calls {
        run.record_tool_feedback_round(&classified.platform);
    }
    for call in &classified.client {
        observer.record(
            crate::interaction_observation::RunEvent::ClientToolHandoff {
                tool_id: call.id.to_string(),
                name: call.name.clone(),
                input: Some(
                    serde_json::from_str(&call.arguments)
                        .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone())),
                ),
            },
        );
    }
    if has_client_calls {
        ledger.terminal.mark_waiting_client();
    }
    let canonical_response = response.clone();
    let mut started_executions = Vec::new();
    let mut prepared_platform = Vec::new();
    let mut platform_jobs = Vec::new();
    if has_platform_calls {
        let early_call_ids = early_platform_executions
            .iter()
            .map(|execution| execution.marker.call_id().to_owned())
            .collect::<std::collections::HashSet<_>>();
        let executions = classified
            .platform
            .into_iter()
            .filter(|call| {
                !early_call_ids.contains(call.call.id.as_str()) && !run.is_composite(&call.tool_id)
            })
            .map(|call| {
                run.detached_platform_execution(
                    call,
                    stravia_runtime_contract::CancellationToken::new(),
                )
            })
            .collect();
        let (prepared, jobs) =
            match prepare_platform_markers(context, executions, progress_tx).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
                }
            };
        prepared_platform = early_platform_executions
            .into_iter()
            .map(|early| {
                started_executions.push(early.execution);
                early.marker
            })
            .chain(prepared)
            .collect::<Vec<_>>();
        prepared_platform.append(&mut composed);
        platform_jobs = jobs;
    }
    let platform = prepared_platform.iter().collect::<Vec<_>>();
    let staged_delivery = match projection.project_staged(&mut response, &platform).await {
        Ok(batch) => batch,
        Err(error) => {
            return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
        }
    };
    if has_platform_calls && !has_client_calls {
        return CompletionOutcome::PlatformOnly {
            continuation: Box::new(PlatformOnlyContinuation {
                projected_response: response,
                canonical_response,
                markers: prepared_platform,
                jobs: platform_jobs,
                started_executions,
                commit,
            }),
            staged_delivery,
        };
    }
    let background_executions = platform_jobs;
    ledger.apply_hidden_rounds(&mut response);
    stamp_canonical_item_metadata(context, &mut response);
    if let Err(error) = phase.transition(Phase::SemanticComplete) {
        return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
    }

    let mut generation_chain = context.generation_chain.clone();
    if let Some(chain) = generation_chain.as_mut() {
        chain
            .write
            .observe_provider_response(&chain.provider_request, &canonical_response);
        chain
            .write
            .record_inline_publications(&ledger.compaction_records.lock());
    }
    let reusable_upstream_id = generation_chain
        .as_ref()
        .is_some_and(|chain| {
            upstream_response_is_available(
                chain.write.request(),
                &upstream_response,
                &chain.response_continuation_available,
            ) && crate::generation_chain::generation_node_is_completed(&response)
                && response_preserves_upstream(&upstream_response, &canonical_response)
        })
        .then_some(upstream_response_id)
        .flatten();

    let pending_generation_chain = if let Some(mut chain) = generation_chain.take() {
        let mut vendor_publications = chain.prior_publications;
        if let Some(publication) = chain.publication {
            let publication = match publication.current() {
                Ok(publication) => publication,
                Err(error) => {
                    return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
                }
            };
            if let Err(error) = publication.ensure_current() {
                return CompletionOutcome::Failed(CompletionFailure::hook(error, commit));
            }
            vendor_publications.push(publication);
        }
        chain
            .write
            .stage(&mut response, &chain.source, reusable_upstream_id)
            .then_some(super::PendingGenerationChainWrite {
                write: chain.write,
                vendor_publications,
            })
    } else {
        None
    };
    CompletionOutcome::Ready(Box::new(CompletionLease {
        response: Box::new(response),
        staged_delivery,
        commit,
        pending_generation_chain: pending_generation_chain.map(Box::new),
        background_executions,
        started_executions,
    }))
}

fn upstream_response_is_available(
    request: &AiRequest,
    response: &AiResponse,
    response_continuation_available: &std::sync::atomic::AtomicBool,
) -> bool {
    // 请求允许存储并不证明 Provider 实际存储；未存储响应只能复用仍可用的 socket。
    (crate::generation_chain::request_preserves_upstream_response(request)
        && response
            .vendor
            .egress
            .get(OPEN_RESPONSES_PROVIDER_STORE_META)
            .and_then(serde_json::Value::as_bool)
            != Some(false))
        || response_continuation_available.load(std::sync::atomic::Ordering::Acquire)
}

fn response_preserves_upstream(original: &AiResponse, candidate: &AiResponse) -> bool {
    original.items.len() == candidate.items.len()
        && original
            .items
            .iter()
            .zip(&candidate.items)
            .all(|(left, right)| {
                stravia_runtime_contract::protocol::ir::canonical::item_equal(left, right)
            })
}

fn fill_canonical_defaults(context: &CompletionContext, response: &mut AiResponse) {
    if response.id.is_empty() {
        response.id = stravia_runtime_contract::identifier::new_id();
    }
    if response.model.is_empty() {
        response.model.clone_from(&context.actual_model);
    }
    if response.stop_reason.is_none() {
        response.stop_reason = Some("stop".into());
    }
    if let Some(response_id) = context.generation_chain_id() {
        response.id = response_id.to_owned();
        response.model.clone_from(&context.logical_model);
    }
    stamp_canonical_item_metadata(context, response);
}

fn stamp_canonical_item_metadata(context: &CompletionContext, response: &mut AiResponse) {
    let Some(response_id) = context.generation_chain_id() else {
        return;
    };
    stamp_canonical_item_metadata_with_id(response_id, response);
}

fn stamp_canonical_item_metadata_with_id(response_id: &str, response: &mut AiResponse) {
    let terminal_item_status = response_item_default_status(response);
    for (index, item) in response.items.iter_mut().enumerate() {
        if stravia_protocol_codec::ir_semantics::item_kind(item)
            .semantics()
            .native_output
        {
            continue;
        }
        if item.platform_tool_activity_ref().is_some() {
            item.set_graph_metadata(
                Some(
                    stravia_protocol_codec::codec::open_responses::formatter::gateway_item_id(
                        "rs",
                        response_id,
                        index,
                    ),
                ),
                Some(terminal_item_status),
                AiItemProvenance::Platform,
                AiItemAudience::Client,
            );
            continue;
        }
        let prefix = if item.thinking_ref().is_some()
            || item.reasoning_ref().is_some()
            || item.redacted_thinking_ref().is_some()
        {
            "rs"
        } else if item.function_call_ref().is_some() {
            "fc"
        } else if item.function_call_output_ref().is_some() {
            "fco"
        } else if item.unknown_ref().is_some() {
            "item"
        } else {
            "msg"
        };
        item.set_graph_metadata(
            Some(
                stravia_protocol_codec::codec::open_responses::formatter::gateway_item_id(
                    prefix,
                    response_id,
                    index,
                ),
            ),
            item.status().or(Some(terminal_item_status)),
            if item
                .unknown_ref()
                .and_then(|raw| raw.get("type"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|item_type| item_type.starts_with("stravia:"))
            {
                AiItemProvenance::Platform
            } else {
                AiItemProvenance::Provider
            },
            AiItemAudience::Client,
        );
    }
}

fn response_item_default_status(response: &AiResponse) -> AiItemStatus {
    response
        .vendor
        .egress
        .get("__open_responses_terminal")
        .and_then(serde_json::Value::as_object)
        .and_then(|terminal| terminal.get("status"))
        .and_then(serde_json::Value::as_str)
        .and_then(|status| match status {
            "incomplete" => Some(AiItemStatus::Incomplete),
            "failed" => Some(AiItemStatus::Failed),
            "completed" => Some(AiItemStatus::Completed),
            _ => None,
        })
        .unwrap_or(AiItemStatus::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn platform_hidden_rounds_persist_once_and_restore_once() {
        use crate::history_marker::{
            HistoryMarkerStore, PlatformExecutionState, PlatformMarkerInput,
        };
        use std::sync::Arc;
        use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

        let ttl = std::time::Duration::from_secs(60);
        let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
        let markers = Arc::new(crate::history_marker::SqlHistoryMarkerStore::sqlite(pool));
        let backend = Arc::new(crate::turn_chain::test_store().await);
        let chain = crate::generation_chain::GenerationChain::from_turn_chain(
            backend.clone(),
            None,
            crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .with_history_markers(markers.clone());
        let owner = stravia_runtime_contract::Principal::new("hidden-write-owner");
        let mut input = AiRequest::new(
            "model",
            vec![AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::User,
                content: MessageContent::Text(Arc::new("question".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        input.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        let mut write = chain.begin(owner.clone(), input.clone()).await.unwrap();
        let mut model = input;
        let mut output = AiResponse::new("final", "model");
        for index in 0..3 {
            let call = ToolCall {
                id: format!("hidden-{index}").into(),
                name: "search".into(),
                arguments: "{}".into(),
                format: Default::default(),
            };
            let segment = HiddenHistorySegment::Platform {
                call: call.clone(),
                result: ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    content: serde_json::json!({"answer": index}),
                    content_kind: None,
                    is_error: Some(false),
                    cache_control: None,
                },
            };
            let marker = markers
                .create_platform(
                    &owner,
                    PlatformMarkerInput {
                        tool_id: "search".into(),
                        call: call.clone(),
                        activity: "Searching".into(),
                        execution_limit: ttl,
                    },
                )
                .await
                .unwrap();
            markers
                .claim_execution(&owner, &marker.reference, "worker", ttl)
                .await
                .unwrap();
            markers
                .finish_execution(
                    &owner,
                    &marker.reference,
                    "worker",
                    PlatformExecutionState::Completed,
                    segment.clone(),
                )
                .await
                .unwrap();
            markers
                .publish(&owner, std::slice::from_ref(&marker.reference))
                .await
                .unwrap();

            let mut canonical = AiResponse::new(format!("round-{index}"), "model");
            canonical.items = vec![
                AiItem::thinking(format!("thinking-{index}"), None),
                AiItem::output_text(format!("visible-{index}")),
                AiItem::function_call(call),
            ];
            output.items.extend(canonical.items[..2].iter().cloned());
            output.items.push(AiItem::thinking(
                crate::history_marker::render_history_marker(&marker),
                None,
            ));
            append_restored_platform_round(&mut model, &canonical, vec![segment]);
            let snapshot = Arc::new(model.clone());
            let client_view =
                crate::history_marker::client_shaped_request(snapshot.clone(), write.request());
            write.observe_effective(client_view);
            assert_eq!(
                snapshot
                    .items
                    .iter()
                    .flat_map(|item| item.tool_calls.iter().flatten())
                    .count(),
                index + 1
            );
            assert_eq!(
                write.request().items.len(),
                1,
                "new output belongs only to output"
            );
        }
        output.items.push(AiItem::function_call(ToolCall {
            id: "public-call".into(),
            name: "client-tool".into(),
            arguments: "{}".into(),
            format: Default::default(),
        }));
        let id = write.id().to_owned();
        let source = crate::generation_chain::GenerationSource::Target(
            stravia_runtime_contract::thinking_provenance::ThinkingSource {
                namespace: "provider:model".into(),
                protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
                actual_model: "model".into(),
                target_id: "provider:model".into(),
                authority: None,
                issued: Vec::new(),
            },
        );
        assert!(write.stage(&mut output, &source, None));
        write.persist().await.unwrap();

        // A fresh cache forces the persisted delta/materialization path.
        let cold = crate::generation_chain::GenerationChain::from_turn_chain(
            backend,
            None,
            crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .with_history_markers(markers.clone());
        let mut next = AiRequest::new(
            "model",
            vec![AiItem::function_call_output(
                "public-call",
                serde_json::json!("client result"),
            )],
        );
        next.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        crate::router::stamp_previous_response_id(&mut next, &id);
        let replay = cold.begin(owner.clone(), next).await.unwrap();
        assert_eq!(
            crate::history_marker::history_marker_references(&replay.request().items).len(),
            3
        );
        assert_eq!(
            replay
                .request()
                .items
                .iter()
                .flat_map(|item| item.tool_calls.iter().flatten())
                .count(),
            1
        );
        let mut restored = replay.request().clone();
        crate::history_marker::resolve_request_markers(markers.as_ref(), &owner, &mut restored)
            .await
            .unwrap();
        for index in 0..3 {
            let id = format!("hidden-{index}");
            assert_eq!(
                restored
                    .items
                    .iter()
                    .flat_map(|item| item.tool_calls.iter().flatten())
                    .filter(|call| call.id == id)
                    .count(),
                1
            );
            assert_eq!(
                restored
                    .items
                    .iter()
                    .filter(|item| item.tool_call_id.as_deref() == Some(id.as_str()))
                    .count(),
                1
            );
            assert_eq!(
                restored
                    .items
                    .iter()
                    .filter(
                        |item| item.output_text_ref() == Some(format!("visible-{index}").as_str())
                    )
                    .count(),
                1
            );
            assert_eq!(
                restored
                    .items
                    .iter()
                    .filter(|item| item.thinking_ref()
                        == Some((format!("thinking-{index}").as_str(), None)))
                    .count(),
                1
            );
        }
        assert_eq!(
            restored
                .items
                .iter()
                .flat_map(|item| item.tool_calls.iter().flatten())
                .filter(|call| call.id == "public-call")
                .count(),
            1
        );
        assert_eq!(
            restored
                .items
                .iter()
                .filter(|item| item.tool_call_id.as_deref() == Some("public-call"))
                .count(),
            1
        );
    }

    #[test]
    fn platform_followup_keeps_explicit_reasoning_field_without_fake_thinking() {
        use stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1;
        use stravia_protocol_codec::transform::ProtocolAdapter;
        use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

        for value in [serde_json::json!(""), serde_json::Value::Null] {
            let mut response = AiResponse::new("response", "model");
            response.push_output_text("answer");
            response
                .vendor
                .ingress
                .insert(CHAT_REASONING_FIELD_META.into(), value.clone());
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            assert_eq!(request.items.len(), 1);
            assert_eq!(
                request.items[0]
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("reasoning_content")),
                Some(&value)
            );
            assert!(request.items[0].thinking_ref().is_none());
            assert!(
                !request
                    .meta
                    .vendor
                    .ingress
                    .contains_key(CHAT_REASONING_FIELD_META)
            );

            response.items.push(AiItem::function_call(
                stravia_runtime_contract::protocol::ir::ToolCall {
                    id: "call_echo".into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                    format: Default::default(),
                },
            ));
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            request.items.push(AiItem {
                role: stravia_runtime_contract::protocol::ir::Role::Tool,
                content: MessageContent::Text(std::sync::Arc::new("READY".into())),
                tool_calls: None,
                tool_call_id: Some("call_echo".into()),
                meta: None,
            });
            let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
            let assistants = wire["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "assistant")
                .collect::<Vec<_>>();
            assert!(
                assistants
                    .iter()
                    .any(|message| message["content"] == "answer")
            );
            assert!(
                assistants
                    .iter()
                    .any(|message| message["tool_calls"][0]["id"] == "call_echo")
            );
            assert!(
                assistants
                    .iter()
                    .all(|message| message.get("reasoning_content") == Some(&value))
            );
            response.items.pop().unwrap();

            response.items.insert(0, AiItem::thinking("real", None));
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            assert!(request.items.iter().all(|item| {
                item.meta
                    .as_ref()
                    .and_then(|meta| meta.get("reasoning_content"))
                    .is_none()
            }));
            assert_eq!(
                request.items[0].thinking_ref().map(|(text, _)| text),
                Some("real")
            );

            response.items.remove(0);
            response
                .items
                .insert(0, AiItem::thinking("", Some("opaque".into())));
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
            assert_eq!(wire["messages"][0]["content"], "answer");
            assert_eq!(wire["messages"][0].get("reasoning_content"), Some(&value));
            response.items.remove(0);
            response.items[0].meta = Some(
                stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                    serde_json::json!({"reasoning_content": "existing"}),
                ),
            );
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            assert_eq!(
                request.items[0]
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("reasoning_content")),
                Some(&serde_json::json!("existing"))
            );

            response.items.clear();
            let mut request = AiRequest::new("model", Vec::new());
            append_restored_platform_round(&mut request, &response, Vec::new());
            assert_eq!(request.items.len(), 1);
            assert_eq!(
                request.items[0]
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("reasoning_content")),
                Some(&value)
            );
            assert!(request.items[0].thinking_ref().is_none());
            let (wire, _) = OpenAIChatCompletionsV1.encode_request(request).unwrap();
            assert_eq!(wire["messages"][0].get("reasoning_content"), Some(&value));
        }
        let mut request = AiRequest::new("model", Vec::new());
        append_restored_platform_round(
            &mut request,
            &AiResponse::new("missing", "model"),
            Vec::new(),
        );
        assert!(request.items.is_empty());
    }

    #[test]
    fn generation_chain_keeps_agent_message_graph_identity() {
        let wire = serde_json::json!({"type":"agent_message","id":"amsg_fixture","content":[{"type":"input_text","text":"hello"}]});
        let mut response = AiResponse::new("response", "model");
        response.items =
            stravia_protocol_codec::codec::open_responses::parser::decode_compaction_window(&[
                wire,
            ])
            .unwrap();
        stamp_canonical_item_metadata_with_id("resp_fixture", &mut response);
        assert_eq!(response.items[0].id_ref(), Some("amsg_fixture"));
    }

    #[test]
    fn incomplete_response_defaults_items_to_incomplete() {
        let mut response = AiResponse::new("response", "model");
        response.vendor.egress.insert(
            "__open_responses_terminal".into(),
            serde_json::json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}
            }),
        );

        assert_eq!(
            response_item_default_status(&response),
            AiItemStatus::Incomplete
        );
    }

    #[test]
    fn ephemeral_response_reuse_requires_confirmed_reusable_websocket() {
        let mut request = AiRequest::new("model", Vec::new());
        request.meta.source_protocol =
            Some(stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24);
        request.parameters.store = Some(false);
        let unavailable = std::sync::atomic::AtomicBool::new(false);
        let available = std::sync::atomic::AtomicBool::new(true);
        let response = AiResponse::new("response", "model");

        assert!(!upstream_response_is_available(
            &request,
            &response,
            &unavailable
        ));
        assert!(upstream_response_is_available(
            &request, &response, &available
        ));
    }

    #[test]
    fn upstream_storage_controls_http_continuation_without_changing_local_store() {
        use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
        use stravia_protocol_codec::transform::ProtocolTransform;

        let pair = ProtocolTransform::global()
            .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
            .unwrap();
        for stored in [false, true] {
            for streaming in [false, true] {
                let mut wire = pair
                    .encode_response(&AiResponse::new("upstream", "model"))
                    .unwrap();
                wire["store"] = stored.into();
                let (response, public) = if streaming {
                    let (mut decoder, mut encoder) = pair.stream().unwrap().into_parts();
                    let mut created = wire.clone();
                    created["status"] = "in_progress".into();
                    let mut accumulator = StreamResponseAccumulator::default();
                    let mut events = Vec::new();
                    for (sequence, (event, resource)) in
                        [("response.created", created), ("response.completed", wire)]
                            .into_iter()
                            .enumerate()
                    {
                        let payload = serde_json::json!({
                            "type": event, "sequence_number": sequence, "response": resource,
                        });
                        let deltas = decoder
                            .decode_chunk(format!("event: {event}\ndata: {payload}\n\n").as_bytes())
                            .unwrap();
                        accumulator.apply_all(&deltas);
                        events.extend(encoder.encode_deltas(&deltas).unwrap());
                    }
                    let terminal = events
                        .iter()
                        .find(|event| event.event.as_deref() == Some("response.completed"))
                        .unwrap();
                    let public: serde_json::Value = serde_json::from_str(&terminal.data).unwrap();
                    (accumulator.into_ai_response(), public["response"].clone())
                } else {
                    let response = pair.decode_response(wire).unwrap();
                    let public = pair.encode_response(&response).unwrap();
                    (response, public)
                };
                // 公开 store 只反映请求意图（省略为 false），不回显上游实际存储事实。
                assert_eq!(public["store"], false);
                assert!(
                    public
                        .as_object()
                        .unwrap()
                        .keys()
                        .all(|key| !key.starts_with("__"))
                );
                for requested in [None, Some(false), Some(true)] {
                    let mut request = AiRequest::new("model", Vec::new());
                    request.parameters.store = requested;
                    let unavailable = std::sync::atomic::AtomicBool::new(false);
                    let available = std::sync::atomic::AtomicBool::new(true);
                    assert_eq!(
                        upstream_response_is_available(&request, &response, &unavailable),
                        requested.unwrap_or(false) && stored,
                        "stored={stored}, requested={requested:?}, streaming={streaming}",
                    );
                    assert!(upstream_response_is_available(
                        &request, &response, &available
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn hidden_platform_round_stream_replay_discovers_parent_instead_of_splitting_chain() {
        use super::super::ledger::retain_hidden_round_item;
        use super::super::projection::{ClientProjectionSession, ProjectionDelivery};
        use crate::history_marker::{
            HistoryMarkerStore, PlatformExecutionState, PlatformMarkerInput,
        };
        use std::sync::Arc;
        use stravia_protocol_codec::{
            codec::open_responses::{decoder::ResponsesDecoder, stream::ResponsesStreamFormatter},
            transform::ThinkingCarrierFacts,
        };
        use stravia_runtime_contract::protocol::ids::{
            GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, OPEN_RESPONSES_2026_04_24,
        };
        use stravia_runtime_contract::protocol::ir::{
            AiItem, AiStreamDelta, ContentBlock, MessageContent, Role, ToolCall,
        };

        let ttl = std::time::Duration::from_secs(60);
        let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
        let markers = Arc::new(crate::history_marker::SqlHistoryMarkerStore::sqlite(pool));
        let backend = Arc::new(crate::turn_chain::test_store().await);
        let chain = crate::generation_chain::GenerationChain::from_turn_chain(
            backend,
            None,
            crate::runtime_cache::RuntimeCache::tinyufo(16 * 1024 * 1024),
            crate::history_retention::HistoryRetention::for_tests(),
        )
        .with_history_markers(markers.clone());
        let owner = stravia_runtime_contract::Principal::new("chain-split-owner");

        let mut turn1_input = AiRequest::new(
            "model",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Text(Arc::new("Draw a portrait.".into())),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        );
        turn1_input.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        let mut turn1 = chain.begin(owner.clone(), turn1_input).await.unwrap();
        let turn1_id = turn1.id().to_owned();

        let source = stravia_runtime_contract::thinking_provenance::ThinkingSource {
            namespace: "gemini:model".into(),
            protocol: Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into()),
            actual_model: "gemini-4".into(),
            target_id: "gemini:model".into(),
            authority: None,
            issued: Vec::new(),
        };
        let mut projection =
            ClientProjectionSession::new(markers.clone(), owner.clone(), OPEN_RESPONSES_2026_04_24);
        let mut formatter = ResponsesStreamFormatter::new();
        let mut events = formatter.format_deltas(&[AiStreamDelta::MessageStart {
            id: turn1_id.clone(),
            model: "model".into(),
        }]);

        // Round 1: visible thinking (index 0), trailing signature-only thinking (index 1),
        // and hidden StraviaGenerate tool call (index 2).
        projection.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            vec!["StraviaGenerate".into()],
            Some(source.clone()),
        );
        let call = ToolCall {
            id: "call_gen_1".into(),
            name: "StraviaGenerate".into(),
            arguments: r#"{"type":"image","input":{"prompt":"portrait"}}"#.into(),
            format: Default::default(),
        };
        let platform_marker = markers
            .create_platform(
                &owner,
                PlatformMarkerInput {
                    tool_id: "media-generation".into(),
                    call: call.clone(),
                    activity: "Generating media".into(),
                    execution_limit: ttl,
                },
            )
            .await
            .unwrap();
        markers
            .claim_execution(&owner, &platform_marker.reference, "worker", ttl)
            .await
            .unwrap();
        markers
            .finish_execution(
                &owner,
                &platform_marker.reference,
                "worker",
                PlatformExecutionState::Completed,
                HiddenHistorySegment::Platform {
                    call: call.clone(),
                    result: ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        content: serde_json::json!({"path": "stravia://artifacts/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
                        content_kind: None,
                        is_error: Some(false),
                        cache_control: None,
                    },
                },
            )
            .await
            .unwrap();

        for batch in projection
            .project_live_deltas(
                vec![
                    AiStreamDelta::ThinkingDelta("plan portrait".into()),
                    AiStreamDelta::ThinkingSignature("sig-r1-0".into()),
                    AiStreamDelta::ToolCallStart {
                        index: 2,
                        id: call.id.to_string(),
                        name: call.name.clone(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallComplete {
                        index: 2,
                        tool_call: call.clone(),
                    },
                ],
                true,
            )
            .await
            .unwrap()
        {
            events.extend(formatter.format_deltas(batch.deltas()));
            projection
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        let mut round1_response = AiResponse::new("r1", "model");
        round1_response.items = vec![
            AiItem::thinking("plan portrait", Some("sig-r1-0".into())),
            AiItem::redacted_thinking("sig-r1-1"),
            AiItem::function_call(call.clone()),
        ];
        stamp_canonical_item_metadata_with_id(&turn1_id, &mut round1_response);
        let prepared_platform =
            PreparedPlatformMarker::for_test("call_gen_1", "StraviaGenerate", platform_marker);
        let staged1 = projection
            .project_staged(&mut round1_response, &[&prepared_platform])
            .await
            .unwrap();
        events.extend(formatter.format_deltas(staged1.deltas()));
        projection
            .report_delivery(staged1, ProjectionDelivery::Sent)
            .await
            .unwrap();
        let hidden_items: Vec<AiItem> = round1_response
            .items
            .iter()
            .filter(|item| retain_hidden_round_item(item))
            .cloned()
            .collect();

        // Round 2: assistant text (index 0) and trailing signature-only thinking at local index 1
        // (same per-turn index as Round 1's sealed reasoning item).
        projection.begin_model_leg(
            ThinkingCarrierFacts {
                indexed: false,
                may_be_protected: true,
                stream_unprotected_summaries: false,
            },
            vec!["StraviaGenerate".into()],
            Some(source.clone()),
        );
        for batch in projection
            .project_live_deltas(
                vec![AiStreamDelta::TextDelta("Here is your portrait.".into())],
                true,
            )
            .await
            .unwrap()
        {
            events.extend(formatter.format_deltas(batch.deltas()));
            projection
                .report_delivery(batch, ProjectionDelivery::Sent)
                .await
                .unwrap();
        }
        let mut round2_response = AiResponse::new("r2", "model");
        round2_response.items = vec![
            AiItem::output_text("Here is your portrait."),
            AiItem::redacted_thinking("sig-r2-1"),
        ];
        stamp_canonical_item_metadata_with_id(&turn1_id, &mut round2_response);
        let staged2 = projection
            .project_staged(&mut round2_response, &[])
            .await
            .unwrap();
        events.extend(formatter.format_deltas(staged2.deltas()));
        projection
            .report_delivery(staged2, ProjectionDelivery::Sent)
            .await
            .unwrap();
        events.extend(formatter.format_deltas(&[AiStreamDelta::Done {
            stop_reason: "stop".into(),
        }]));

        round2_response.items.splice(0..0, hidden_items);
        stamp_canonical_item_metadata_with_id(&turn1_id, &mut round2_response);
        let item_ids: Vec<&str> = round2_response
            .items
            .iter()
            .filter_map(AiItem::id_ref)
            .collect();
        assert_eq!(
            item_ids,
            vec![
                format!("rs_{turn1_id}_0"),
                format!("rs_{turn1_id}_1"),
                format!("rs_{turn1_id}_2"),
                format!("msg_{turn1_id}_3"),
                format!("rs_{turn1_id}_4"),
            ],
            "re-stamped final output must have monotonic, type-accurate, unique item IDs"
        );

        let chain_source = crate::generation_chain::GenerationSource::Target(source);
        assert!(turn1.stage(&mut round2_response, &chain_source, None));
        turn1.persist().await.unwrap();

        // Extract the exact SSE response.completed output and replay it statelessly as Turn 2.
        let completed = events
            .iter()
            .find(|event| event.event.as_deref() == Some("response.completed"))
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
            .expect("response.completed SSE event");
        let sse_output = completed["response"]["output"]
            .as_array()
            .expect("SSE output array");
        assert_eq!(sse_output.len(), 5, "{sse_output:?}");

        let mut next_input = vec![serde_json::json!({
            "type": "message",
            "role": "user",
            "content": "Draw a portrait."
        })];
        next_input.extend(sse_output.iter().cloned());
        next_input.push(serde_json::json!({
            "type": "message",
            "role": "user",
            "content": "Make it modern."
        }));
        let mut turn2_request = ResponsesDecoder
            .decode_request(serde_json::json!({
                "model": "model",
                "input": next_input
            }))
            .unwrap();
        turn2_request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);

        let turn2 = chain.begin(owner, turn2_request).await.unwrap();
        assert_eq!(
            turn2.parent_id(),
            Some(turn1_id.as_str()),
            "stateless SSE replay after a hidden platform round must link to Turn 1 rather than splitting into a new root"
        );
        assert_eq!(turn2.root_id(), turn1_id);
    }
}
