use super::*;
use crate::public_tools::read::{ReadTool, SearchReadHandler};
use std::{future::Future, pin::Pin};
use stravia_runtime_contract::{
    CancellationToken,
    hook::{PlatformToolError, PlatformToolOutput, ToolExecutionContext},
};

#[tokio::test]
async fn cli_fetch_host_policy_precedes_counting_and_never_falls_back_to_key() {
    use crate::web_access::{
        PublicReadFetchPolicyDecision as Decision, PublicReadFetchPolicyHook as Policy,
        PublicReadFetchPolicyRequest as Request,
    };

    struct KeyOnly;
    #[async_trait]
    impl Policy for KeyOnly {
        async fn evaluate(&self, _: &Request<'_>) -> Decision {
            panic!("CLI must not enter the Key policy")
        }
    }

    struct AllowBuiltin(Decision);
    #[async_trait]
    impl Policy for AllowBuiltin {
        async fn evaluate(&self, _: &Request<'_>) -> Decision {
            panic!("CLI must not enter the Key policy")
        }

        async fn evaluate_cli(&self, _: &str, _: &str, _: &str) -> Decision {
            self.0.clone()
        }
    }

    let stage1 = Decision::Stage1Only {
        metadata: Default::default(),
    };
    let cases: [(Option<Arc<dyn Policy>>, bool); 5] = [
        (None, true),
        (Some(Arc::new(KeyOnly)), false),
        (Some(Arc::new(AllowBuiltin(stage1))), true),
        (Some(Arc::new(AllowBuiltin(Decision::default()))), true),
        (Some(Arc::new(read::tests::FetchProjects::default())), false),
    ];
    for (hook, allowed) in cases {
        let app = test_app_with_builder(Default::default(), |builder| match hook {
            Some(hook) => builder.public_read_fetch_policy_hook(hook),
            None => builder,
        })
        .await;
        read::tests::enable_web_search_gate(&app.gateway, true).await;
        let tools = app
            .gateway
            .authorize_tools(
                ToolContext::cli("owner".into(), "default".into()),
                "unified",
            )
            .await
            .unwrap();
        // 回环地址由内置抓取器拒绝；执行失败仍计一次，宿主拒绝则不得触发抓取。
        let result = tools
            .call(
                "StraviaRead",
                json!({"path":"http://127.0.0.1/"}),
                Default::default(),
            )
            .await;
        if allowed {
            assert!(result.unwrap().is_error);
        } else {
            assert_eq!(result.unwrap_err().code, "authorization_failed");
        }
        assert_eq!(
            app.gateway.instance_window_status().await.unwrap().total,
            i64::from(allowed)
        );
    }
}

