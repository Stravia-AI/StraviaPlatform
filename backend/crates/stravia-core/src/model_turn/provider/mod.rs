use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::Instant;

use parking_lot::Mutex;

use crate::interaction_observation::{
    ConfirmedUsage, FailureDiagnostic, RunEvent, RunObserver, canonical_item_block_id,
};
use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiResponse, AiStreamDelta, ContentBlock, MessageContent,
};

#[derive(Default)]
struct ObservedThinkingItems {
    accumulator: StreamResponseAccumulator,
    emitted: std::collections::HashSet<usize>,
    emitted_ids: std::collections::HashSet<String>,
}

impl ObservedThinkingItems {
    fn record(
        &mut self,
        observation: &AttemptObservation,
        index: usize,
        item: &AiItem,
        complete: bool,
    ) {
        let MessageContent::Blocks(blocks) = &item.content else {
            return;
        };
        // 纯签名／密文载体没有诊断正文，复制和剥离前即跳过；权威历史仍保留它。
        if self.emitted.contains(&index)
            || item
                .id_ref()
                .is_some_and(|id| self.emitted_ids.contains(id))
            || !blocks.iter().any(|block| match block {
                ContentBlock::Thinking { thinking, .. } => !thinking.is_empty(),
                ContentBlock::Reasoning {
                    summary, content, ..
                } => summary.iter().chain(content).any(|text| !text.is_empty()),
                _ => false,
            })
        {
            return;
        }
        let mut diagnostic_item = item.clone();
        if let MessageContent::Blocks(blocks) = &mut diagnostic_item.content {
            blocks.retain(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking { .. } | ContentBlock::Reasoning { .. }
                )
            });
            for block in blocks {
                match block {
                    ContentBlock::Thinking { signature, .. } => *signature = None,
                    ContentBlock::Reasoning {
                        encrypted_content, ..
                    } => *encrypted_content = None,
                    _ => {}
                }
            }
        }
        let MessageContent::Blocks(blocks) = &diagnostic_item.content else {
            return;
        };
        self.emitted.insert(index);
        if let Some(id) = item.id_ref() {
            self.emitted_ids.insert(id.to_owned());
        }
        let text = blocks
            .iter()
            .flat_map(|block| match block {
                ContentBlock::Thinking { thinking, .. } => vec![thinking.as_str()],
                ContentBlock::Reasoning {
                    summary, content, ..
                } => summary
                    .iter()
                    .chain(content.iter())
                    .map(String::as_str)
                    .collect(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let parts = blocks
            .iter()
            .map(|block| {
                serde_json::to_value(block).expect("canonical thinking part serialization")
            })
            .collect();
        let mut diagnostic_item =
            serde_json::to_value(&diagnostic_item).expect("canonical thinking item serialization");
        retain_diagnostic_metadata(&mut diagnostic_item);
        if let Some(observer) = &observation.observer {
            observer.record(RunEvent::ModelThinking {
                model_turn_id: observation.model_turn_id.clone(),
                attempt_id: observation.id.clone(),
                text,
                parts,
                block_id: canonical_item_block_id(&observation.id, index),
                item: diagnostic_item,
                complete,
            });
        }
    }
}

fn retain_diagnostic_metadata(item: &mut serde_json::Value) {
    if let Some(meta) = item.get_mut("meta") {
        if let Some(fields) = meta.as_object_mut() {
            // Only typed canonical graph metadata belongs in diagnostic rows;
            // extension bags can contain lossless protected wire snapshots.
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "id" | "__open_responses_item_reference" | "status" | "provenance" | "audience"
                )
            });
        } else {
            *meta = serde_json::Value::Null;
        }
    }
}

/// Frozen facts used to price one Target attempt. Everything is captured when
/// the attempt starts; later price, billing, or exchange-rate changes never
/// rewrite it.
pub(crate) struct AttemptCostContext {
    pub(crate) pricing: Option<Arc<crate::provider_models::ModelCost>>,
    pub(crate) worker_cost: Option<crate::pricing::WorkerCostConfig>,
    pub(crate) cost_basis: crate::pricing::CostBasis,
    pub(crate) billing: Option<crate::pricing::BillingConfig>,
    /// 只向已准入的工具或 Key 请求计费；管理内部操作不计费。
    pub(crate) billable: bool,
    pub(crate) currency: Option<Arc<crate::pricing::CustomCurrency>>,
    pub(crate) route_purpose: Option<crate::db::models::RoutePurpose>,
}

