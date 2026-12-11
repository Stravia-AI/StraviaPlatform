use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::config::{WebSearchConfigStore, resolve_enabled_config};
use super::{
    ResolvedWebSearchBackend, SearchCompletion, SearchReport, SearchSource, SearchTurnId,
    WebSearchBackendKind, WebSearchError, WebSearchEvent, WebSearchInput, WebSearchPhase,
    WebSearchResult, WebSearchRunPolicy,
};
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::Usage;
use stravia_runtime_contract::turn_chain::{
    TurnChainStore, TurnCommit, TurnNodeKind, TurnUnavailable,
};

const SEARCH_PAYLOAD_VERSION: u32 = 1;
const MAX_QUERY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct SearchBackendInput {
    pub turn_id: SearchTurnId,
    pub principal: Principal,
    pub query: String,
    pub policy: WebSearchRunPolicy,
    pub binding: ResolvedWebSearchBackend,
    pub cancellation: CancellationToken,
    pub deadline: Instant,
}

pub struct BackendOutput {
    pub completion: SearchCompletion,
    pub report: SearchReport,
    pub usage: Option<Usage>,
    pub publication: Option<crate::host::SearchPublicationGuard>,
    pub provider_id: Option<String>,
    pub upstream_model: Option<String>,
    pub target_id: Option<String>,
}

impl std::fmt::Debug for BackendOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackendOutput")
            .field("completion", &self.completion)
            .field("report", &self.report)
            .field("usage", &self.usage)
            .field("provider_id", &self.provider_id)
            .field("upstream_model", &self.upstream_model)
            .field("target_id", &self.target_id)
            .finish_non_exhaustive()
    }
}

struct SearchAudit {
    started_at: Instant,
    principal: String,
    parent_turn_id: Option<String>,
    turn_id: Option<String>,
    backend: Option<&'static str>,
    provider_id: Option<String>,
    model_id: Option<String>,
    config_revision: Option<u64>,
    usage: Option<Usage>,
}

impl SearchAudit {
    fn new(input: &WebSearchInput) -> Self {
        Self {
            started_at: Instant::now(),
            principal: input.principal.continuation_key(),
            parent_turn_id: input.previous_turn_id.as_ref().map(ToString::to_string),
            turn_id: None,
            backend: None,
            provider_id: None,
            model_id: None,
            config_revision: None,
            usage: None,
        }
    }

    fn bind(&mut self, turn_id: &SearchTurnId, snapshot: &SearchSnapshot) {
        self.turn_id = Some(turn_id.to_string());
        self.config_revision = Some(snapshot.config_revision);
        match &snapshot.backend {
            ResolvedWebSearchBackend::External { .. } => {
                self.backend = Some("external");
            }
        }
    }

    fn emit(&self, result: &Result<WebSearchResult, WebSearchError>) {
        let (outcome, completion, error_code, error_backend) = match result {
            Ok(result) => ("completed", Some(result.completion), None, self.backend),
            Err(error) => (
                "failed",
                None,
                Some(error.code.as_str()),
                error.backend.map(|backend| match backend {
                    WebSearchBackendKind::External => "external",
                }),
            ),
        };
        tracing::info!(
            target: "stravia::audit",
            event = "web_search",
            outcome,
            completion = ?completion,
            error_code,
            principal = %self.principal,
            search_turn_id = self.turn_id.as_deref(),
            parent_turn_id = self.parent_turn_id.as_deref(),
            backend = self.backend.or(error_backend),
            provider_id = self.provider_id.as_deref(),
            model_id = self.model_id.as_deref(),
            config_revision = self.config_revision,
            prompt_tokens = self.usage.as_ref().map(|usage| usage.prompt_tokens),
            completion_tokens = self.usage.as_ref().map(|usage| usage.completion_tokens),
            total_tokens = self.usage.as_ref().map(|usage| usage.total_tokens),
            elapsed_ms = self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
            "Web Search terminal outcome"
        );
    }
}