#[tokio::test]
async fn invalid_project_media_binding_cannot_inherit_an_enabled_global_model() -> anyhow::Result<()>
{
    use stravia_media::MediaKind;
    let (app, _, calls) = media_test_app().await;
    let gw = &app.gateway;
    let mut project = gw
        .storage
        .auth()
        .unwrap()
        .find_project_by_id("default")
        .await?
        .unwrap();
    assert!(crate::media::cli_media_available(gw, &project, MediaKind::Image).await?);
    project.feature_overrides_json =
        json!({"media_understanding":{"image":{"mode":"override","config":{"enabled":"invalid"}}}});
    assert!(
        crate::media::cli_media_available(gw, &project, MediaKind::Image)
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn embedded_cli_window_rejection_matches_observation_without_http_scope() -> anyhow::Result<()>
{
    let app = test_app_with_config(crate::config::GatewayConfig {
        test_instance_window_mode: Some("enforce"),
        ..Default::default()
    })
    .await;
    let gw = &app.gateway;
    let tools = gw
        .authorize_tools(
            ToolContext::cli("owner".into(), "default".into()).with_cli_history(),
            "unified",
        )
        .await
        .unwrap();
    let pool = gw.sqlite_pool().unwrap();
    let mut tx = pool.begin_write().await?;
    sqlx::query("INSERT INTO instance_window_counts SELECT value, $1, 10000 FROM settings WHERE name='instance_id'")
        .bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await?;
    tx.commit().await?;
    let error = tools
        .call(
            "StraviaRead",
            json!({"path":"stravia://history/", "body":{"question":"query"}}),
            Default::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.cli_status(), http::StatusCode::TOO_MANY_REQUESTS);
    gw.observation.flush().await?;
    let (code, status): (String, i64) = sqlx::query_as(
        "SELECT code, status_code FROM rejected_request_observations WHERE ingress_protocol='cli'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(code, error.code);
    assert_eq!(status, i64::from(error.cli_status().as_u16()));
    Ok(())
}

#[tokio::test]
async fn cli_continuation_distinguishes_cancellation_from_an_invisible_turn() {
    let app = test_app().await;
    let input = json!({
        "path":stravia_runtime_contract::turn_chain::TurnNodeId::web_search().reference(),
        "body":{"question":"continue"}
    });
    for (cancelled, reason, status) in [(false, "read_failed", 200), (true, "cancelled", 503)] {
        let tools = app
            .gateway
            .authorize_tools(
                ToolContext::cli("owner".into(), "default".into()),
                "unified",
            )
            .await
            .unwrap();
        let token = CancellationToken::new();
        if cancelled {
            token.cancel();
        }
        let result = tools.call("StraviaRead", input.clone(), token).await;
        if cancelled {
            let error = result.unwrap_err();
            assert_eq!(error.code, reason);
            assert_eq!(error.cli_status().as_u16(), status);
        } else {
            let output = result.unwrap();
            assert!(output.is_error);
            assert_eq!(output.structured_content["error"]["code"], reason);
        }
        app.gateway.observation.flush().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rejected_request_observations WHERE code=? AND status_code=? AND ingress_protocol='cli'")
            .bind(reason).bind(i64::from(status)).fetch_one(app.gateway.sqlite_pool().unwrap()).await.unwrap();
        assert_eq!(count, 1);
        assert_eq!(app.gateway.instance_window_status().await.unwrap().total, 0);
    }
}

#[derive(Default)]
struct FetchWait {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl crate::policy::PolicyResolver for FetchWait {
    async fn resolve(
        &self,
        input: &crate::policy::PolicyRequestContext<'_>,
    ) -> Result<crate::policy::ExecutionPolicy, crate::policy::PolicyDenial> {
        if input.capability == Some(crate::policy::PolicyCapability::WebSearch) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        Ok(Default::default())
    }
}

#[tokio::test]
async fn web_fetch_project_cannot_follow_key_rebinding_during_background_wait() {
    let policy = Arc::new(read::tests::FetchProjects::default());
    let app = test_app_with_builder(Default::default(), |builder| {
        builder.public_read_fetch_policy_hook(policy.clone())
    })
    .await;
    read::tests::enable_web_search_gate(&app.gateway, true).await;
    let project = isolate_public_key_project(&app.gateway, &app.key_id, "A", vec![]).await;
    let args = json!({"path":"https://example.org/page"});
    let tools = app.tools().await;
    let output = tools
        .call("StraviaRead", args.clone(), Default::default())
        .await
        .unwrap();
    assert!(
        output
            .structured_content
            .to_string()
            .contains("host policy reached")
    );
    assert_eq!(*policy.keys.lock(), [(app.key_id.clone(), project.clone())]);

    let cli = ToolContext::cli("owner".into(), project.clone());
    let reader = ReadTool::new(&app.gateway);
    let denied = PublicTool::call(&reader, args.clone(), &cli)
        .await
        .unwrap_err();
    assert_eq!(denied.code, "authorization_failed");
    assert_eq!(
        *policy.users.lock(),
        [("owner".to_owned(), project.clone())]
    );

    // 已有根缺失项目时，不能从工具上下文或当前 Key 反推。
    let context = ToolContext::new(app.key_id.clone()).with_project_id(project);
    let missing = crate::rpm::scope_root_request(
        Default::default(),
        PublicTool::call(&reader, args.clone(), &context),
    )
    .await
    .unwrap();
    assert!(
        missing
            .structured_content
            .to_string()
            .contains("project is unavailable")
    );

    let mut gateway = app.gateway.clone();
    let gate = Arc::new(FetchWait::default());
    gateway.policy_resolver = gate.clone();
    let pending = ReadTool::new(&gateway);
    let request = PublicTool::call(&pending, args.clone(), &context);
    tokio::pin!(request);
    tokio::select! {
        result = &mut request => panic!("expected capability wait: {result:?}"),
        _ = gate.entered.notified() => {}
    }
    let next = isolate_public_key_project(&app.gateway, &app.key_id, "B", vec![]).await;
    gate.resume.notify_one();
    let output = request.await.unwrap();
    assert!(
        output
            .structured_content
            .to_string()
            .contains("project is unavailable")
    );
    assert_eq!(policy.keys.lock().len(), 1);
    let fresh = app.tools().await;
    fresh
        .call("StraviaRead", args.clone(), Default::default())
        .await
        .unwrap();
    assert_eq!(policy.keys.lock()[1], (app.key_id.clone(), next.clone()));
    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let disabled = ToolContext::new(app.key_id.clone()).with_project_id(next);
    assert!(
        PublicTool::call(&reader, args, &disabled)
            .await
            .unwrap()
            .is_error
    );
    assert_eq!(policy.keys.lock().len(), 2);
}

struct ControlledPage {
    calls: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl crate::public_tools::read::PublicReadFetcher for ControlledPage {
    async fn fetch_stage1(
        &self,
        url: &str,
        _cancellation: &CancellationToken,
        _stage1_mode: bool,
        _proxy: &dyn stravia_web_access::fetch::resource::FetchProxyResolver,
    ) -> Result<
        stravia_web_access::fetch::resource::Stage1HttpResponse,
        stravia_web_access::fetch::FetchError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
            status: 200,
            content_type: "text/plain".into(),
            final_url: url.into(),
            headers_waf_challenge: false,
            body: b"private result".to_vec(),
            attempts: 1,
            transferred_bytes: 14,
        })
    }
}

#[tokio::test]
async fn cli_hands_off_one_execution_and_only_its_owner_can_wait_for_the_result() {
    let app = test_app().await;
    crate::public_tools::read::tests::enable_web_search_gate(&app.gateway, true).await;
    let upstream = Arc::new(ControlledPage {
        calls: AtomicUsize::new(0),
        entered: Default::default(),
        release: Default::default(),
    });
    let reader = ReadTool::with_public_fetcher(&app.gateway, upstream.clone());
    let owner = ToolContext::cli(app.key_id.clone(), "default".into());
    let input = json!({"path":"https://example.org/page"});
    let start = PublicTool::call(&reader, input, &owner);
    tokio::pin!(start);
    tokio::select! {
        result = &mut start => panic!("expected a running fetch: {result:?}"),
        _ = upstream.entered.notified() => {}
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    let delivery = tokio::time::timeout(Duration::from_secs(5), start)
        .await
        .expect("handoff after the synchronous window")
        .unwrap();
    assert_eq!(delivery.structured_content["status"], "running");
    let path = delivery.structured_content["path"].as_str().unwrap();
    assert!(path.starts_with("stravia://tool-executions/"));
    let query = json!({"path":path,"body":{"wait":120}});
    let abandoned = registered_query(PublicTool::call(&reader, query.clone(), &owner)).await;
    let waiting = registered_query(PublicTool::call(&reader, query, &owner)).await;
    drop(abandoned);
    upstream.release.notify_one();
    let result = waiting.await.unwrap();
    assert_eq!(result.structured_content["status"], "completed");
    assert_eq!(
        result.structured_content["result"]["content"],
        "private result"
    );
    for other in [
        ToolContext::cli("other".into(), "default".into()),
        ToolContext::new(app.key_id.clone()),
    ] {
        let rejected = PublicTool::call(&reader, json!({"path":path}), &other)
            .await
            .unwrap();
        assert!(rejected.is_error);
        assert!(rejected.structured_content.get("result").is_none());
    }
    let window = app.gateway.retention.window();
    app.gateway
        .history_markers
        .sweep(
            chrono::Utc::now().timestamp_millis() + i64::try_from(window.as_millis()).unwrap(),
            window,
        )
        .await
        .unwrap();
    let expired = PublicTool::call(&reader, json!({"path":path}), &owner)
        .await
        .unwrap();
    assert!(expired.is_error);
    assert!(expired.structured_content.get("result").is_none());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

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

async fn read(reader: &ReadTool, owner: &str, path: &str) -> ToolOutput {
    read_input(reader, owner, json!({"path":path})).await
}

async fn read_waiting(reader: &ReadTool, owner: &str, path: &str, wait: u64) -> ToolOutput {
    read_input(reader, owner, json!({"path":path,"body":{"wait":wait}})).await
}

async fn read_input(reader: &ReadTool, owner: &str, input: serde_json::Value) -> ToolOutput {
    PublicTool::call(reader, input, &ToolContext::new(owner.into()))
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
    let tool_id = ToolId::new(crate::public_tools::read::TOOL_ID);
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
                tool_call_id: None,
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
    let standalone = scope_execution(accepted, deadline, read(&reader, &app.key_id, path)).await;
    assert_eq!(standalone.structured_content["read_path"], path);

    let registry = PlatformToolRegistry::new(vec![Arc::new(reader)]).unwrap();
    let inference = scope_execution(
        accepted,
        deadline,
        registry.execute(
            &app.gateway,
            &ToolId::new(crate::public_tools::read::TOOL_ID),
            "history-call".into(),
            json!({"path":path,"body":{"question":"deploy"}}),
            ToolExecutionContext {
                request_id: "request".into(),
                run_id: "run".into(),
                tool_call_id: None,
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
    let cancelled_context = ToolContext::new(app.key_id.clone()).for_call(
        cancellation.clone(),
        std::time::Instant::now() + Duration::from_secs(900),
    );
    let cancelled = registered_query(PublicTool::call(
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
