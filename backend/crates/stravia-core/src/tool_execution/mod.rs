use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{Value, json};
use stravia_runtime_contract::{
    CancellationToken, Principal,
    hook::{
        DEFAULT_PLATFORM_TOOL_SYNC_WAIT, PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT, PlatformTool,
        PlatformToolError, PlatformToolOutput, ToolExecutionContext,
    },
    protocol::ir::{ContentBlock, ToolCall},
};
use tokio::sync::{Notify, oneshot};

mod marker;
pub(crate) use marker::delivery_processing_error;
pub(crate) use marker::{
    DetachedPlatformExecution, PreparedMarkerExecution, StartedMarkerDelivery,
};

use crate::{
    Gateway,
    history_marker::{
        ClaimOutcome, HiddenHistorySegment, HistoryMarkerError, PlatformExecutionState,
        PlatformMarkerInput, PublicExecution, PublicExecutionInput,
    },
};

const DEFAULT_WAIT: Duration = DEFAULT_PLATFORM_TOOL_SYNC_WAIT;

#[cfg(any(test, feature = "test-support"))]
async fn enter_handoff_test_barrier(
    address: std::net::SocketAddr,
    id: &str,
) -> Result<tokio::net::TcpStream, PlatformToolError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if !address.ip().is_loopback() {
        return Err(failure("test handoff barrier must use a loopback address"));
    }
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(|error| failure(error.to_string()))?;
    stream
        .write_all(id.as_bytes())
        .await
        .map_err(|error| failure(error.to_string()))?;
    stream
        .write_all(b"\n")
        .await
        .map_err(|error| failure(error.to_string()))?;
    let release = stream
        .read_u8()
        .await
        .map_err(|error| failure(error.to_string()))?;
    if release != 1 {
        return Err(failure("invalid test handoff barrier release"));
    }
    Ok(stream)
}

tokio::task_local! {
    static EXECUTION_DEADLINE: Instant;
    static ACCEPTED_AT: tokio::time::Instant;
    static DIAGNOSTICS_SLOT: Arc<Mutex<Option<crate::interaction_observation::PlatformToolDiagnostics>>>;
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static QUERY_WAITING: Arc<Notify>;
}

pub(crate) fn record_platform_tool_diagnostics(
    diagnostics: crate::interaction_observation::PlatformToolDiagnostics,
) {
    let _ = DIAGNOSTICS_SLOT.try_with(|slot| {
        *slot.lock() = Some(diagnostics);
    });
}

pub(crate) async fn capture_platform_tool_diagnostics<F: Future>(
    work: F,
) -> (
    F::Output,
    Option<crate::interaction_observation::PlatformToolDiagnostics>,
) {
    let slot = Arc::new(Mutex::new(None));
    let output = DIAGNOSTICS_SLOT.scope(slot.clone(), work).await;
    let diagnostics = slot.lock().take();
    (output, diagnostics)
}

pub(crate) fn current_deadline() -> Option<Instant> {
    EXECUTION_DEADLINE.try_with(|deadline| *deadline).ok()
}

pub(crate) async fn scope_execution<F: Future>(
    accepted: tokio::time::Instant,
    deadline: Instant,
    work: F,
) -> F::Output {
    ACCEPTED_AT
        .scope(accepted, EXECUTION_DEADLINE.scope(deadline, work))
        .await
}

pub(crate) async fn scope_request<F: Future>(deadline: Instant, work: F) -> F::Output {
    let accepted = ACCEPTED_AT
        .try_with(|accepted| *accepted)
        .unwrap_or_else(|_| tokio::time::Instant::now());
    let deadline = current_deadline()
        .map(|current| current.min(deadline))
        .unwrap_or(deadline);
    scope_execution(accepted, deadline, work).await
}

pub(crate) enum ExecutionSource {
    Standalone,
    Child {
        run_id: String,
    },
    InferenceRun {
        run_id: String,
        published_cancellation: CancellationToken,
    },
}

pub(crate) struct ToolExecutionOutput {
    pub(crate) output: PlatformToolOutput,
    pub(crate) system_cancelled: bool,
}

