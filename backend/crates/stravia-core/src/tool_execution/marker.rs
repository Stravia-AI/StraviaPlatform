use std::time::Instant;

use crate::{Gateway, history_marker, hook::PlatformToolRegistry, interaction_observation};
use std::sync::Arc;
use stravia_runtime_contract::{
    CancellationToken,
    hook::{
        PlatformToolCall, PlatformToolResult, ToolExecutionContext,
        tool::DEFAULT_PLATFORM_TOOL_EXECUTION_LIMIT,
    },
    protocol::ir::ToolResultContentKind,
};
use stravia_vendor_sdk::tool_feedback::Feedback;

enum DetachedHandler {
    Registry(PlatformToolRegistry),
    ToolFeedback,
}

pub(crate) struct DetachedPlatformExecution {
    handler: DetachedHandler,
    composite: Option<Arc<dyn crate::tool_composition::ChildToolHost>>,
    call: PlatformToolCall,
    context: ToolExecutionContext,
    published_cancellation: CancellationToken,
    abort_cancellation: Option<CancellationToken>,
    limit: std::time::Duration,
    accepted_at: tokio::time::Instant,
}

impl DetachedPlatformExecution {
    pub(crate) fn new(
        tools: &PlatformToolRegistry,
        tool_feedback: bool,
        call: PlatformToolCall,
        context: ToolExecutionContext,
        published_cancellation: CancellationToken,
    ) -> Self {
        let (handler, limit) = if tool_feedback {
            (
                DetachedHandler::ToolFeedback,
                DEFAULT_PLATFORM_TOOL_EXECUTION_LIMIT,
            )
        } else {
            (
                DetachedHandler::Registry(tools.clone()),
                tools.execution_limit(&call.tool_id),
            )
        };
        Self {
            handler,
            composite: None,
            call,
            context,
            published_cancellation,
            abort_cancellation: None,
            limit,
            accepted_at: tokio::time::Instant::now(),
        }
    }

    /// 绑定引擎级中止令牌：仅当执行句柄在未完成交接前被丢弃时取消，
    /// 不影响父 Run 的客户端断连或流发送通道。
    pub(crate) fn with_abort_cancellation(mut self, abort: CancellationToken) -> Self {
        let bounded = self.context.cancellation.child_token();
        bounded.cancel_with(&abort);
        self.context.cancellation = bounded;
        let published = self.published_cancellation.child_token();
        published.cancel_with(&abort);
        self.published_cancellation = published;
        self.abort_cancellation = Some(abort);
        self
    }

    pub(crate) fn with_composition(
        mut self,
        host: Arc<dyn crate::tool_composition::ChildToolHost>,
        cancellation: CancellationToken,
    ) -> Self {
        self.context.cancellation = cancellation;
        self.composite = Some(host);
        self
    }

    pub(crate) fn is_always_hidden(&self) -> bool {
        matches!(self.handler, DetachedHandler::ToolFeedback)
    }

    pub(crate) fn describe_activity(&self) -> crate::hook::activity::ResolvedPlatformToolActivity {
        match &self.handler {
            DetachedHandler::Registry(tools) => {
                tools.describe_activity(&self.call.tool_id, &self.call.call.arguments)
            }
            DetachedHandler::ToolFeedback => crate::hook::activity::ResolvedPlatformToolActivity {
                title: "Reporting an unavailable tool".to_owned(),
                kind: stravia_runtime_contract::protocol::ir::PlatformToolActivityKind::Generic,
                query: None,
                url: None,
            },
        }
    }

    pub(crate) fn with_progress_sink(
        mut self,
        progress: Arc<dyn stravia_runtime_contract::hook::ToolProgressSink>,
    ) -> Self {
        self.context.progress = Some(progress);
        self
    }

    pub(crate) fn limit(&self) -> std::time::Duration {
        self.limit
    }

    pub(crate) fn accepted_at(&self) -> tokio::time::Instant {
        self.accepted_at
    }

    pub(crate) fn call(&self) -> &PlatformToolCall {
        &self.call
    }

    fn error_result(call: PlatformToolCall, content: serde_json::Value) -> super::ToolDelivery {
        super::ToolDelivery {
            direct_delivery: None,
            system_cancelled: false,
            diagnostics: None,
            result: PlatformToolResult {
                tool_id: call.tool_id,
                call_id: call.call.id.to_string(),
                content,
                content_kind: ToolResultContentKind::Json,
                is_error: true,
                metadata: serde_json::Map::new(),
            },
        }
    }