impl Default for AttemptCostContext {
    fn default() -> Self {
        Self {
            pricing: None,
            worker_cost: None,
            cost_basis: crate::pricing::CostBasis::Usage,
            billing: None,
            billable: false,
            currency: None,
            route_purpose: None,
        }
    }
}

/// Observation state for one logical Vendor attempt, including safe continuation recovery.
///
/// Wire capture belongs to the controlled host transport. Model Turn observes
/// only canonical content, timing, terminal status, and confirmed usage.
pub(crate) struct AttemptObservation {
    observer: Option<RunObserver>,
    pub(crate) id: String,
    model_turn_id: String,
    started_at: Instant,
    /// Wall clock at attempt start; peak-pricing evaluates against it.
    started_wall: chrono::DateTime<chrono::Utc>,
    cost: AttemptCostContext,
    duration_span: Mutex<Option<tracing::Span>>,
    first_token_span: Mutex<Option<tracing::Span>>,
    finished: AtomicBool,
    usage_confirmed: AtomicBool,
    confirmed_usage: Mutex<Option<ConfirmedUsage>>,
    usage_ledger: Option<crate::run_usage::ConfirmedUsageLedger>,
    received_usage: Mutex<Option<stravia_runtime_contract::protocol::ir::Usage>>,
    thinking_active: AtomicBool,
    thinking_items: Mutex<ObservedThinkingItems>,
    first_token_timed_out: Option<Arc<AtomicBool>>,
    /// 上游传输状态位；仅 live Model Turn 提供，用于在 Drop 收尾时区分
    /// 「上游已开始的首 token 超时」与本地准备超时。
    upstream_state: Option<Arc<AtomicU8>>,
}

