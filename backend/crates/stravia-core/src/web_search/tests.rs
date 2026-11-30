use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use parking_lot::Mutex;

use crate::turn_chain::SqlTurnChainStore;
use stravia_runtime_contract::CancellationToken;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::turn_chain::{
    TurnChainStore, TurnCommit, TurnCommitError, TurnNode, TurnNodeId, TurnNodeKind,
    TurnUnavailable,
};

use stravia_web_search::{
    BackendOutput, MemoryWebSearchConfigStore, SearchBackend, SearchBackendInput, SearchCompletion,
    SearchReport, SearchReportValidator, SearchSource, SearchTurnId, WebSearchBackendDraft,
    WebSearchBackendKind, WebSearchConfig, WebSearchEvent, WebSearchInput, WebSearchRunPolicy,
    WebSearchRunner,
};

#[tokio::test]
async fn report_rejects_foreign_malformed_and_legacy_source_references() {
    let turn_id = SearchTurnId::new("abcdefghijklmnopqrstuvwxyzab");

    for (source_id, answer) in [
        (
            "stravia://turns/bcdefghijklmnopqrstuvwxyzabc/sources/1",
            "A claim [stravia://turns/bcdefghijklmnopqrstuvwxyzabc/sources/1]",
        ),
        (
            "stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/not-an-ordinal",
            "A claim [stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/not-an-ordinal]",
        ),
        (
            "source-abcdefghijklmnopqrstuvwxyzab-1",
            "A claim [source-abcdefghijklmnopqrstuvwxyzab-1]",
        ),
        (
            "stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/1",
            "A claim [stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/2]",
        ),
    ] {
        let report = SearchReport {
            answer: answer.into(),
            sources: vec![SearchSource {
                path: source_id.into(),
                url: "https://8.8.8.8/verified".into(),
                title: Some("Verified".into()),
            }],
            limitations: vec![],
        };

        let error = SearchReportValidator
            .validate(&turn_id, report, &[])
            .await
            .expect_err("noncanonical or mismatched Source references must be rejected");
        assert_eq!(error.code, "invalid_marker");
    }
}

#[test]
fn provenance_rejects_non_public_single_label_hosts() {
    let error = stravia_web_search::normalize_public_url("https://intranet/path")
        .expect_err("single-label host is not public");

    assert_eq!(error.code, "invalid_source_url");
}

#[tokio::test]
async fn report_rejects_an_oversized_source_title() {
    let turn_id = SearchTurnId::new("cdefghijklmnopqrstuvwxyzabcd");
    let report = SearchReport {
        answer: "A claim [stravia://turns/cdefghijklmnopqrstuvwxyzabcd/sources/1]".into(),
        sources: vec![SearchSource {
            path: "stravia://turns/cdefghijklmnopqrstuvwxyzabcd/sources/1".into(),
            url: "https://8.8.8.8/search".into(),
            title: Some("x".repeat(2 * 1024 + 1)),
        }],
        limitations: vec![],
    };

    let error = SearchReportValidator
        .validate(&turn_id, report, &[])
        .await
        .expect_err("oversized title must be rejected");

    assert_eq!(error.code, "invalid_report");
}

#[tokio::test]
async fn report_rejects_a_source_outside_the_allowed_domains() {
    let turn_id = SearchTurnId::new("defghijklmnopqrstuvwxyzabcde");
    let report = SearchReport {
        answer: "A claim [stravia://turns/defghijklmnopqrstuvwxyzabcde/sources/1]".into(),
        sources: vec![SearchSource {
            path: "stravia://turns/defghijklmnopqrstuvwxyzabcde/sources/1".into(),
            url: "https://8.8.8.8/search".into(),
            title: Some("Verified".into()),
        }],
        limitations: vec![],
    };

    let error = SearchReportValidator
        .validate(&turn_id, report, &["8.8.4.4".to_owned()])
        .await
        .expect_err("External sources must respect allowed domains");
    assert_eq!(error.code, "source_outside_allowed_domains");
}