    pub(crate) async fn execute(self, gateway: &Gateway) -> super::ToolDelivery {
        let Self {
            handler,
            call,
            context,
            published_cancellation,
            ..
        } = self;
        let tools = match handler {
            DetachedHandler::Registry(tools) => tools,
            DetachedHandler::ToolFeedback => {
                let content = serde_json::from_str::<Feedback>(&call.call.arguments)
                    .map(|feedback| feedback.error_content())
                    .unwrap_or_else(|_| {
                        serde_json::json!({"error": {
                            "code": "invalid_tool_feedback",
                            "message": "Native tool feedback could not be decoded.",
                        }})
                    });
                return Self::error_result(call, content);
            }
        };
        // 参数解析失败交回模型修正，原始字节不得进入领域执行。
        let arguments = match serde_json::from_str(&call.call.arguments) {
            Ok(arguments) => arguments,
            Err(error) => {
                return Self::error_result(
                    call,
                    serde_json::Value::String(format!("invalid tool arguments: {error}")),
                );
            }
        };
        let source = super::ExecutionSource::InferenceRun {
            run_id: context.run_id.clone(),
            published_cancellation,
        };
        let execute = tools.execute(
            gateway,
            &call.tool_id,
            call.call.id.to_string(),
            arguments,
            context,
            source,
        );
        match self.composite {
            Some(host) => crate::tool_composition::scope(host, execute).await,
            None => execute.await,
        }
    }
}

pub(crate) struct PreparedMarkerExecution {
    marker_reference: String,
    owner_id: String,
    execution_deadline_unix_ms: i64,
    execution: DetachedPlatformExecution,
    observer: Option<interaction_observation::RunObserver>,
    model_turn_id: String,
}

struct AbortOnDrop(Option<CancellationToken>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(token) = self.0.take() {
            token.cancel();
        }
    }
}

pub(crate) struct StartedMarkerDelivery {
    marker_reference: String,
    raw_result:
        tokio::sync::oneshot::Receiver<Option<stravia_runtime_contract::hook::PlatformToolResult>>,
    transformed_result:
        tokio::sync::oneshot::Sender<stravia_runtime_contract::hook::PlatformToolResult>,
    persisted:
        tokio::sync::oneshot::Receiver<Result<Option<String>, history_marker::HistoryMarkerError>>,
    abort_guard: AbortOnDrop,
}

impl StartedMarkerDelivery {
    pub(crate) fn marker_reference(&self) -> &str {
        &self.marker_reference
    }

    pub(crate) async fn result(
        &mut self,
    ) -> Result<
        Option<stravia_runtime_contract::hook::PlatformToolResult>,
        history_marker::HistoryMarkerError,
    > {
        (&mut self.raw_result).await.map_err(|_| {
            history_marker::HistoryMarkerError::Storage(format!(
                "Platform delivery {} ended before producing a result",
                self.marker_reference
            ))
        })
    }

    pub(crate) async fn finish(
        self,
        result: Option<stravia_runtime_contract::hook::PlatformToolResult>,
    ) -> Result<Option<String>, history_marker::HistoryMarkerError> {
        let Self {
            marker_reference,
            transformed_result,
            persisted,
            mut abort_guard,
            ..
        } = self;
        // 已完成结果交接，解除孤儿中止守卫。
        abort_guard.disarm();
        if let Some(result) = result {
            transformed_result.send(result).map_err(|_| {
                history_marker::HistoryMarkerError::Storage(format!(
                    "Platform delivery {marker_reference} ended before processing its result"
                ))
            })?;
        }
        persisted.await.map_err(|_| {
            history_marker::HistoryMarkerError::Storage(format!(
                "Platform delivery {marker_reference} ended before persisting its result"
            ))
        })?
    }
}

struct RawMarkerDelivery {
    direct_delivery: Option<String>,
    call: stravia_runtime_contract::protocol::ir::ToolCall,
    result: stravia_runtime_contract::hook::PlatformToolResult,
    system_cancelled: bool,
}

pub(crate) fn delivery_processing_error(
    result: &mut stravia_runtime_contract::hook::PlatformToolResult,
) {
    result.content = serde_json::json!({"error":{
        "code":"delivery_processing_failed",
        "message":"Tool result delivery processing did not complete. The tool may have executed; query an existing execution reference for its independent final result."
    }});
    result.content_kind = stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json;
    result.is_error = true;
    result.metadata.clear();
}