#[async_trait]
pub trait SearchBackend: Send + Sync {
    fn kind(&self) -> WebSearchBackendKind;

    async fn run(&self, input: SearchBackendInput) -> Result<BackendOutput, WebSearchError>;
}

pub struct WebSearchEventStream {
    inner: Pin<Box<dyn Stream<Item = WebSearchEvent> + Send>>,
    cancellation: CancellationToken,
    terminal_seen: bool,
}

#[async_trait]
pub trait SearchRunAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        principal: &Principal,
        binding: &ResolvedWebSearchBackend,
    ) -> Result<(), WebSearchError>;
}

pub struct AllowSearchRun;

#[async_trait]
impl SearchRunAuthorizer for AllowSearchRun {
    async fn authorize(
        &self,
        _principal: &Principal,
        _binding: &ResolvedWebSearchBackend,
    ) -> Result<(), WebSearchError> {
        Ok(())
    }
}

impl Stream for WebSearchEventStream {
    type Item = WebSearchEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(event)) => {
                if event.is_terminal() {
                    self.terminal_seen = true;
                }
                Poll::Ready(Some(event))
            }
            other => other,
        }
    }
}

impl Drop for WebSearchEventStream {
    fn drop(&mut self) {
        if !self.terminal_seen {
            self.cancellation.cancel();
        }
    }
}

/// Executes one bounded, provider-neutral External Web Search run.
///
/// Calling [`WebSearchRunner::run`] is lazy: work starts only when the
/// returned stream is polled, and dropping it before a terminal event cancels
/// the request-bound run.
#[derive(Clone)]
pub struct WebSearchRunner {
    config: Arc<dyn WebSearchConfigStore>,
    turns: Arc<dyn TurnChainStore>,
    backend: Arc<dyn SearchBackend>,
    authorizer: Arc<dyn SearchRunAuthorizer>,
}

impl WebSearchRunner {
    pub fn new(
        config: Arc<dyn WebSearchConfigStore>,
        turns: Arc<dyn TurnChainStore>,
        backend: Arc<dyn SearchBackend>,
        authorizer: Arc<dyn SearchRunAuthorizer>,
    ) -> Self {
        Self {
            config,
            turns,
            backend,
            authorizer,
        }
    }

    /// 判断 `id` 对 `principal` 是否是可见且未过期的 Web Search 节点。
    ///
    /// Hook 只改写续接 Web Search 轮的参数，媒体轮、不存在或已过期的节点
    /// 都不属于搜索轮；存储错误同样按“不是搜索轮”处理，真正的失败由
    /// 随后执行的平台工具报告。
    pub async fn is_search_turn(&self, principal: &Principal, id: &SearchTurnId) -> bool {
        matches!(
            self.turns.node_kind(principal, id).await,
            Ok(TurnNodeKind::WebSearch)
        )
    }

    /// Starts a lazy Web Search event stream.
    ///
    /// The input requires an authenticated API-key [`Principal`], a non-empty
    /// query of at most 64 KiB in UTF-8, and an explicit deadline. External
    /// Search does not support continuing a previous turn. The stream ends in
    /// exactly one `Completed` or `Failed` event. Completed results carry a
    /// stable turn ID and the backend's Search Report; failures do not commit a
    /// turn.
    pub fn run(&self, input: WebSearchInput) -> WebSearchEventStream {
        let cancellation = input.cancellation.clone();
        let runner = self.clone();
        let (events, receiver) = mpsc::channel(32);
        let driver = stream::once(async move {
            let terminal = match runner.execute(input, &events).await {
                Ok(result) => WebSearchEvent::Completed(result),
                Err(error) => WebSearchEvent::Failed(error),
            };
            let _ = events.send(terminal).await;
            None::<WebSearchEvent>
        })
        .filter_map(futures::future::ready);
        WebSearchEventStream {
            inner: Box::pin(stream::select(ReceiverStream::new(receiver), driver)),
            cancellation,
            terminal_seen: false,
        }
    }