#[tokio::test]
async fn report_accepts_sources_matching_the_allowed_domains() {
    let turn_id = SearchTurnId::new("efghijklmnopqrstuvwxyzabcdef");
    let report = SearchReport {
        answer: "A claim [stravia://turns/efghijklmnopqrstuvwxyzabcdef/sources/1]".into(),
        sources: vec![SearchSource {
            path: "stravia://turns/efghijklmnopqrstuvwxyzabcdef/sources/1".into(),
            url: "https://8.8.8.8/search".into(),
            title: Some("Verified".into()),
        }],
        limitations: vec![],
    };

    let validated = SearchReportValidator
        .validate(&turn_id, report, &["8.8.8.8".to_owned()])
        .await
        .expect("a source on an allowed host is accepted");

    assert_eq!(validated.sources[0].url, "https://8.8.8.8/search");
}

struct CountingBackend {
    calls: AtomicUsize,
    delay: Duration,
    inputs: Mutex<Vec<SearchBackendInput>>,
}

impl CountingBackend {
    fn external() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            inputs: Mutex::new(Vec::new()),
        }
    }

    fn delayed_external(delay: Duration) -> Self {
        Self {
            delay,
            ..Self::external()
        }
    }
}

#[async_trait]
impl SearchBackend for CountingBackend {
    fn kind(&self) -> WebSearchBackendKind {
        WebSearchBackendKind::External
    }

    async fn run(
        &self,
        input: SearchBackendInput,
    ) -> Result<BackendOutput, stravia_web_search::WebSearchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inputs.lock().push(input.clone());
        tokio::time::sleep(self.delay).await;
        let path = format!("stravia://turns/{}/sources/1", input.turn_id);
        let source_url = match input.policy.allowed_domains.first() {
            Some(domain) => format!("https://{domain}/search"),
            None => "https://8.8.8.8/search".to_owned(),
        };
        Ok(BackendOutput {
            completion: SearchCompletion::Complete,
            report: SearchReport {
                answer: format!("Verified claim [{path}]"),
                sources: vec![SearchSource {
                    path,
                    url: source_url,
                    title: Some("Verified".into()),
                }],
                limitations: vec![],
            },
            usage: Some(Default::default()),
            publication: None,
            provider_id: None,
            upstream_model: None,
            target_id: None,
        })
    }
}

fn enabled_external_config() -> WebSearchConfig {
    WebSearchConfig {
        revision: 7,
        enabled: true,
        backend: Some(WebSearchBackendDraft::External {
            route_id: Some("external-search".into()),
        }),
        updated_at: "2026-08-11T00:00:00Z".into(),
    }
}

async fn completed(
    stream: stravia_web_search::WebSearchEventStream,
) -> stravia_web_search::WebSearchResult {
    let events = stream.collect::<Vec<_>>().await;
    events
        .into_iter()
        .find_map(|event| match event {
            WebSearchEvent::Completed(result) => Some(result),
            _ => None,
        })
        .expect("completed Search result")
}

