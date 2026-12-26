use super::*;
use serde_json::json;
use std::time::{Duration, Instant};
use stravia_runtime_contract::hook::{PlatformExecutionPolicy, PlatformTool, PlatformToolOutput};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn child_values_are_not_reparsed_or_classified_from_text() {
    for value in [
        Value::Null,
        json!(false),
        json!(0),
        json!("{\"ok\":true}"),
        json!("error"),
    ] {
        assert_eq!(
            child_value(value.clone(), Some(ToolResultContentKind::Json)),
            value
        );
        assert_eq!(
            child_value(
                json!([{"type":"text","text":"unrelated"},{"type":"unknown","raw":value}]),
                Some(ToolResultContentKind::ContentBlocks)
            ),
            value
        );
    }
    assert_eq!(
        child_value(
            json!([{"type":"text","text":"false"}]),
            Some(ToolResultContentKind::ContentBlocks)
        ),
        json!("false")
    );
}

#[test]
fn result_budget_counts_escaped_utf8_across_receipts() {
    let result = ChildToolResult {
        id: "a".into(),
        value: json!("中\n"),
        is_error: false,
        request_id: "r".into(),
        duration_ms: 1,
        approval: None,
    };
    let bytes = serde_json::to_vec(&[&result, &result]).unwrap().len();
    let mut work = Work {
        results: Vec::new(),
        budget: Budget(bytes),
        progress: None,
        calls: Default::default(),
        reply: oneshot::channel().0,
    };
    work.push(result.clone()).unwrap();
    work.push(result.clone()).unwrap();
    assert_eq!(work.push(result).unwrap_err().message, "payload_too_large");
}

struct Slow {
    release: Arc<tokio::sync::Notify>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    fail: bool,
}
#[async_trait::async_trait]
impl PlatformTool for Slow {
    fn id(&self) -> ToolId {
        ToolId::new("slow")
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn external_name(&self) -> &str {
        "slow"
    }
    fn execution_policy(&self, _: &Value) -> PlatformExecutionPolicy {
        PlatformExecutionPolicy::Bounded
    }
    async fn execute(
        &self,
        _: Value,
        context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.release.notified().await;
        assert_eq!(context.tool_call_id.as_deref(), Some("child"));
        if self.fail {
            return Err(PlatformToolError::new("explicit failure"));
        }
        Ok(PlatformToolOutput::ok(json!(false)))
    }
}

#[tokio::test]
async fn composition_waits_past_durable_handoff_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: dir.path().into(),
        test_tool_wait_elapsed: true,
        test_handoff_barrier: Some(listener.local_addr().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    for fail in [false, true] {
        let release = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registry = PlatformToolRegistry::new(vec![Arc::new(Slow {
            release: release.clone(),
            calls: calls.clone(),
            fail,
        })])
        .unwrap();
        let id = ToolId::new("slow");
        let context = ToolExecutionContext {
            request_id: "request".into(),
            run_id: "run".into(),
            tool_call_id: None,
            interaction_id: None,
            principal: Principal::new("owner"),
            read_scope: ReadExposureScope::FULL,
            generate_scope: Default::default(),
            cancellation: CancellationToken::new(),
            progress: None,
        };
        let work = registry.execute(
            &gateway,
            &id,
            "child".into(),
            json!({}),
            context,
            crate::tool_execution::ExecutionSource::Child {
                run_id: "run".into(),
            },
        );
        let mut work = Box::pin(crate::tool_execution::scope_execution(
            tokio::time::Instant::now(),
            Instant::now() + Duration::from_secs(60),
            work,
        ));
        tokio::select! {
            _ = &mut work => panic!("child returned before durable handoff"),
            _ = async {
                let (mut stream,_) = listener.accept().await.unwrap();
                while stream.read_u8().await.unwrap() != b'\n' {}
                stream.write_u8(1).await.unwrap();
                assert_eq!(stream.read_u8().await.unwrap(),1);
            } => ()
        }
        assert!(futures::poll!(work.as_mut()).is_pending());
        release.notify_one();
        let result = work.await.result;
        assert_eq!(result.is_error, fail);
        assert_eq!(
            result.content,
            if fail {
                json!("explicit failure")
            } else {
                json!(false)
            }
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    gateway.shutdown().await;
    if let Some(pool) = gateway.sqlite_pool() {
        pool.close().await;
    }
}