    async fn execute(
        &self,
        input: WebSearchInput,
        events: &mpsc::Sender<WebSearchEvent>,
    ) -> Result<WebSearchResult, WebSearchError> {
        let mut audit = SearchAudit::new(&input);
        let result = self.execute_inner(input, events, &mut audit).await;
        audit.emit(&result);
        result
    }

    async fn await_stage<T, E, F, M>(
        &self,
        input: &WebSearchInput,
        binding: &ResolvedWebSearchBackend,
        deadline: Instant,
        events: &mpsc::Sender<WebSearchEvent>,
        future: F,
        map_error: M,
    ) -> Result<T, WebSearchError>
    where
        F: Future<Output = Result<T, E>>,
        M: FnOnce(E) -> WebSearchError,
    {
        let authorization = self.authorizer.authorize(&input.principal, binding);
        tokio::pin!(authorization);
        tokio::select! {
            _ = events.closed() => {
                input.cancellation.cancel();
                return Err(WebSearchError::new("cancelled", "Web Search consumer disconnected"));
            }
            _ = input.cancellation.cancelled() => {
                return Err(WebSearchError::new("cancelled", "Web Search was cancelled"));
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                input.cancellation.cancel();
                return Err(WebSearchError::new("deadline_exceeded", "Web Search deadline exceeded"));
            }
            authorization = &mut authorization => authorization?,
        }

        let mut revalidation = tokio::time::interval(Duration::from_secs(1));
        revalidation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        revalidation.tick().await;
        tokio::pin!(future);
        let result = loop {
            tokio::select! {
                _ = events.closed() => {
                    input.cancellation.cancel();
                    return Err(WebSearchError::new("cancelled", "Web Search consumer disconnected"));
                }
                _ = input.cancellation.cancelled() => {
                    return Err(WebSearchError::new("cancelled", "Web Search was cancelled"));
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    input.cancellation.cancel();
                    return Err(WebSearchError::new("deadline_exceeded", "Web Search deadline exceeded"));
                }
                authorization = async {
                    revalidation.tick().await;
                    self.authorizer.authorize(&input.principal, binding).await
                } => {
                    authorization?;
                }
                result = &mut future => break result,
            }
        };
        result.map_err(map_error)
    }

