use super::*;
use crate::mcp::read::{ReadTool, SearchReadHandler};
use std::{future::Future, pin::Pin};
use stravia_runtime_contract::{
    CancellationToken,
    hook::{PlatformToolError, PlatformToolOutput, ToolExecutionContext},
};

struct ControlledSearch {
    calls: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    fail: bool,
}

#[async_trait]
impl SearchReadHandler for ControlledSearch {
    async fn search(
        &self,
        request: stravia_web_search::PublicSearchRequest,
        _context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        assert_eq!(request.query, "controlled evidence");
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        if self.fail {
            return Err(PlatformToolError::new(
                "controlled search failed after acceptance",
            ));
        }
        Ok(PlatformToolOutput::ok(json!({
            "path":"stravia://turns/abcdefghijklmnopqrstuvwxyzab",
            "completion":"complete",
            "report":{
                "answer":"The controlled evidence confirms the result.",
                "sources":[{"path":"stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/1","url":"https://example.org/evidence","title":"Controlled evidence"}],
                "limitations":["Only the controlled source was inspected."]
            }
        })))
    }
}

async fn fixture(fail: bool) -> (TestApp, ReadTool, Arc<ControlledSearch>) {
    let app = test_app().await;
    stravia_web_search::SettingsWebSearchConfigStore::new(Arc::new(
        crate::web_search::host::SearchSettings(app.gateway.storage.clone()),
    ))
    .save(&stravia_web_search::WebSearchConfig {
        revision: 1,
        enabled: true,
        backend: None,
        updated_at: "2026-10-17T00:00:00Z".into(),
    })
    .await
    .unwrap();
    let upstream = Arc::new(ControlledSearch {
        calls: Arc::new(AtomicUsize::new(0)),
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        fail,
    });
    let reader = ReadTool::with_search_handler(&app.gateway, upstream.clone());
    (app, reader, upstream)
}

async fn read(reader: &ReadTool, owner: &str, path: &str) -> McpToolOutput {
    read_input(reader, owner, json!({"path":path})).await
}

async fn read_waiting(reader: &ReadTool, owner: &str, path: &str, wait: u64) -> McpToolOutput {
    read_input(reader, owner, json!({"path":path,"body":{"wait":wait}})).await
}

async fn read_input(reader: &ReadTool, owner: &str, input: serde_json::Value) -> McpToolOutput {
    McpTool::call(reader, input, &McpContext::new(owner.into()))
        .await
        .unwrap()
}