impl AttemptObservation {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        observer: Option<RunObserver>,
        model_turn_id: String,
        target_id: String,
        provider_id: String,
        provider_name: String,
        actual_model: String,
        protocol: String,
        upstream_base_url: String,
        first_token_timed_out: Option<Arc<AtomicBool>>,
        cost: AttemptCostContext,
    ) -> Self {
        let id = observer
            .as_ref()
            .map(|_| {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::ATT,
                )
            })
            .unwrap_or_default();
        let started_wall = chrono::Utc::now();
        if let Some(observer) = &observer {
            observer.record_at(
                RunEvent::TargetAttemptStarted {
                    model_turn_id: model_turn_id.clone(),
                    attempt_id: id.clone(),
                    target_id,
                    backend_kind: crate::db::identity::BackendKind::Provider,
                    provider_id: Some(provider_id),
                    provider_name: Some(provider_name),
                    worker_id: None,
                    worker_name: None,
                    engine_id: None,
                    upstream_model: actual_model,
                    protocol,
                    upstream_url: upstream_base_url,
                    route_purpose: cost.route_purpose,
                    cost_basis: cost.cost_basis.attempt_basis(),
                },
                started_wall.timestamp_millis(),
            );
        }
        Self::build(
            observer,
            id,
            model_turn_id,
            first_token_timed_out,
            cost,
            started_wall,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_worker(
        observer: Option<RunObserver>,
        model_turn_id: String,
        target_id: String,
        worker_id: String,
        worker_name: String,
        engine_id: String,
        worker_model: String,
        protocol: String,
        upstream_url: String,
        cost: AttemptCostContext,
    ) -> Self {
        let id = observer
            .as_ref()
            .map(|_| {
                stravia_runtime_contract::identifier::new_type_id(
                    stravia_runtime_contract::identifier::prefix::ATT,
                )
            })
            .unwrap_or_default();
        let started_wall = chrono::Utc::now();
        if let Some(observer) = &observer {
            observer.record_at(
                RunEvent::TargetAttemptStarted {
                    model_turn_id: model_turn_id.clone(),
                    attempt_id: id.clone(),
                    target_id,
                    backend_kind: crate::db::identity::BackendKind::Worker,
                    provider_id: None,
                    provider_name: None,
                    worker_id: Some(worker_id),
                    worker_name: Some(worker_name),
                    engine_id: Some(engine_id),
                    upstream_model: worker_model,
                    protocol,
                    upstream_url,
                    route_purpose: cost.route_purpose,
                    cost_basis: cost.cost_basis.attempt_basis(),
                },
                started_wall.timestamp_millis(),
            );
        }
        Self::build(observer, id, model_turn_id, None, cost, started_wall)
    }

    fn build(
        observer: Option<RunObserver>,
        id: String,
        model_turn_id: String,
        first_token_timed_out: Option<Arc<AtomicBool>>,
        cost: AttemptCostContext,
        started_wall: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let observed = observer.is_some();
        let duration_span = tracing::info_span!(target: "stravia::perf", "model_turn.attempt.duration", status = tracing::field::Empty);
        let first_token_span = tracing::info_span!(target: "stravia::perf", parent: &duration_span, "model_turn.attempt.first_token", status = tracing::field::Empty);
        Self {
            observer,
            id,
            model_turn_id: if observed {
                model_turn_id
            } else {
                String::new()
            },
            started_at: Instant::now(),
            started_wall,
            cost,
            duration_span: Mutex::new(Some(duration_span)),
            first_token_span: Mutex::new(Some(first_token_span)),
            finished: AtomicBool::new(false),
            usage_confirmed: AtomicBool::new(false),
            confirmed_usage: Mutex::new(None),
            usage_ledger: None,
            received_usage: Mutex::new(None),
            thinking_active: AtomicBool::new(false),
            thinking_items: Mutex::new(ObservedThinkingItems::default()),
            first_token_timed_out,
            upstream_state: None,
        }
    }

    pub(crate) fn with_upstream_state(mut self, state: Arc<AtomicU8>) -> Self {
        self.upstream_state = Some(state);
        self
    }

    pub(crate) fn with_usage_ledger(
        mut self,
        ledger: crate::run_usage::ConfirmedUsageLedger,
    ) -> Self {
        self.usage_ledger = Some(ledger);
        self
    }

    pub(crate) fn record_unreported_usage(&self) {
        if !self.usage_confirmed.swap(true, Ordering::AcqRel)
            && let Some(ledger) = &self.usage_ledger
        {
            ledger.confirm(&Default::default());
        }
    }

    pub(crate) fn observe_delta(&self, delta: &AiStreamDelta) {
        if let AiStreamDelta::Usage(usage) = delta {
            let mut received = self.received_usage.lock();
            let previous = received.get_or_insert_with(Default::default);
            if usage.required_components_known || usage.prompt_tokens > 0 {
                previous.prompt_tokens = usage.prompt_tokens;
            }
            if usage.required_components_known || usage.completion_tokens > 0 {
                previous.completion_tokens = usage.completion_tokens;
            }
            if usage.required_components_known || usage.total_tokens > 0 {
                previous.total_tokens = usage.total_tokens;
            }
            previous.required_components_known |= usage.required_components_known;
            if usage.cache_read_tokens.is_some() {
                previous.cache_read_tokens = usage.cache_read_tokens;
            }
            if usage.cache_creation_tokens.is_some() {
                previous.cache_creation_tokens = usage.cache_creation_tokens;
            }
            if usage.reasoning_tokens.is_some() {
                previous.reasoning_tokens = usage.reasoning_tokens;
            }
            if usage.server_tool_use.is_some() {
                previous.server_tool_use = usage.server_tool_use.clone();
            }
        }
        let Some(observer) = &self.observer else {
            return;
        };
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        let identity = self
            .thinking_items
            .lock()
            .accumulator
            .apply_with_identity(delta);
        match delta {
            AiStreamDelta::ThinkingDelta(text)
            | AiStreamDelta::ThinkingDeltaWithMetadata { text, .. }
            | AiStreamDelta::ReasoningSummaryDelta { text, .. }
                if !text.is_empty() =>
            {
                self.thinking_active.store(true, Ordering::Release);
                observer.record(RunEvent::ModelThinkingDelta {
                    model_turn_id: self.model_turn_id.clone(),
                    attempt_id: self.id.clone(),
                    item_ordinal: identity.expect("canonical thinking identity").0,
                    part_index: identity.expect("canonical thinking identity").1,
                    text: text.clone(),
                });
            }
            AiStreamDelta::TextDelta(text)
            | AiStreamDelta::TextDeltaWithMetadata { text, .. }
            | AiStreamDelta::RefusalDelta(text)
            | AiStreamDelta::RefusalDeltaWithIndex { text, .. }
                if !text.is_empty() =>
            {
                self.finish_thinking();
            }
            AiStreamDelta::ToolCallStart { .. }
            | AiStreamDelta::ToolCallDelta { .. }
            | AiStreamDelta::ToolCallComplete { .. }
            | AiStreamDelta::Done { .. }
            | AiStreamDelta::StreamError { .. }
            | AiStreamDelta::UnexpectedEof => self.finish_thinking(),
            _ => {}
        }
        if let AiStreamDelta::ItemDone { item, .. } = delta
            && let Some((ordinal, _)) = identity
        {
            self.thinking_items.lock().record(self, ordinal, item, true);
        }
    }

    pub(crate) fn observe_response(&self, response: &AiResponse) {
        if self.observer.is_none() || self.finished.load(Ordering::Acquire) {
            return;
        }
        let mut items = self.thinking_items.lock();
        let (_, ordinals) = std::mem::take(&mut items.accumulator).into_ai_response_with_ordinals();
        for (index, item) in response.items.iter().enumerate() {
            let ordinal = ordinals.get(index).copied().unwrap_or(index);
            items.record(self, ordinal, item, true);
        }
    }

    fn finish_thinking(&self) {
        if !self.thinking_active.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(observer) = &self.observer {
            observer.record(RunEvent::ModelThinkingFinished {
                model_turn_id: self.model_turn_id.clone(),
                attempt_id: self.id.clone(),
            });
        }
    }

    pub(crate) fn elapsed_ms(&self) -> i64 {
        self.started_at.elapsed().as_millis() as i64
    }

    pub(crate) fn span(&self) -> tracing::Span {
        self.duration_span
            .lock()
            .as_ref()
            .expect("active Vendor attempt span")
            .clone()
    }

    pub(crate) fn record_first_token(&self) {
        if let Some(span) = self.first_token_span.lock().take() {
            span.record("status", "completed");
        }
    }

    pub(crate) fn confirm_usage(&self, usage: &stravia_runtime_contract::protocol::ir::Usage) {
        self.confirm_usage_with_physical(usage, None, None, None);
    }

    pub(crate) fn confirm_usage_with_physical(
        &self,
        usage: &stravia_runtime_contract::protocol::ir::Usage,
        image_count: Option<i64>,
        input_characters: Option<i64>,
        audio_duration_ms: Option<i64>,
    ) {
        if self.usage_confirmed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ledger) = &self.usage_ledger {
            ledger.confirm(usage);
        }
        let mut usage = confirmed_usage(usage);
        usage.image_count = image_count;
        usage.input_characters = input_characters;
        usage.audio_duration_ms = audio_duration_ms;
        *self.confirmed_usage.lock() = Some(usage.clone());
        if let Some(observer) = &self.observer {
            observer.record(RunEvent::UsageConfirmed {
                model_turn_id: self.model_turn_id.clone(),
                attempt_id: self.id.clone(),
                usage,
            });
        }
    }

    pub(crate) fn confirm_confirmed_usage(&self, usage: ConfirmedUsage) {
        if self.usage_confirmed.swap(true, Ordering::AcqRel) {
            return;
        }
        if usage.input_tokens.is_none()
            && usage.output_tokens.is_none()
            && let Some(ledger) = &self.usage_ledger
        {
            ledger.confirm(&Default::default());
        }
        *self.confirmed_usage.lock() = Some(usage.clone());
        if let Some(observer) = &self.observer {
            observer.record(RunEvent::UsageConfirmed {
                model_turn_id: self.model_turn_id.clone(),
                attempt_id: self.id.clone(),
                usage,
            });
        }
    }

    pub(crate) async fn complete(
        &self,
        status_code: Option<u16>,
        first_token_ms: Option<i64>,
    ) -> anyhow::Result<()> {
        if let Some(event) = self.finish_event("completed", status_code, None, first_token_ms, None)
            && let Some(observer) = &self.observer
        {
            observer.record_settled(event).await?;
        }
        Ok(())
    }

    pub(crate) fn finish(
        &self,
        status: &str,
        status_code: Option<u16>,
        error_code: Option<String>,
        first_token_ms: Option<i64>,
        diagnostic: Option<&FailureDiagnostic>,
    ) {
        if let Some(event) =
            self.finish_event(status, status_code, error_code, first_token_ms, diagnostic)
            && let Some(observer) = &self.observer
        {
            observer.record(event);
        }
    }

    fn finish_event(
        &self,
        status: &str,
        status_code: Option<u16>,
        error_code: Option<String>,
        first_token_ms: Option<i64>,
        diagnostic: Option<&FailureDiagnostic>,
    ) -> Option<RunEvent> {
        let error_code = if status != "completed"
            && self
                .first_token_timed_out
                .as_ref()
                .is_some_and(|signal| signal.load(Ordering::Acquire))
        {
            Some("first_token_timeout".into())
        } else {
            error_code
        };
        if self.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        if let Some(span) = self.duration_span.lock().take() {
            span.record(
                "status",
                if status == "completed" {
                    "completed"
                } else {
                    "error"
                },
            );
        }
        if let Some(span) = self.first_token_span.lock().take() {
            span.record("status", "error");
        }
        self.finish_thinking();
        if !self.usage_confirmed.load(Ordering::Acquire)
            && let Some(usage) = self.received_usage.lock().as_ref()
        {
            // Presence records an actual upstream report, even when only one
            // required component was supplied (including an explicit zero).
            self.confirm_usage(usage);
        }
        if self.observer.is_some() {
            let mut items = self.thinking_items.lock();
            let usage = &items.accumulator.usage;
            if !self.usage_confirmed.load(Ordering::Acquire)
                && (usage.required_components_known
                    || usage.cache_read_tokens.is_some()
                    || usage.cache_creation_tokens.is_some()
                    || usage.reasoning_tokens.is_some())
            {
                self.confirm_usage(usage);
            }
            let (response, ordinals) =
                std::mem::take(&mut items.accumulator).into_ai_response_with_ordinals();
            for (item, ordinal) in response.items.iter().zip(ordinals) {
                items.record(self, ordinal, item, status == "completed");
            }
        }
        self.observer.as_ref().map(|_| {
            let usage = self.confirmed_usage.lock().clone();
            let currency = self.cost.currency.as_deref();
            // A finished attempt carries a cost basis unless the Provider is
            // untracked; a missing price or unknown usage records unknown
            // rather than zero. Only completed billable attempts incur charges.
            // 不计算成本的 Provider 不估算也不记录金额，尝试不写成本基准。
            let cost = match (
                self.cost.cost_basis.attempt_basis(),
                self.cost.worker_cost.as_ref(),
                self.cost.pricing.as_deref(),
                usage.as_ref(),
            ) {
                (Some(_), Some(worker_cost), _, usage) => {
                    worker_cost.estimate_cost(usage, self.started_wall, currency)
                }
                (Some(_), None, Some(pricing), Some(usage)) => {
                    crate::pricing::estimate_cost(pricing, usage, self.started_wall, currency)
                }
                _ => None,
            };
            let billing = if status == "completed" && self.cost.billable {
                self.cost.billing.as_ref().map(|billing| {
                    crate::pricing::bill(billing, usage.as_ref(), self.started_wall, currency)
                })
            } else {
                None
            };
            let amounts = crate::pricing::AttemptAmounts {
                cost_basis: self.cost.cost_basis,
                cost,
                billing,
            };
            let error = diagnostic.map(|diagnostic| FailureDiagnostic {
                source: diagnostic.source.clone(),
                code: error_code.clone(),
                message: diagnostic.message.clone(),
                status_code,
                upstream_code: diagnostic.upstream_code.clone(),
            });
            RunEvent::TargetAttemptFinished {
                model_turn_id: self.model_turn_id.clone(),
                attempt_id: self.id.clone(),
                status: status.to_owned(),
                status_code,
                error_code,
                error,
                duration_ms: self.started_at.elapsed().as_millis() as i64,
                first_token_ms,
                usage,
                amounts: Some(amounts),
            }
        })
    }
}