    async fn execute_inner(
        &self,
        mut input: WebSearchInput,
        events: &mpsc::Sender<WebSearchEvent>,
        audit: &mut SearchAudit,
    ) -> Result<WebSearchResult, WebSearchError> {
        input.query = input.query.trim().to_owned();
        if input.query.is_empty() || input.query.len() > MAX_QUERY_BYTES {
            return Err(WebSearchError::new(
                "invalid_input",
                "Web Search query must contain between 1 byte and 64 KiB",
            ));
        }

        if let Some(parent) = input.previous_turn_id.as_ref() {
            self.turns
                .materialize(&input.principal, TurnNodeKind::WebSearch, parent)
                .await
                .map_err(|_| {
                    WebSearchError::new("turn_unavailable", "Previous Search Turn is unavailable")
                })?;
            return Err(WebSearchError::backend(
                WebSearchBackendKind::External,
                "continuation_unsupported",
                "External Search reports cannot be continued; start a new search",
            ));
        }

        let current_config = self.config.load_for_principal(&input.principal).await?;
        let current_binding = resolve_enabled_config(&current_config)?;
        let snapshot = SearchSnapshot {
            backend: current_binding,
            config_revision: current_config.revision,
        };
        let policy = normalize_policy(input.policy.clone().unwrap_or_default())?;
        self.authorizer
            .authorize(&input.principal, &snapshot.backend)
            .await?;
        let turn_id = SearchTurnId::web_search();
        audit.bind(&turn_id, &snapshot);
        send_event(
            events,
            WebSearchEvent::RunStarted {
                turn_id: turn_id.clone(),
            },
        )
        .await?;
        send_event(
            events,
            WebSearchEvent::Progress {
                call_id: turn_id.to_string(),
                phase: WebSearchPhase::Started,
                ordinal: 1,
            },
        )
        .await?;

        let started_at = Instant::now();
        let deadline = input.deadline;
        if self.backend.kind() != snapshot.backend.kind() {
            return Err(WebSearchError::new(
                "backend_unavailable",
                "Configured Search Backend is unavailable",
            ));
        }
        send_event(
            events,
            WebSearchEvent::Progress {
                call_id: turn_id.to_string(),
                phase: WebSearchPhase::Searching,
                ordinal: 2,
            },
        )
        .await?;
        let backend_input = SearchBackendInput {
            turn_id: turn_id.clone(),
            principal: input.principal.clone(),
            query: input.query.clone(),
            policy: policy.clone(),
            binding: snapshot.backend.clone(),
            cancellation: input.cancellation.clone(),
            deadline,
        };
        let output = self
            .await_stage(
                &input,
                &snapshot.backend,
                deadline,
                events,
                self.backend.run(backend_input),
                |mut error| {
                    if error.backend.is_none() {
                        error.backend = Some(self.backend.kind());
                    }
                    error
                },
            )
            .await?;
        send_event(
            events,
            WebSearchEvent::Progress {
                call_id: turn_id.to_string(),
                phase: WebSearchPhase::Synthesizing,
                ordinal: 3,
            },
        )
        .await?;

        let BackendOutput {
            completion,
            report,
            usage,
            publication: _publication_guard,
            provider_id,
            upstream_model,
            target_id: _,
        } = output;
        audit.provider_id = provider_id;
        audit.model_id = upstream_model;

        let result = WebSearchResult {
            turn_id: turn_id.clone(),
            completion,
            report,
        };
        audit.usage = usage.clone();
        let payload = SearchTurnPayload {
            query: input.query.clone(),
            policy: policy.clone(),
            snapshot: snapshot.clone(),
            completion: result.completion,
            report: result.report.clone(),
            usage,
            elapsed_ms: started_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
        };
        let commit = self.turns.commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: turn_id,
            kind: TurnNodeKind::WebSearch,
            parent_id: None,
            principal: input.principal.clone(),
            payload_version: SEARCH_PAYLOAD_VERSION,
            payload: serde_json::to_value(&payload).map_err(|_| {
                WebSearchError::new("storage_failed", "Search Turn could not be encoded")
            })?,
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        });
        self.await_stage(&input, &snapshot.backend, deadline, events, commit, |_| {
            WebSearchError::new("storage_failed", "Search Turn could not be committed")
        })
        .await?;
        drop(_publication_guard);

        send_event(
            events,
            WebSearchEvent::Progress {
                call_id: result.turn_id.to_string(),
                phase: WebSearchPhase::Completed,
                ordinal: 4,
            },
        )
        .await?;
        Ok(result)
    }
}

async fn send_event(
    events: &mpsc::Sender<WebSearchEvent>,
    event: WebSearchEvent,
) -> Result<(), WebSearchError> {
    events
        .send(event)
        .await
        .map_err(|_| WebSearchError::new("cancelled", "Web Search consumer disconnected"))
}