async fn background(reader: &ReadTool, owner: &str, upstream: &ControlledSearch) -> String {
    let reader = reader.clone();
    let owner = owner.to_owned();
    let call = tokio::spawn(async move {
        read_input(
            &reader,
            &owner,
            json!({"path":"stravia://search","body":{"question":"controlled evidence"}}),
        )
        .await
    });
    upstream.entered.notified().await;
    // Acceptance is the barrier: setup and upstream admission run on real time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    // Handoff persists through SQL; never await that I/O with auto-advance enabled.
    tokio::time::resume();
    let output = call.await.unwrap();
    assert!(!output.is_error, "{:?}", output.structured_content);
    assert_eq!(output.structured_content["status"], "running");
    let path = output.structured_content["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(path.starts_with("stravia://tool-executions/"));
    path
}

async fn assert_pending<F: Future>(future: std::pin::Pin<&mut F>, phase: &str)
where
    F::Output: std::fmt::Debug,
{
    let mut future = future;
    std::future::poll_fn(|cx| {
        let result = future.as_mut().poll(cx);
        assert!(result.is_pending(), "{phase}: {result:?}");
        std::task::Poll::Ready(())
    })
    .await;
}

async fn registered_query<F: Future>(future: F) -> Pin<Box<impl Future<Output = F::Output>>>
where
    F::Output: std::fmt::Debug,
{
    let registered = Arc::new(tokio::sync::Notify::new());
    let mut future =
        Box::pin(crate::tool_execution::QUERY_WAITING.scope(registered.clone(), future));
    tokio::select! {
        output = future.as_mut() => panic!("query completed before waiting: {output:?}"),
        _ = registered.notified() => {}
    }
    future
}

#[tokio::test]
async fn native_query_without_basic_read_delivers_results_after_the_sync_window() {
    use crate::hook::tool::PlatformToolRegistry;
    use crate::tool_execution::{ExecutionSource, scope_execution};
    use stravia_runtime_contract::{
        Principal,
        hook::{DEFAULT_PLATFORM_TOOL_SYNC_WAIT, ReadExposureScope, ToolId},
    };

    let (app, reader, upstream) = fixture(false).await;
    let registry = PlatformToolRegistry::new(vec![Arc::new(reader)]).unwrap();
    let tool_id = ToolId::new(crate::mcp::read::TOOL_ID);
    let search = scope_execution(
        tokio::time::Instant::now() - DEFAULT_PLATFORM_TOOL_SYNC_WAIT,
        std::time::Instant::now() + Duration::from_secs(60),
        registry.execute(
            &app.gateway,
            &tool_id,
            "native-query".into(),
            json!({"path":"stravia://search","body":{"question":"controlled evidence"}}),
            ToolExecutionContext {
                request_id: "request".into(),
                run_id: "run".into(),
                interaction_id: None,
                principal: Principal::new(app.key_id.clone()),
                read_scope: ReadExposureScope::QUERY_ONLY,
                generate_scope: Default::default(),
                cancellation: CancellationToken::new(),
                progress: None,
            },
            ExecutionSource::InferenceRun {
                run_id: "run".into(),
                published_cancellation: CancellationToken::new(),
            },
        ),
    );
    let (output, ()) = tokio::join!(search, async {
        upstream.entered.notified().await;
        upstream.release.notify_one();
    });
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    assert!(
        output
            .result
            .content
            .to_string()
            .contains("controlled evidence confirms")
    );
}

#[tokio::test]
async fn history_reads_never_publish_execution_references_after_the_sync_window() {
    use crate::hook::tool::PlatformToolRegistry;
    use crate::tool_execution::{ExecutionSource, scope_execution};
    use stravia_runtime_contract::{
        Principal,
        hook::{DEFAULT_PLATFORM_TOOL_SYNC_WAIT, ReadExposureScope, ToolId},
    };

    let mut app = test_app().await;
    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                history_recall_enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let pool = crate::test_support::migrated_sqlite_pool_unleased()
        .await
        .unwrap();
    app.gateway.history_markers = Arc::new(crate::history_marker::SqlHistoryMarkerStore::sqlite(
        pool.clone(),
    ));
    let reader = ReadTool::new(&app.gateway);
    let path = "stravia://history/";
    let accepted = tokio::time::Instant::now() - DEFAULT_PLATFORM_TOOL_SYNC_WAIT;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mcp = scope_execution(accepted, deadline, read(&reader, &app.key_id, path)).await;
    assert_eq!(mcp.structured_content["read_path"], path);

    let registry = PlatformToolRegistry::new(vec![Arc::new(reader)]).unwrap();
    let inference = scope_execution(
        accepted,
        deadline,
        registry.execute(
            &app.gateway,
            &ToolId::new(crate::mcp::read::TOOL_ID),
            "history-call".into(),
            json!({"path":path,"body":{"question":"deploy"}}),
            ToolExecutionContext {
                request_id: "request".into(),
                run_id: "run".into(),
                interaction_id: None,
                principal: Principal::new(app.key_id.clone()),
                read_scope: ReadExposureScope::FULL,
                generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
                cancellation: CancellationToken::new(),
                progress: None,
            },
            ExecutionSource::InferenceRun {
                run_id: "run".into(),
                published_cancellation: CancellationToken::new(),
            },
        ),
    )
    .await;
    assert_eq!(inference.result.content["read_path"], path);
    // 即使快速完成赢过交接，也不应留下可查询的执行记录。
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM public_tool_executions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn search_queries_wait_independently_and_preserve_the_original_report() {
    let (app, reader, upstream) = fixture(false).await;
    let path = background(&reader, &app.key_id, &upstream).await;
    let immediate = read(&reader, &app.key_id, &path).await;
    assert_eq!(immediate.structured_content["status"], "running");
    let zero = read_waiting(&reader, &app.key_id, &path, 0).await;
    assert_eq!(zero.structured_content, immediate.structured_content);

    let short = registered_query(read_waiting(&reader, &app.key_id, &path, 7)).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(7)).await;
    tokio::time::resume();
    let expired = short.await;
    assert!(!expired.is_error);
    assert_eq!(expired.structured_content, immediate.structured_content);

    let cancellation = CancellationToken::new();
    let cancelled_context = McpContext::new(app.key_id.clone()).for_call(
        cancellation.clone(),
        std::time::Instant::now() + Duration::from_secs(900),
    );
    let cancelled = registered_query(McpTool::call(
        &reader,
        json!({"path":path,"body":{"wait":120}}),
        &cancelled_context,
    ))
    .await;
    let mut survivor = registered_query(read_waiting(&reader, &app.key_id, &path, 120)).await;
    cancellation.cancel();
    assert!(cancelled.await.unwrap().is_error);
    // A >60-second query must not itself hand off or reset the original deadline.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    assert_pending(survivor.as_mut(), "surviving query after time advance").await;
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    upstream.release.notify_one();
    let completed = survivor.await;
    assert!(!completed.is_error, "{:?}", completed.structured_content);
    assert_eq!(completed.structured_content["path"], path);
    assert_eq!(completed.structured_content["status"], "completed");
    let result = &completed.structured_content["result"];
    assert!(result.get("report").is_some());
    assert!(
        result.get("status").is_none(),
        "no nested execution wrapper"
    );
    let repeated = read(&reader, &app.key_id, &path).await;
    assert_eq!(repeated.structured_content, completed.structured_content);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_background_search_is_a_successful_status_read_and_owner_is_not_disclosed() {
    let (app, reader, upstream) = fixture(true).await;
    let path = background(&reader, &app.key_id, &upstream).await;
    upstream.release.notify_one();
    let completed = read_waiting(&reader, &app.key_id, &path, 120).await;
    assert!(!completed.is_error);
    assert_eq!(completed.structured_content["status"], "failed");
    assert!(
        completed
            .structured_content
            .get("result")
            .is_none_or(Value::is_null)
    );
    assert!(
        completed.structured_content["error"]
            .to_string()
            .contains("controlled search failed after acceptance")
    );
    let other = app
        .gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "other reader".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .unwrap();
    let denied = read(&reader, &other.id, &path).await;
    let missing = read(
        &reader,
        &other.id,
        "stravia://tool-executions/abcdefghijklmnopqrstuvwxyzab",
    )
    .await;
    assert!(denied.is_error);
    assert!(missing.is_error);
    assert_eq!(denied.structured_content, missing.structured_content);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}