impl Drop for AttemptObservation {
    fn drop(&mut self) {
        // 尚未终结的尝试不得计作成功；缺失首 token 同样不得计作成功 TTFT。
        if let Some(span) = self.duration_span.get_mut().take() {
            span.record("status", "abandoned");
        }
        if let Some(span) = self.first_token_span.get_mut().take() {
            span.record("status", "abandoned");
        }
        let timed_out = self
            .first_token_timed_out
            .as_ref()
            .is_some_and(|signal| signal.load(Ordering::Acquire));
        let reason = if timed_out {
            "first_token_timeout"
        } else {
            "attempt_aborted"
        };
        // 首 token 超时的收尾发生在 driver 被取消之后，普通 finish 路径不会
        // 再带诊断。上游已发出请求时它是上游错误；本地准备超时仍是 platform。
        let diagnostic = timed_out.then(|| {
            let upstream = self
                .upstream_state
                .as_ref()
                .is_some_and(|state| super::live::upstream_request_started(state));
            FailureDiagnostic {
                source: Some(if upstream { "upstream" } else { "platform" }.into()),
                code: Some(reason.into()),
                message: Some(
                    if upstream {
                        "Target did not produce a First Token before its timeout"
                    } else {
                        "Local Provider preparation exceeded the First Token timeout"
                    }
                    .into(),
                ),
                status_code: None,
                upstream_code: None,
            }
        });
        self.finish(
            "failed",
            None,
            Some(reason.into()),
            None,
            diagnostic.as_ref(),
        );
    }
}