impl ToolExecutionOutput {
    fn ordinary(output: PlatformToolOutput) -> Self {
        Self {
            output,
            system_cancelled: false,
        }
    }
    fn cancelled() -> Self {
        Self {
            output: cancelled_output(),
            system_cancelled: true,
        }
    }
}

pub(crate) struct ToolDelivery {
    pub(crate) result: stravia_runtime_contract::hook::PlatformToolResult,
    pub(crate) system_cancelled: bool,
    pub(crate) diagnostics: Option<crate::interaction_observation::PlatformToolDiagnostics>,
}

struct LiveExecution {
    cancellation: CancellationToken,
    changed: Notify,
    ownership: Mutex<Ownership>,
    persistence_error: Mutex<Option<String>>,
}

enum Ownership {
    Initial,
    Cancelled,
    Committing,
    Background,
}

impl LiveExecution {
    fn cancel_initial(&self) -> bool {
        let mut ownership = self.ownership.lock();
        if matches!(*ownership, Ownership::Initial) {
            *ownership = Ownership::Cancelled;
            self.cancellation.cancel();
        }
        matches!(*ownership, Ownership::Cancelled)
    }

    fn begin_handoff_commit(&self, caller: &CancellationToken) -> bool {
        let mut ownership = self.ownership.lock();
        if !matches!(*ownership, Ownership::Initial) {
            return false;
        }
        if caller.is_cancelled() || self.cancellation.is_cancelled() {
            *ownership = Ownership::Cancelled;
            self.cancellation.cancel();
            return false;
        }
        *ownership = Ownership::Committing;
        true
    }

    fn resolve_handoff(&self, committed: bool) {
        let mut ownership = self.ownership.lock();
        if committed {
            *ownership = Ownership::Background;
        } else if matches!(*ownership, Ownership::Initial | Ownership::Cancelled) {
            *ownership = Ownership::Cancelled;
            self.cancellation.cancel();
        }
        // Once COMMIT began, a storage error is not proof of rollback. Leave
        // ownership unresolved and report the error rather than inventing a
        // cancellation fact; the original deadline still bounds local work.
    }
}

// 此表只负责本进程的取消与唤醒；身份、权限和结果始终由持久 Store 决定。
static LIVE: LazyLock<Mutex<HashMap<String, Arc<LiveExecution>>>> = LazyLock::new(Default::default);

struct InitialWait<'a> {
    execution: Arc<LiveExecution>,
    id: &'a str,
    task_started: bool,
    armed: bool,
}

impl Drop for InitialWait<'_> {
    fn drop(&mut self) {
        if !self.task_started {
            LIVE.lock().remove(self.id);
        }
        if self.armed {
            // 等写锁时仍可取消；不可逆 COMMIT 已开始时由跟踪任务完成持久决议。
            self.execution.cancel_initial();
        }
    }
}

fn failure(message: impl Into<String>) -> PlatformToolError {
    PlatformToolError::new(message)
}

fn output(value: Value) -> PlatformToolOutput {
    PlatformToolOutput {
        content: vec![ContentBlock::Unknown { raw: value }],
        is_error: false,
        metadata: Default::default(),
    }
}

fn cancelled_output() -> PlatformToolOutput {
    PlatformToolOutput {
        content: vec![ContentBlock::Unknown {
            raw: json!({"error":{"code":"cancelled","message":"Local tool execution cancelled; this does not guarantee upstream work or billing has stopped."}}),
        }],
        is_error: true,
        metadata: Default::default(),
    }
}

/// CLI 取回已完成任务时须复验的来源；不从查询者提供的参数推断类型。
#[derive(Debug)]
pub(crate) enum TaskOrigin {
    Read(crate::public_tools::read::text::Origin),
    Generate(crate::media_generation::MediaGenerationKind),
    Catalog { scope: String, name: String },
}

#[derive(Debug)]
pub(crate) struct ExecutionSnapshot {
    pub value: Value,
    pub origin: Option<TaskOrigin>,
    pub content: Vec<Value>,
}