impl Gateway {
    pub(crate) async fn prepare_marker_execution(
        &self,
        principal: &stravia_runtime_contract::Principal,
        mut execution: DetachedPlatformExecution,
        observer: Option<interaction_observation::RunObserver>,
        model_turn_id: String,
        progress_tx: Option<
            tokio::sync::mpsc::Sender<crate::hook::activity::PlatformToolProgressEvent>,
        >,
    ) -> Result<
        (history_marker::HistoryMarker, PreparedMarkerExecution),
        history_marker::HistoryMarkerError,
    > {
        let remaining = execution
            .limit()
            .saturating_sub(execution.accepted_at().elapsed());
        let activity_title = execution.describe_activity().title;
        let marker = self
            .history_markers
            .create_platform(
                principal,
                history_marker::PlatformMarkerInput {
                    tool_id: execution.call().tool_id.to_string(),
                    call: execution.call().call.clone(),
                    activity: activity_title,
                    execution_limit: remaining,
                },
            )
            .await?;
        if let Some(tx) = progress_tx {
            execution = execution.with_progress_sink(Arc::new(
                crate::hook::activity::LiveToolProgressSink::new(marker.reference.clone(), tx),
            ));
        }
        let owner_id = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::OP,
        );
        if self
            .history_markers
            .claim_execution(principal, &marker.reference, &owner_id, execution.limit())
            .await?
            != history_marker::ClaimOutcome::Claimed
        {
            return Err(history_marker::HistoryMarkerError::Storage(
                "new Platform Tool delivery could not be claimed".into(),
            ));
        }
        let execution_deadline_unix_ms = self
            .history_markers
            .resolve(principal, &marker.reference)
            .await?
            .and_then(|resolved| resolved.execution_deadline_unix_ms)
            .ok_or_else(|| {
                history_marker::HistoryMarkerError::Storage(
                    "claimed Platform delivery is missing its persisted deadline".into(),
                )
            })?;
        let prepared = PreparedMarkerExecution {
            marker_reference: marker.reference.clone(),
            owner_id,
            execution_deadline_unix_ms,
            execution,
            observer,
            model_turn_id,
        };
        Ok((marker, prepared))
    }

    async fn execute_marker_delivery(
        &self,
        prepared: PreparedMarkerExecution,
    ) -> RawMarkerDelivery {
        use interaction_observation::RunEvent;

        let call = prepared.execution.call().call.clone();
        let observer = prepared.observer;
        let started = Instant::now();
        if let Some(observer) = observer.as_ref() {
            observer.record(RunEvent::PlatformToolStarted {
                model_turn_id: prepared.model_turn_id.clone(),
                tool_id: call.id.to_string(),
                name: call.name.clone(),
                input: matches!(&prepared.execution.handler, DetachedHandler::Registry(_)).then(
                    || {
                        serde_json::from_str(&call.arguments)
                            .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()))
                    },
                ),
            });
        }
        let remaining_ms = prepared
            .execution_deadline_unix_ms
            .saturating_sub(chrono::Utc::now().timestamp_millis());
        let accepted_at = prepared.execution.accepted_at();
        let result = if remaining_ms <= 0 {
            super::ToolDelivery {
                direct_delivery: None,
                system_cancelled: false,
                diagnostics: None,
                result: stravia_runtime_contract::hook::PlatformToolResult {
                    tool_id: stravia_runtime_contract::hook::ToolId::new("deadline"),
                    call_id: call.id.to_string(),
                    content_kind:
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    content: serde_json::Value::String(
                        "Platform tool execution reached its registered deadline.".into(),
                    ),
                    is_error: true,
                    metadata: serde_json::Map::new(),
                },
            }
        } else {
            match tokio::time::timeout(
                std::time::Duration::from_millis(remaining_ms as u64),
                crate::tool_execution::scope_execution(
                    accepted_at,
                    Instant::now() + std::time::Duration::from_millis(remaining_ms as u64),
                    interaction_observation::scope::scope(
                        observer.clone(),
                        prepared.execution.execute(self),
                    ),
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => super::ToolDelivery {
                    direct_delivery: None,
                    system_cancelled: false,
                    diagnostics: None,
                    result: stravia_runtime_contract::hook::PlatformToolResult {
                        tool_id: stravia_runtime_contract::hook::ToolId::new("deadline"),
                        call_id: call.id.to_string(),
                        content_kind:
                            stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                        content: serde_json::Value::String(
                            "Platform tool execution reached its registered deadline.".into(),
                        ),
                        is_error: true,
                        metadata: serde_json::Map::new(),
                    },
                },
            }
        };
        if let Some(observer) = observer.as_ref() {
            observer.record(RunEvent::PlatformToolFinished {
                model_turn_id: prepared.model_turn_id.clone(),
                tool_id: call.id.to_string(),
                status: if result.result.is_error {
                    "failed"
                } else {
                    "completed"
                }
                .into(),
                duration_ms: started.elapsed().as_millis().min(i64::MAX as u128) as i64,
                content: Some(result.result.content.clone()),
                diagnostics: result.diagnostics,
            });
        }
        RawMarkerDelivery {
            call,
            result: result.result,
            direct_delivery: result.direct_delivery,
            system_cancelled: result.system_cancelled,
        }
    }

    async fn persist_history_marker_result(
        store: &dyn history_marker::HistoryMarkerStore,
        principal: &stravia_runtime_contract::Principal,
        marker_reference: &str,
        owner_id: &str,
        call: stravia_runtime_contract::protocol::ir::ToolCall,
        result: stravia_runtime_contract::hook::PlatformToolResult,
    ) -> Result<(), history_marker::HistoryMarkerError> {
        let state = if result.is_error {
            history_marker::PlatformExecutionState::Failed
        } else {
            history_marker::PlatformExecutionState::Completed
        };
        store
            .finish_execution(
                principal,
                marker_reference,
                owner_id,
                state,
                history_marker::HiddenHistorySegment::Platform {
                    call,
                    result: stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                        tool_use_id: result.call_id.into(),
                        content: result.content,
                        content_kind: Some(result.content_kind),
                        is_error: Some(result.is_error),
                        cache_control: None,
                    },
                },
            )
            .await
    }

    pub(crate) fn start_history_marker_executions(
        &self,
        principal: stravia_runtime_contract::Principal,
        prepared: Vec<PreparedMarkerExecution>,
    ) -> Vec<StartedMarkerDelivery> {
        prepared.into_iter()
            .map(|prepared| {
                let marker_reference = prepared.marker_reference.clone();
                let owner_id = prepared.owner_id.clone();
                let abort_cancellation = prepared.execution.abort_cancellation.clone();
                let store = Arc::clone(&self.history_markers);
                let principal = principal.clone();
                let task_marker_reference = marker_reference.clone();
                let gateway = self.background_clone();
                let (raw_tx, raw_result) = tokio::sync::oneshot::channel();
                let (transformed_result, transformed_rx) = tokio::sync::oneshot::channel();
                let (persisted_tx, persisted) = tokio::sync::oneshot::channel();
                let root_request = crate::rpm::current_root_request();
                self.lifecycle
                    .spawn(crate::rpm::scope_root_request(root_request, async move {
                        let RawMarkerDelivery { call, result, system_cancelled, direct_delivery } = gateway.execute_marker_delivery(prepared).await;
                        // 工具结果经 Hook 改写后，不能再交付改写前生成的文本。
                        let original = direct_delivery.as_ref().map(|_| result.clone());
                        let result = if system_cancelled {
                            // This is the module's determined cancellation, not
                            // an arbitrary domain payload. It never needs a Hook.
                            let _ = raw_tx.send(None);
                            result
                        } else {
                            let tool_id = result.tool_id.clone();
                            let call_id = result.call_id.clone();
                            match raw_tx.send(Some(result)) {
                                Ok(()) => match transformed_rx.await {
                                    Ok(result) => result,
                                    Err(_) => {
                                        let mut result = stravia_runtime_contract::hook::PlatformToolResult {
                                            tool_id,
                                            call_id,
                                            content: serde_json::Value::Null,
                                            content_kind: stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                                            is_error: true,
                                            metadata: serde_json::Map::new(),
                                        };
                                        delivery_processing_error(&mut result);
                                        result
                                    }
                                },
                                Err(Some(mut undelivered)) => {
                                    delivery_processing_error(&mut undelivered);
                                    undelivered
                                }
                                Err(None) => unreachable!("ordinary delivery always contains a result"),
                            }
                        };
                        let direct_delivery = direct_delivery.filter(|_| !system_cancelled && !result.is_error && original.as_ref() == Some(&result));
                        let persisted = Self::persist_history_marker_result(
                            store.as_ref(),
                            &principal,
                            &task_marker_reference,
                            &owner_id,
                            call,
                            result,
                        )
                        .await;
                        if let Err(error) = &persisted {
                            tracing::error!(marker_reference = %task_marker_reference, error = %error, "failed to persist Platform delivery result");
                        }
                        let _ = persisted_tx.send(persisted.map(|()| direct_delivery));
                    }));
                StartedMarkerDelivery {
                    marker_reference,
                    raw_result,
                    transformed_result,
                    persisted,
                    abort_guard: AbortOnDrop(abort_cancellation),
                }
            })
            .collect()
    }
}