#[tokio::test]
async fn disabled_search_rejects_new_runs_without_calling_backend() {
    let external = Arc::new(CountingBackend::external());
    let config = WebSearchConfig {
        enabled: false,
        ..enabled_external_config()
    };
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(config)),
        Arc::new(crate::turn_chain::test_store().await),
        external.clone(),
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let events = runner
        .run(WebSearchInput {
            principal: Principal::new("owner"),
            query: "Search a verified claim".into(),
            previous_turn_id: None,
            policy: None,
            cancellation: CancellationToken::new(),
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .collect::<Vec<_>>()
        .await;

    assert!(
        matches!(events.last(), Some(WebSearchEvent::Failed(error)) if error.code == "disabled")
    );
    assert_eq!(external.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runner_is_lazy_and_drop_cancels_the_request_owned_run() {
    let backend = Arc::new(CountingBackend::external());
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        Arc::new(crate::turn_chain::test_store().await),
        backend.clone(),
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let cancellation = CancellationToken::new();
    let stream = runner.run(WebSearchInput {
        principal: Principal::new("owner"),
        query: "Search a verified claim".into(),
        previous_turn_id: None,
        policy: None,
        cancellation: cancellation.clone(),
        deadline: Instant::now() + Duration::from_secs(30),
    });

    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    drop(stream);

    assert!(cancellation.is_cancelled());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runner_emits_one_terminal_result_and_commits_the_search_turn() {
    let backend = Arc::new(CountingBackend::external());
    let turns = Arc::new(crate::turn_chain::test_store().await);
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        turns.clone(),
        backend,
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let mut stream = runner.run(WebSearchInput {
        principal: Principal::new("owner"),
        query: "Search a verified claim".into(),
        previous_turn_id: None,
        policy: None,
        cancellation: CancellationToken::new(),
        deadline: Instant::now() + Duration::from_secs(30),
    });

    let mut terminal = None;
    let mut terminal_count = 0;
    while let Some(event) = stream.next().await {
        if event.is_terminal() {
            terminal_count += 1;
            terminal = Some(event);
        }
    }

    assert_eq!(terminal_count, 1);
    let WebSearchEvent::Completed(result) = terminal.expect("terminal event") else {
        panic!("expected completed Search");
    };
    let chain = turns
        .materialize(&Principal::new("owner"), TurnNodeKind::WebSearch, &result.turn_id)
        .await
        .expect("committed Search Turn");
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].payload["query"], "Search a verified claim");
    assert_eq!(result.report.sources[0].url, "https://8.8.8.8/search");
    assert_eq!(result.report.sources[0].title.as_deref(), Some("Verified"));
    assert!(
        result
            .report
            .answer
            .contains(&format!("[{}/sources/1]", result.turn_id.reference()))
    );
}

#[tokio::test]
async fn external_uses_the_request_deadline() {
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        Arc::new(crate::turn_chain::test_store().await),
        Arc::new(CountingBackend::delayed_external(Duration::from_millis(20))),
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );

    let result = completed(runner.run(WebSearchInput {
        principal: Principal::new("owner"),
        query: "Verify a claim".into(),
        previous_turn_id: None,
        policy: Some(WebSearchRunPolicy {
            allowed_domains: vec!["8.8.8.8.".into()],
        }),
        cancellation: CancellationToken::new(),
        deadline: Instant::now() + Duration::from_secs(1),
    }))
    .await;

    assert_eq!(result.completion, SearchCompletion::Complete);
}

#[tokio::test]
async fn continuation_rejects_foreign_turns_as_unavailable_and_owned_turns_as_unsupported() {
    let backend = Arc::new(CountingBackend::external());
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        Arc::new(crate::turn_chain::test_store().await),
        backend.clone(),
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let root = completed(runner.run(WebSearchInput {
        principal: Principal::new("owner"),
        query: "Owner root".into(),
        previous_turn_id: None,
        policy: None,
        cancellation: CancellationToken::new(),
        deadline: Instant::now() + Duration::from_secs(30),
    }))
    .await;

    let foreign_events = runner
        .run(WebSearchInput {
            principal: Principal::new("other-owner"),
            query: "Foreign continuation".into(),
            previous_turn_id: Some(root.turn_id.clone()),
            policy: None,
            cancellation: CancellationToken::new(),
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .collect::<Vec<_>>()
        .await;
    let foreign_error = foreign_events
        .into_iter()
        .find_map(|event| match event {
            WebSearchEvent::Failed(error) => Some(error),
            _ => None,
        })
        .expect("foreign continuation failure");
    assert_eq!(foreign_error.code, "turn_unavailable");

    let owned_events = runner
        .run(WebSearchInput {
            principal: Principal::new("owner"),
            query: "Owned continuation".into(),
            previous_turn_id: Some(root.turn_id),
            policy: None,
            cancellation: CancellationToken::new(),
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .collect::<Vec<_>>()
        .await;
    let owned_error = owned_events
        .into_iter()
        .find_map(|event| match event {
            WebSearchEvent::Failed(error) => Some(error),
            _ => None,
        })
        .expect("owned continuation failure");
    assert_eq!(owned_error.code, "continuation_unsupported");
    assert_eq!(owned_error.backend, Some(WebSearchBackendKind::External));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

struct FailingBackend;

#[async_trait]
impl SearchBackend for FailingBackend {
    fn kind(&self) -> WebSearchBackendKind {
        WebSearchBackendKind::External
    }

    async fn run(
        &self,
        _input: SearchBackendInput,
    ) -> Result<BackendOutput, stravia_web_search::WebSearchError> {
        Err(stravia_web_search::WebSearchError::backend(
            WebSearchBackendKind::External,
            "upstream_failed",
            "External Search execution failed",
        ))
    }
}

#[tokio::test]
async fn backend_failure_does_not_commit_a_search_turn() {
    let turns = Arc::new(crate::turn_chain::test_store().await);
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        turns.clone(),
        Arc::new(FailingBackend),
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let principal = Principal::new("owner");
    let events = runner
        .run(WebSearchInput {
            principal: principal.clone(),
            query: "Upstream search failure".into(),
            previous_turn_id: None,
            policy: None,
            cancellation: CancellationToken::new(),
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .collect::<Vec<_>>()
        .await;
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            WebSearchEvent::RunStarted { turn_id } => Some(turn_id.clone()),
            _ => None,
        })
        .expect("started turn");
    let error = events
        .iter()
        .find_map(|event| match event {
            WebSearchEvent::Failed(error) => Some(error),
            _ => None,
        })
        .expect("backend failure");

    assert_eq!(error.backend, Some(WebSearchBackendKind::External));
    assert_eq!(error.code, "upstream_failed");
    assert!(
        turns
            .materialize(&principal, TurnNodeKind::WebSearch, &turn_id)
            .await
            .is_err()
    );
}

struct PendingBackend;

#[async_trait]
impl SearchBackend for PendingBackend {
    fn kind(&self) -> WebSearchBackendKind {
        WebSearchBackendKind::External
    }

    async fn run(
        &self,
        _input: SearchBackendInput,
    ) -> Result<BackendOutput, stravia_web_search::WebSearchError> {
        futures::future::pending().await
    }
}

struct RevokingAuthorizer {
    calls: AtomicUsize,
}

#[async_trait]
impl stravia_web_search::SearchRunAuthorizer for RevokingAuthorizer {
    async fn authorize(
        &self,
        _principal: &Principal,
        _binding: &stravia_web_search::ResolvedWebSearchBackend,
    ) -> Result<(), stravia_web_search::WebSearchError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(stravia_web_search::WebSearchError::new(
                "authorization_failed",
                "Web Search authorization failed",
            ))
        }
    }
}

fn pending_runner(
    turns: Arc<SqlTurnChainStore>,
    authorizer: Arc<dyn stravia_web_search::SearchRunAuthorizer>,
) -> WebSearchRunner {
    WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        turns,
        Arc::new(PendingBackend),
        Arc::new(SearchReportValidator),
        authorizer,
    )
}

#[tokio::test]
async fn in_progress_search_observes_authorization_revocation() {
    let runner = pending_runner(
        Arc::new(crate::turn_chain::test_store().await),
        Arc::new(RevokingAuthorizer {
            calls: AtomicUsize::new(0),
        }),
    );
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        runner
            .run(WebSearchInput {
                principal: Principal::new("owner"),
                query: "Search until revoked".into(),
                previous_turn_id: None,
                policy: None,
                cancellation: CancellationToken::new(),
                deadline: Instant::now() + Duration::from_secs(30),
            })
            .collect::<Vec<_>>(),
    )
    .await
    .expect("authorization is revalidated while the backend is running");

    assert!(matches!(
        events.last(),
        Some(WebSearchEvent::Failed(error)) if error.code == "authorization_failed"
    ));
}

struct BlockingCommitStore {
    inner: SqlTurnChainStore,
    entered: tokio::sync::Notify,
}

#[async_trait]
impl TurnChainStore for BlockingCommitStore {
    async fn redaction_references(
        &self,
        principal: &Principal,
        id: &TurnNodeId,
    ) -> Result<Vec<String>, TurnUnavailable> {
        self.inner.redaction_references(principal, id).await
    }

    async fn materialize(
        &self,
        principal: &Principal,
        kind: TurnNodeKind,
        id: &TurnNodeId,
    ) -> Result<Vec<TurnNode>, TurnUnavailable> {
        self.inner.materialize(principal, kind, id).await
    }

    async fn commit(&self, _commit: TurnCommit) -> Result<TurnNodeId, TurnCommitError> {
        self.entered.notify_waiters();
        futures::future::pending().await
    }

    async fn sweep_history(&self, now: i64) -> Result<u64, TurnUnavailable> {
        self.inner.sweep_history(now).await
    }
}

#[tokio::test]
async fn cancellation_while_committing_does_not_create_a_search_turn() {
    let turns = Arc::new(BlockingCommitStore {
        inner: crate::turn_chain::test_store().await,
        entered: tokio::sync::Notify::new(),
    });
    let backend = Arc::new(CountingBackend::external());
    let runner = WebSearchRunner::new(
        Arc::new(MemoryWebSearchConfigStore::new(enabled_external_config())),
        turns.clone(),
        backend,
        Arc::new(SearchReportValidator),
        Arc::new(stravia_web_search::AllowSearchRun),
    );
    let cancellation = CancellationToken::new();
    let entered = turns.entered.notified();
    let events = tokio::spawn(
        runner
            .run(WebSearchInput {
                principal: Principal::new("owner"),
                query: "Cancel during commit".into(),
                previous_turn_id: None,
                policy: None,
                cancellation: cancellation.clone(),
                deadline: Instant::now() + Duration::from_secs(30),
            })
            .collect::<Vec<_>>(),
    );
    entered.await;
    cancellation.cancel();
    let events = events.await.expect("Search stream task");

    assert!(matches!(
        events.last(),
        Some(WebSearchEvent::Failed(error)) if error.code == "cancelled"
    ));
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            WebSearchEvent::RunStarted { turn_id } => Some(turn_id),
            _ => None,
        })
        .expect("started Search Turn");
    assert!(
        turns
            .inner
            .materialize(&Principal::new("owner"), TurnNodeKind::WebSearch, turn_id)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn explicit_cancellation_emits_one_failure_and_does_not_commit() {
    let turns = Arc::new(crate::turn_chain::test_store().await);
    let runner = pending_runner(turns.clone(), Arc::new(stravia_web_search::AllowSearchRun));
    let principal = Principal::new("owner");
    let cancellation = CancellationToken::new();
    let mut stream = runner.run(WebSearchInput {
        principal: principal.clone(),
        query: "Cancel this run".into(),
        previous_turn_id: None,
        policy: None,
        cancellation: cancellation.clone(),
        deadline: Instant::now() + Duration::from_secs(30),
    });
    let turn_id = loop {
        match stream.next().await.expect("run event") {
            WebSearchEvent::RunStarted { turn_id } => break turn_id,
            _ => continue,
        }
    };
    cancellation.cancel();
    let events = stream.collect::<Vec<_>>().await;
    let failures = events
        .iter()
        .filter_map(|event| match event {
            WebSearchEvent::Failed(error) => Some(error),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].code, "cancelled");
    assert!(
        turns
            .materialize(&principal, TurnNodeKind::WebSearch, &turn_id)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn expired_deadline_emits_failure_without_committing() {
    let turns = Arc::new(crate::turn_chain::test_store().await);
    let runner = pending_runner(turns.clone(), Arc::new(stravia_web_search::AllowSearchRun));
    let principal = Principal::new("owner");
    let events = runner
        .run(WebSearchInput {
            principal: principal.clone(),
            query: "Run out of time".into(),
            previous_turn_id: None,
            policy: None,
            cancellation: CancellationToken::new(),
            deadline: Instant::now(),
        })
        .collect::<Vec<_>>()
        .await;
    let turn_id = events
        .iter()
        .find_map(|event| match event {
            WebSearchEvent::RunStarted { turn_id } => Some(turn_id),
            _ => None,
        })
        .expect("started turn");
    let error = events
        .iter()
        .find_map(|event| match event {
            WebSearchEvent::Failed(error) => Some(error),
            _ => None,
        })
        .expect("deadline failure");

    assert_eq!(error.code, "deadline_exceeded");
    assert!(
        turns
            .materialize(&principal, TurnNodeKind::WebSearch, turn_id)
            .await
            .is_err()
    );
}