// CLI 任务的读取权限随原结果保存，不能从客户端提交的引用或可能已过期的附件推断。
// 仅在持久化副本中保存来源；直接交付和查询都只输出原始内容。
fn stored_result(
    principal: &Principal,
    call: &ToolCall,
    delivery: &ToolExecutionOutput,
    content: Value,
) -> Value {
    if delivery.output.is_error
        || principal.cli_identity().is_none()
        || call.name != crate::public_tools::read::TOOL_NAME
    {
        return content;
    }
    let mut record = serde_json::Map::new();
    record.insert(
        "origin".into(),
        delivery
            .output
            .metadata
            .get(crate::public_tools::read::RESULT_ORIGIN)
            .cloned()
            .unwrap_or(Value::Null),
    );
    record.insert("result".into(), content);
    Value::Object(record)
}

fn snapshot(
    execution: PublicExecution,
    principal: &Principal,
) -> Result<ExecutionSnapshot, PlatformToolError> {
    let mut origin = None;
    let mut blocks = Vec::new();
    let path = format!("stravia://tool-executions/{}", execution.id);
    let status = match execution.state {
        PlatformExecutionState::Pending => "pending",
        PlatformExecutionState::Running => "running",
        PlatformExecutionState::Completed => "completed",
        PlatformExecutionState::Failed => "failed",
        PlatformExecutionState::Interrupted => "interrupted",
    };
    let mut value = json!({"path":path,"status":status});
    if matches!(
        execution.state,
        PlatformExecutionState::Completed
            | PlatformExecutionState::Failed
            | PlatformExecutionState::Interrupted
    ) {
        let Some(HiddenHistorySegment::Platform {
            call,
            result: ContentBlock::ToolResult { content, .. },
        }) = execution.segment
        else {
            return Err(failure("Tool execution is missing its terminal result"));
        };
        // 旧版已交接的历史读取没有项目快照，不能凭 API Key 继续取回。
        let read = call.name == crate::public_tools::read::TOOL_NAME;
        let generate = call.name == crate::media_generation::platform::TOOL_NAME;
        if read {
            #[derive(serde::Deserialize)]
            struct ReadPath<'a> {
                #[serde(borrow)]
                path: std::borrow::Cow<'a, str>,
            }
            let input = serde_json::from_str::<ReadPath<'_>>(&call.arguments)
                .map_err(|_| failure("Tool execution is unavailable"))?;
            if stravia_web_access_contract::read_path::is_history_path(&input.path) {
                return Err(failure("Tool execution is unavailable"));
            }
        }
        // 宿主工具的成功与失败都先恢复原作用域，旧版只保存结构化内容。
        let mut content = content;
        if principal.cli_identity().is_some()
            && crate::public_tools::catalog::is_catalog_call(&call.name)
        {
            #[derive(serde::Deserialize)]
            struct CatalogInput {
                scope: String,
                #[serde(default)]
                result_envelope: bool,
            }
            let input = serde_json::from_str::<CatalogInput>(&call.arguments)
                .map_err(|_| failure("Tool execution is unavailable"))?;
            if input.result_envelope {
                (content, blocks) = crate::public_tools::catalog::decode_result(content);
            }
            origin = Some(TaskOrigin::Catalog {
                scope: input.scope,
                name: call.name,
            });
        }
        if execution.state == PlatformExecutionState::Completed {
            value["result"] = if principal.cli_identity().is_some() && read {
                let invalid = || failure("Tool execution is unavailable");
                let Value::Object(mut saved) = content else {
                    return Err(invalid());
                };
                origin = serde_json::from_value::<Option<_>>(
                    saved.remove("origin").ok_or_else(invalid)?,
                )
                .map_err(|_| invalid())?
                .map(TaskOrigin::Read);
                saved.remove("result").ok_or_else(invalid)?
            } else {
                if principal.cli_identity().is_some() && generate {
                    // 已成功生成的调用保留了校验过的原参数，读取无需重新解析素材或调用模型。
                    #[derive(serde::Deserialize)]
                    struct Generation {
                        r#type: crate::media_generation::MediaGenerationKind,
                    }
                    let generation = serde_json::from_str::<Generation>(&call.arguments)
                        .map_err(|_| failure("Tool execution is unavailable"))?;
                    origin = Some(TaskOrigin::Generate(generation.r#type));
                }
                content
            };
        } else {
            value["error"] = content.get("error").cloned().unwrap_or(content);
        }
    }
    Ok(ExecutionSnapshot {
        value,
        origin,
        content: blocks,
    })
}

#[test]
fn legacy_catalog_result_keeps_user_fields_and_original_scope() {
    let call = ToolCall {
        id: "call".into(),
        name: "extension.count".into(),
        arguments: json!({"scope":"group/private", "arguments":{}}).to_string(),
        format: Default::default(),
    };
    let original = json!({"structured_content":"value", "content":["user field"]});
    let result = ContentBlock::ToolResult {
        tool_use_id: call.id.clone(),
        content: original.clone(),
        content_kind: None,
        is_error: Some(false),
        cache_control: None,
    };
    let task = snapshot(
        PublicExecution {
            id: "execution".into(),
            marker_reference: "marker".into(),
            state: PlatformExecutionState::Completed,
            deadline_unix_ms: 0,
            segment: Some(HiddenHistorySegment::Platform { call, result }),
        },
        &Principal::cli("user".into(), "project".into()),
    )
    .unwrap();
    assert_eq!(task.value["result"], original);
    assert!(task.content.is_empty());
    assert!(
        matches!(task.origin, Some(TaskOrigin::Catalog { scope, name }) if scope == "group/private" && name == "extension.count")
    );
}

#[test]
fn legacy_history_execution_cannot_be_retrieved_by_its_original_key() {
    let call = ToolCall {
        id: "call".into(),
        name: crate::public_tools::read::TOOL_NAME.into(),
        arguments: json!({"path":"stravia://history/","body":{"question":"deploy"}}).to_string(),
        format: Default::default(),
    };
    let result = ContentBlock::ToolResult {
        tool_use_id: call.id.clone(),
        content: json!({"content":"former project"}),
        content_kind: None,
        is_error: Some(false),
        cache_control: None,
    };
    let error = snapshot(
        PublicExecution {
            id: "execution".into(),
            marker_reference: "marker".into(),
            state: PlatformExecutionState::Completed,
            deadline_unix_ms: 0,
            segment: Some(HiddenHistorySegment::Platform { call, result }),
        },
        &Principal::new("key".to_owned()),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "Tool execution is unavailable");
}

impl Gateway {
    pub(crate) async fn dispatch_platform_tool(
        &self,
        tool: Arc<dyn PlatformTool>,
        arguments: Value,
        mut context: ToolExecutionContext,
        source: ExecutionSource,
    ) -> Result<ToolExecutionOutput, PlatformToolError> {
        use stravia_runtime_contract::hook::PlatformExecutionPolicy;
        if tool.is_composite() {
            if !matches!(source, ExecutionSource::InferenceRun { .. })
                || crate::tool_composition::current().is_none()
            {
                return Err(failure("Composite tools require a direct model call"));
            }
            // 父调用可跨请求等待；门和有界交接只属于实际派发的子调用。
            let cancellation = context.cancellation.clone();
            return tokio::select! {
                biased;
                _ = cancellation.cancelled() => Ok(ToolExecutionOutput::cancelled()),
                result = tool.execute(arguments, context) => result.map(ToolExecutionOutput::ordinary),
            };
        }
        match tool.execution_policy(&arguments) {
            PlatformExecutionPolicy::Query => tool
                .execute(arguments, context)
                .await
                .map(ToolExecutionOutput::ordinary),
            PlatformExecutionPolicy::Synchronous => {
                if let ExecutionSource::InferenceRun {
                    published_cancellation,
                    ..
                } = source
                {
                    // 未纳入有界执行的工具仍遵循 Marker 发布后的独立执行契约。
                    context.cancellation = published_cancellation;
                }
                if tool.parallel_safe() {
                    let _permit = self.history_marker_execution_gate.read().await;
                    tool.execute(arguments, context)
                        .await
                        .map(ToolExecutionOutput::ordinary)
                } else {
                    let _permit = self.history_marker_execution_gate.write().await;
                    tool.execute(arguments, context)
                        .await
                        .map(ToolExecutionOutput::ordinary)
                }
            }
            PlatformExecutionPolicy::Bounded => {
                self.execute_bounded_tool(tool, arguments, context, source)
                    .await
            }
        }
    }

    async fn execute_bounded_tool(
        &self,
        tool: Arc<dyn PlatformTool>,
        arguments: Value,
        mut context: ToolExecutionContext,
        source: ExecutionSource,
    ) -> Result<ToolExecutionOutput, PlatformToolError> {
        let wait_terminal = matches!(source, ExecutionSource::Child { .. });
        let accepted = ACCEPTED_AT
            .try_with(|instant| *instant)
            .unwrap_or_else(|_| tokio::time::Instant::now());
        let deadline = current_deadline().unwrap_or_else(|| {
            Instant::now()
                + tool
                    .execution_limit()
                    .unwrap_or(PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT)
        });
        let remaining = deadline.saturating_duration_since(Instant::now());
        let deadline_unix_ms = chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(remaining.as_millis().min(i64::MAX as u128) as i64);
        let observer = crate::interaction_observation::scope::current();
        let wait_until = accepted + tool.synchronous_wait().unwrap_or(DEFAULT_WAIT);
        #[cfg(any(test, feature = "test-support"))]
        let wait_until = if self.config.test_tool_wait_elapsed {
            accepted
        } else {
            wait_until
        };
        // 仅有原生搜索时没有查询执行引用的入口。保留执行期限和取消，直接交付结果。
        let can_handoff = context.read_scope.basic()
            || tool.external_name() != crate::public_tools::read::TOOL_NAME;
        let principal = context.principal.clone();
        let caller_cancellation = context.cancellation.clone();
        let cancellation = CancellationToken::new();
        let domain_cancellation = CancellationToken::new();
        context.cancellation = domain_cancellation.clone();
        let retention_raw = self
            .storage
            .settings()
            .get("log_retention_days")
            .await
            .map_err(|error| failure(error.to_string()))?;
        let retention = crate::history_retention::HistoryRetention::days_to_window(
            crate::history_retention::HistoryRetention::parse_setting_days(
                retention_raw.as_deref(),
            ),
        );
        let call = ToolCall::json(
            stravia_runtime_contract::identifier::new_id(),
            tool.external_name().to_owned(),
            serde_json::to_string(&arguments).map_err(|error| failure(error.to_string()))?,
        );
        let marker = self
            .history_markers
            .create_platform(
                &principal,
                PlatformMarkerInput {
                    tool_id: tool.id().to_string(),
                    call: call.clone(),
                    activity: tool.activity_label().to_owned(),
                    execution_limit: remaining,
                },
            )
            .await
            .map_err(|error| failure(error.to_string()))?;
        let id = self
            .history_markers
            .create_public_execution(
                &principal,
                &marker.reference,
                PublicExecutionInput {
                    source_run_id: match source {
                        // CLI 在工具执行前已有独立的 Run；保留其归属，不当成无来源的独立工具执行。
                        ExecutionSource::Standalone if principal.cli_identity().is_some() => {
                            Some(context.run_id.clone())
                        }
                        ExecutionSource::Standalone => None,
                        // Hook session 的 run_id 不是诊断 Run 身份；缺少诊断时才使用会话 fallback。
                        ExecutionSource::InferenceRun { run_id, .. }
                        | ExecutionSource::Child { run_id } => Some(
                            observer
                                .as_ref()
                                .map(|observer| observer.run_id().to_owned())
                                .unwrap_or(run_id),
                        ),
                    },
                    retention,
                    deadline_unix_ms,
                },
            )
            .await
            .map_err(|error| failure(error.to_string()))?;
        let owner = stravia_runtime_contract::identifier::new_type_id(
            stravia_runtime_contract::identifier::prefix::OP,
        );
        let live = Arc::new(LiveExecution {
            cancellation,
            changed: Notify::new(),
            ownership: Mutex::new(Ownership::Initial),
            persistence_error: Mutex::new(None),
        });
        LIVE.lock().insert(id.clone(), live.clone());
        let mut initial = InitialWait {
            execution: live.clone(),
            id: &id,
            task_started: false,
            armed: true,
        };
        if caller_cancellation.is_cancelled() {
            live.cancel_initial();
        }

        let (tx, mut rx) = oneshot::channel();
        let gateway = self.background_clone();
        let task_live = live.clone();
        let task_id = id.clone();
        let task_principal = principal.clone();
        let parallel_safe = tool.parallel_safe();
        let observer = observer.map(|observer| observer.for_public_execution());
        let root_request = crate::rpm::current_root_request();
        let protocol = crate::public_tools::bridge::ingress_protocol();
        let diagnostics_slot = DIAGNOSTICS_SLOT.try_with(Clone::clone).ok();
        self.lifecycle.spawn(crate::rpm::scope_root_request(root_request, async move {
            let mut claimed = false;
            let operation = async {
                if task_live.cancellation.is_cancelled() {
                    return Ok(ToolExecutionOutput::cancelled());
                }
                let execute = async {
                    if gateway.history_markers.claim_execution(&task_principal, &marker.reference, &owner, remaining).await.map_err(|error| failure(error.to_string()))? != ClaimOutcome::Claimed {
                        return Err(failure("Tool execution could not be claimed"));
                    }
                    claimed = true;
                    match diagnostics_slot {
                        Some(slot) => {
                            DIAGNOSTICS_SLOT
                                .scope(slot, tool.execute(arguments, context))
                                .await
                                .map(ToolExecutionOutput::ordinary)
                        }
                        None => tool
                            .execute(arguments, context)
                            .await
                            .map(ToolExecutionOutput::ordinary),
                    }
                };
                if parallel_safe {
                    let _permit = gateway.history_marker_execution_gate.read().await;
                    execute.await
                } else {
                    let _permit = gateway.history_marker_execution_gate.write().await;
                    execute.await
                }
            };
            // 后台任务不继承 Tokio task-local；即使已交接也必须保留原始请求的观测来源。
            let operation = crate::public_tools::bridge::INGRESS_PROTOCOL.scope(protocol, operation);
            let operation = crate::interaction_observation::scope::scope(observer, operation);
            let result = tokio::select! {
                biased;
                result = std::panic::AssertUnwindSafe(EXECUTION_DEADLINE.scope(deadline, operation)).catch_unwind() => result.unwrap_or_else(|_| Err(failure("Platform tool panicked"))),
                _ = task_live.cancellation.cancelled() => {
                    domain_cancellation.cancel();
                    Ok(ToolExecutionOutput::cancelled())
                },
                _ = tokio::time::sleep_until(deadline.into()) => {
                    domain_cancellation.cancel();
                    Err(failure("Platform tool execution reached its registered deadline"))
                },
                _ = gateway.lifecycle.cancellation.cancelled() => {
                    domain_cancellation.cancel();
                    Err(failure("Platform tool execution interrupted by shutdown"))
                },
            };
            let interrupted = gateway.lifecycle.cancellation.is_cancelled();
            let result = if interrupted {
                Err(failure("Platform tool execution interrupted by shutdown"))
            } else {
                result
            };
            if !claimed {
                // 排队期间取消也要留下终态，但绝不启动领域工作。
                if let Err(error) = gateway.history_markers.claim_execution(&task_principal, &marker.reference, &owner, remaining).await {
                    *task_live.persistence_error.lock() = Some(error.to_string());
                }
            }
            let encoded = match &result {
                Ok(delivery) => crate::hook::tool::blocks_to_value(delivery.output.content.clone()).map(|(content, kind)| (stored_result(&task_principal, &call, delivery, content), kind, delivery.output.is_error)),
                Err(error) => Ok((Value::String(error.to_string()), stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json, true)),
            };
            let mut authoritative_terminal = false;
            let persisted = match encoded {
                Ok((content, kind, is_error)) => {
                    let persisted = gateway.history_markers.finish_execution(&task_principal, &marker.reference, &owner,
                    if interrupted { PlatformExecutionState::Interrupted } else if is_error { PlatformExecutionState::Failed } else { PlatformExecutionState::Completed },
                    HiddenHistorySegment::Platform { result: ContentBlock::ToolResult { tool_use_id: call.id.clone(), content, content_kind: Some(kind), is_error: Some(is_error), cache_control: None }, call },
                    ).await;
                    if matches!(persisted, Err(HistoryMarkerError::TerminalConflict)) {
                        // Store 可能已在同一事务中收敛到 deadline/lease 终态。
                        // 这是发布竞争，不是无法读取结果的持久故障。
                        match gateway.history_markers.resolve_public_execution(&task_principal, &task_id).await {
                            Ok(Some(execution)) => authoritative_terminal = !matches!(execution.state, PlatformExecutionState::Pending | PlatformExecutionState::Running),
                            Ok(None) => authoritative_terminal = true,
                            Err(error) => {
                                tracing::warn!(execution_id = %task_id, error = ?error, "failed to resolve tool execution after terminal conflict");
                            }
                        }
                    }
                    persisted.map_err(|error| failure(error.to_string()))
                },
                Err(error) => Err(error),
            };
            let result = match persisted {
                Ok(()) => result,
                Err(error) => {
                    if !authoritative_terminal {
                        tracing::warn!(execution_id = %task_id, error = %error, "failed to persist tool execution result");
                        *task_live.persistence_error.lock() = Some(error.to_string());
                    }
                    Err(error)
                }
            };
            task_live.changed.notify_waiters();
            if task_live.persistence_error.lock().is_none() {
                LIVE.lock().remove(&task_id);
            }
            // 受理调用可能已经交接或断开；任务结果以持久记录为准。
            let _ = tx.send(result);
        }));
        initial.task_started = true;
        tokio::select! {
            biased;
            result = &mut rx => {
                initial.armed = false;
                result.map_err(|_| failure("Tool execution interrupted before result delivery"))?
            }
            _ = caller_cancellation.cancelled() => {
                live.cancel_initial();
                // 保留各工具既有取消结果，并等待本地执行退出。
                initial.armed = false;
                rx.await.map_err(|_| failure("Tool execution cancelled"))?
            }
            _ = tokio::time::sleep_until(wait_until), if can_handoff => {
                let store = self.history_markers.clone();
                let task_live = live.clone();
                let task_id = id.clone();
                let task_principal = principal.clone();
                let handoff_cancellation = caller_cancellation.clone();
                let (handoff_tx, mut handoff_rx) = oneshot::channel();
                #[cfg(any(test, feature = "test-support"))]
                let test_barrier = self.config.test_handoff_barrier;
                self.lifecycle.spawn(async move {
                    #[cfg(any(test, feature = "test-support"))]
                    let mut probe = if let Some(address) = test_barrier {
                        match enter_handoff_test_barrier(address, &task_id).await {
                            Ok(stream) => Some(stream),
                            Err(error) => {
                                task_live.resolve_handoff(false);
                                let _ = handoff_tx.send(Err(error));
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let result = if task_live.cancellation.is_cancelled() {
                        Err(failure("Tool execution cancelled before background handoff"))
                    } else {
                        let before_commit = || task_live.begin_handoff_commit(&handoff_cancellation);
                        store.handoff_public_execution(&task_principal, &task_id, &before_commit).await.map_err(|error| {
                            if matches!(error, HistoryMarkerError::TerminalConflict)
                                && (handoff_cancellation.is_cancelled() || task_live.cancellation.is_cancelled())
                            {
                                tracing::debug!(execution_id = %task_id, "tool execution handoff cancelled before commit");
                            } else {
                                tracing::warn!(execution_id = %task_id, error = ?error, "failed to persist tool execution handoff");
                            }
                            failure(error.to_string())
                        })
                    };
                    task_live.resolve_handoff(result.is_ok());
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(stream) = probe.as_mut() {
                        use tokio::io::AsyncWriteExt;
                        if let Err(error) = stream.write_all(&[u8::from(result.is_ok())]).await {
                            tracing::warn!(%error, "failed to report test handoff barrier outcome");
                        }
                    }
                    let _ = handoff_tx.send(result);
                });
                tokio::select! {
                    result = &mut handoff_rx => result.map_err(|_| failure("Tool execution handoff interrupted"))??,
                    _ = caller_cancellation.cancelled() => {
                        if live.cancel_initial() {
                            initial.armed = false;
                            return rx.await.map_err(|_| failure("Tool execution cancelled"))?;
                        }
                        handoff_rx.await.map_err(|_| failure("Tool execution handoff interrupted"))??;
                    }
                }
                initial.armed = false;
                if wait_terminal {
                    // 交接释放取消所有权，但组合的等待者只消费同一任务的最终交付。
                    return rx.await.map_err(|_| failure("Background tool outcome unknown"))?;
                }
                let execution = self.history_markers.resolve_public_execution(&principal, &id).await.map_err(|error| failure(error.to_string()))?.ok_or_else(|| failure("Tool execution is unavailable"))?;
                // 到期与完成竞争时仍交付原快速结果，不丢弃已完成的领域输出。
                if let Ok(result) = rx.try_recv() { return result; }
                Ok(ToolExecutionOutput::ordinary(output(snapshot(execution, &principal)?.value)))
            }
        }
    }

    pub(crate) async fn query_tool_execution(
        &self,
        principal: &Principal,
        id: &str,
        wait: Duration,
        cancellation: &CancellationToken,
    ) -> Result<ExecutionSnapshot, PlatformToolError> {
        let until = tokio::time::Instant::now()
            .checked_add(wait)
            .ok_or_else(|| failure("Tool execution wait is out of range"))?;
        let until = current_deadline()
            .map(|deadline| until.min(deadline.into()))
            .unwrap_or(until);
        loop {
            let live = LIVE.lock().get(id).cloned();
            let notified = live.as_ref().map(|live| live.changed.notified());
            tokio::pin!(notified);
            if let Some(notified) = notified.as_mut().as_pin_mut() {
                notified.enable();
            }
            let execution = self
                .history_markers
                .resolve_public_execution(principal, id)
                .await
                .map_err(|error| failure(error.to_string()))?
                .ok_or_else(|| failure("Tool execution is unavailable"))?;
            let terminal = !matches!(
                execution.state,
                PlatformExecutionState::Pending | PlatformExecutionState::Running
            );
            if terminal {
                return snapshot(execution, principal);
            }
            if let Some(error) = live
                .as_ref()
                .and_then(|live| live.persistence_error.lock().clone())
            {
                return Err(failure(error));
            }
            let original_until = tokio::time::Instant::now()
                + Duration::from_millis(
                    execution
                        .deadline_unix_ms
                        .saturating_sub(chrono::Utc::now().timestamp_millis())
                        .max(0) as u64,
                );
            let until = until.min(original_until);
            if wait.is_zero() || tokio::time::Instant::now() >= until {
                return snapshot(execution, principal);
            }
            // 测试等 SQL 读取完成后再推进虚拟时钟；普通调用没有安装观察者。
            #[cfg(test)]
            QUERY_WAITING
                .try_with(|registered| registered.notify_one())
                .unwrap_or_default();
            tokio::select! {
                _ = cancellation.cancelled() => return Err(failure("Tool execution query cancelled")),
                _ = tokio::time::sleep_until(until) => {},
                _ = async { match notified.as_mut().as_pin_mut() { Some(notified) => notified.await, None => futures::future::pending().await } } => {},
            }
        }
    }
}