fn confirmed_usage(usage: &stravia_runtime_contract::protocol::ir::Usage) -> ConfirmedUsage {
    ConfirmedUsage {
        input_tokens: usage
            .required_components_known
            .then_some(i64::from(usage.prompt_tokens)),
        output_tokens: usage
            .required_components_known
            .then_some(i64::from(usage.completion_tokens)),
        cache_read_tokens: usage.cache_read_tokens.map(i64::from),
        cache_write_tokens: usage.cache_creation_tokens.map(i64::from),
        reasoning_tokens: usage.reasoning_tokens.map(i64::from),
        image_count: None,
        input_characters: None,
        audio_duration_ms: None,
        coverage: None,
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::{AttemptObservation, retain_diagnostic_metadata};
    use crate::interaction_observation::{
        AdmissionFacts, IngressStart, InteractionObservation, RunEvent, RunStart,
    };

    use stravia_runtime_contract::protocol::ir::{AiItemMetadata, AiRequest, AiStreamDelta, Usage};

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_billing_rejection_closes_attempt() -> anyhow::Result<()> {
        let template = stravia_db::test_harness::TemplateDb::shared(&[]).await?;
        let db = template.clone_isolated().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let directory = tempfile::tempdir()?;
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            directory.path().into(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::generation_chain::test_chain().await,
        )
        .await;
        let run = observation
            .observe_ingress(IngressStart {
                id: "run".into(),
                method: "POST".into(),
                path: "/v1/responses".into(),
                protocol: "responses".into(),
            })
            .admit(
                RunStart {
                    id: "run".into(),
                    principal: "owner".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                AdmissionFacts {
                    client_request: AiRequest::new("model", Vec::new()).into(),
                    has_new_user: true,
                    has_matching_pending_tool_result: false,
                    generation_root_id: None,
                    generation_parent_id: None,
                },
            );
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "turn".into(),
            route_id: "route".into(),
            model_display_name: None,
            route_purpose: None,
            estimated_input_tokens: None,
        });
        let attempt = AttemptObservation::new(
            Some(run.clone()),
            "turn".into(),
            "target".into(),
            "provider".into(),
            "Provider".into(),
            "model".into(),
            "responses".into(),
            "http://localhost".into(),
            None,
            super::AttemptCostContext::default(),
        );
        observation.flush().await?;
        sqlx::query("ALTER TABLE billing_entries ADD CONSTRAINT reject_attempt CHECK (false)")
            .execute(&pool)
            .await?;
        assert!(attempt.complete(Some(200), None).await.is_err());
        run.record(RunEvent::ModelTurnFinished {
            retention_detached: false,
            model_turn_id: "turn".into(),
            status: "failed".into(),
        });
        observation.flush().await?;
        let row:(String,Option<String>,i64)=sqlx::query_as("SELECT status,error_code,(SELECT count(*) FROM billing_entries) FROM target_attempt_observations WHERE id=$1").bind(&attempt.id).fetch_one(&pool).await?;
        assert_eq!(
            row,
            ("interrupted".into(), Some("billing_failed".into()), 0)
        );
        drop(attempt);
        drop(run);
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn terminal_attempt_retains_reported_usage_without_inventing_unknown_counts()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let observation = InteractionObservation::new(
            Some(pool.clone()),
            None,
            directory.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::generation_chain::test_chain().await,
        )
        .await;
        let reported = Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            required_components_known: true,
            ..Default::default()
        };
        let revised = Usage {
            prompt_tokens: 10,
            completion_tokens: 4,
            required_components_known: true,
            ..Default::default()
        };
        let cases = [
            (vec![Usage::default()], None, (None, None, None)),
            (
                vec![reported.clone(), Usage::default()],
                None,
                (Some(7), Some(3), None),
            ),
            (
                vec![
                    reported.clone(),
                    Usage {
                        required_components_known: true,
                        ..Default::default()
                    },
                ],
                None,
                (Some(0), Some(0), None),
            ),
            (
                vec![reported.clone(), revised.clone()],
                None,
                (Some(10), Some(4), None),
            ),
            (
                vec![Usage {
                    cache_read_tokens: Some(0),
                    ..Default::default()
                }],
                None,
                (None, None, Some(0)),
            ),
            (vec![reported], Some(revised), (Some(10), Some(4), None)),
        ];
        for (index, (deltas, terminal_usage, expected)) in cases.into_iter().enumerate() {
            let id = format!("terminal-usage-{index}");
            let run = observation
                .observe_ingress(IngressStart {
                    id: id.clone(),
                    method: "POST".into(),
                    path: "/v1/responses".into(),
                    protocol: "responses".into(),
                })
                .admit(
                    RunStart {
                        id: id.clone(),
                        principal: "owner".into(),
                        api_key_id: None,
                        api_key_name: None,
                        route_id: "route".into(),
                        model_display_name: None,
                        ingress_protocol: "responses".into(),
                    },
                    AdmissionFacts {
                        client_request: AiRequest::new("model", Vec::new()).into(),
                        has_new_user: true,
                        has_matching_pending_tool_result: false,
                        generation_root_id: None,
                        generation_parent_id: None,
                    },
                );
            run.record(RunEvent::ModelTurnStarted {
                retention_detached: false,
                model_turn_id: id.clone(),
                route_id: "route".into(),
                model_display_name: None,
                route_purpose: None,
                estimated_input_tokens: None,
            });
            let attempt = AttemptObservation::new(
                Some(run),
                id,
                "target".into(),
                "provider".into(),
                "Provider".into(),
                "model".into(),
                "responses".into(),
                "http://localhost".into(),
                None,
                super::AttemptCostContext::default(),
            );
            for usage in deltas {
                attempt.observe_delta(&AiStreamDelta::Usage(usage));
            }
            let status = if let Some(usage) = terminal_usage {
                attempt.confirm_usage(&usage);
                "completed"
            } else {
                "failed"
            };
            attempt.finish(status, None, None, None, None);
            attempt.finish("completed", None, None, None, None);
            observation.flush().await?;
            let row: (String, Option<i64>, Option<i64>, Option<i64>) = sqlx::query_as(
                "SELECT status,input_tokens,output_tokens,cache_read_tokens FROM target_attempt_observations WHERE id=?",
            )
            .bind(&attempt.id)
            .fetch_one(&pool)
            .await?;
            assert_eq!(row.0, status, "case {index}");
            assert_eq!((row.1, row.2, row.3), expected, "case {index}");
        }
        observation.shutdown().await;
        Ok(())
    }

    #[test]
    fn diagnostic_metadata_retains_reference_without_wire_state() -> anyhow::Result<()> {
        let metadata = AiItemMetadata::from(serde_json::json!({
            "id": "reasoning-id",
            "__open_responses_item_reference": "reasoning-reference",
            "status": "completed",
            "__open_responses_item": {"encrypted_content": "PROTECTED_WIRE_STATE"},
            "vendor_private": "PRIVATE_EXTENSION",
            "reference": {"encrypted_content": "UNKNOWN_REFERENCE_EXTENSION"},
        }));
        let mut item = serde_json::json!({"meta": serde_json::to_value(metadata)?});
        retain_diagnostic_metadata(&mut item);
        assert_eq!(
            item["meta"]["__open_responses_item_reference"],
            "reasoning-reference"
        );
        assert_eq!(item["meta"]["status"], "completed");
        let diagnostic = serde_json::to_string(&item)?;
        for private in [
            "PROTECTED_WIRE_STATE",
            "PRIVATE_EXTENSION",
            "UNKNOWN_REFERENCE_EXTENSION",
        ] {
            assert!(!diagnostic.contains(private));
        }
        Ok(())
    }

    #[tokio::test]
    async fn observed_thinking_skips_empty_signature_only_carrier() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let observation = InteractionObservation::new(
            Some(pool.clone()),
            None,
            directory.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::generation_chain::test_chain().await,
        )
        .await;
        let run = observation
            .observe_ingress(IngressStart {
                id: "thinking-empty-carrier".into(),
                method: "POST".into(),
                path: "/v1/responses".into(),
                protocol: "responses".into(),
            })
            .admit(
                RunStart {
                    id: "thinking-empty-carrier".into(),
                    principal: "owner".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                AdmissionFacts {
                    client_request: AiRequest::new("model", Vec::new()).into(),
                    has_new_user: true,
                    has_matching_pending_tool_result: false,
                    generation_root_id: None,
                    generation_parent_id: None,
                },
            );
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: "turn-thinking".into(),
            route_id: "route".into(),
            model_display_name: None,
            route_purpose: None,
            estimated_input_tokens: None,
        });
        let attempt = AttemptObservation::new(
            Some(run.clone()),
            "turn-thinking".into(),
            "target".into(),
            "provider".into(),
            "Provider".into(),
            "gemini-4-neon".into(),
            "google-gemini/generate-content/v1beta".into(),
            "http://localhost".into(),
            None,
            super::AttemptCostContext::default(),
        );
        attempt.observe_delta(&AiStreamDelta::ThinkingDelta("real thought".into()));
        attempt.observe_delta(&AiStreamDelta::ItemDone {
            index: 0,
            item: stravia_runtime_contract::protocol::ir::AiItem::thinking("real thought", None),
        });
        attempt.observe_delta(&AiStreamDelta::ThinkingDelta(String::new()));
        attempt.observe_delta(&AiStreamDelta::ItemDone {
            index: 1,
            item: stravia_runtime_contract::protocol::ir::AiItem::thinking(
                "",
                Some("native-call-signature".into()),
            ),
        });
        attempt.finish("completed", Some(200), None, None, None);
        run.finish(crate::interaction_observation::RunOutcome {
            client_output_committed: true,
            delivery: None,
            delivery_completed_at: None,
            status: "completed".into(),
            terminal_reason: None,
            generation_node_id: None,
            generation_root_id: None,
        });
        observation.flush().await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM observation_events WHERE run_id = 'thinking-empty-carrier' AND kind = 'model_thinking' AND item_ordinal IS NOT NULL",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            count, 1,
            "signature-only empty thinking carrier must not create a blank thinking fact"
        );
        observation.shutdown().await;
        Ok(())
    }
}