fn normalize_policy(mut policy: WebSearchRunPolicy) -> Result<WebSearchRunPolicy, WebSearchError> {
    if policy.allowed_domains.len() > 20 {
        return Err(WebSearchError::new(
            "invalid_input",
            "Domain filters cannot contain more than 20 entries",
        ));
    }
    policy.allowed_domains = stravia_web_access_contract::normalize_domains(policy.allowed_domains)
        .map_err(|_| WebSearchError::new("invalid_input", "Invalid allowed domain policy"))?;
    Ok(policy)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SearchSnapshot {
    backend: ResolvedWebSearchBackend,
    config_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SearchTurnPayload {
    query: String,
    policy: WebSearchRunPolicy,
    snapshot: SearchSnapshot,
    completion: SearchCompletion,
    report: SearchReport,
    usage: Option<Usage>,
    elapsed_ms: u64,
}

#[derive(Deserialize)]
struct SearchTurnSourcesPayload {
    report: SearchReportSources,
}

#[derive(Deserialize)]
struct SearchReportSources {
    sources: Vec<SearchSource>,
}

/// 解析归属 `principal` 的 Search Turn 中第 `ordinal`（1-based）条来源的 URL。
///
/// 不存在、过期、不属于当前 Principal、不是搜索轮或序号越界统一返回
/// [`TurnUnavailable::Unavailable`]，不暴露存在性细节。
pub async fn resolve_search_source_url(
    turns: &dyn TurnChainStore,
    principal: &Principal,
    turn_id: &SearchTurnId,
    ordinal: u32,
) -> Result<String, TurnUnavailable> {
    if ordinal == 0 {
        return Err(TurnUnavailable::Unavailable);
    }
    let nodes = turns
        .materialize(principal, TurnNodeKind::WebSearch, turn_id)
        .await?;
    let node = nodes
        .into_iter()
        .last()
        .ok_or(TurnUnavailable::Unavailable)?;
    extract_search_source_url(node.payload, ordinal)
}

fn extract_search_source_url(
    payload: serde_json::Value,
    ordinal: u32,
) -> Result<String, TurnUnavailable> {
    let index = ordinal
        .checked_sub(1)
        .and_then(|idx| usize::try_from(idx).ok())
        .ok_or(TurnUnavailable::Unavailable)?;
    let parsed: SearchTurnSourcesPayload = serde_json::from_value(payload)
        .map_err(|error| TurnUnavailable::Decode(error.to_string()))?;
    let source = parsed
        .report
        .sources
        .into_iter()
        .nth(index)
        .ok_or(TurnUnavailable::Unavailable)?;
    let url = source.url.trim();
    if url.is_empty() {
        return Err(TurnUnavailable::Unavailable);
    }
    Ok(if url.len() == source.url.len() {
        source.url
    } else {
        url.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn extract_search_source_url_resolves_one_based_entries_and_tolerates_legacy_top_fields() {
        let payload = json!({
            "query": "news",
            "legacy_extra_field": true,
            "report": {
                "answer": "summary [stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa/sources/1]",
                "sources": [
                    {
                        "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa/sources/1",
                        "url": "https://example.com/first",
                        "title": "First"
                    },
                    {
                        "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa/sources/2",
                        "url": "https://example.com/second"
                    }
                ],
                "limitations": []
            }
        });
        assert_eq!(
            extract_search_source_url(payload.clone(), 1).unwrap(),
            "https://example.com/first"
        );
        assert_eq!(
            extract_search_source_url(payload.clone(), 2).unwrap(),
            "https://example.com/second"
        );
        assert_eq!(
            extract_search_source_url(payload.clone(), 0).unwrap_err(),
            TurnUnavailable::Unavailable
        );
        assert_eq!(
            extract_search_source_url(payload, 3).unwrap_err(),
            TurnUnavailable::Unavailable
        );
    }

    #[test]
    fn extract_search_source_url_rejects_blank_url_and_corrupt_payload() {
        let blank = json!({
            "report": {
                "sources": [
                    {
                        "path": "stravia://turns/aaaaaaaaaaaaaaaaaaaaaaaaaaaa/sources/1",
                        "url": "   "
                    }
                ]
            }
        });
        assert_eq!(
            extract_search_source_url(blank, 1).unwrap_err(),
            TurnUnavailable::Unavailable
        );
        assert!(matches!(
            extract_search_source_url(json!({"report": "bad"}), 1).unwrap_err(),
            TurnUnavailable::Decode(_)
        ));
    }
}
