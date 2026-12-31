use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::Message as AxumMessage;
use axum::extract::{State, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use stravia_runtime_contract::CancellationToken;
use stravia_vendor_runtime::{HostWebSocket, WebSocketMessage};
use stravia_vendor_sdk::{
    AiErrorKind, ErrorKind,
    net::{Coding, ConnectRequest, Fields, HttpVersion, Options, Request, WsCompression},
};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::{
    MAX_WEBSOCKET_AGE, VendorNetwork, VendorWebSocketPool, bytes_value, http, ws_message_type,
    ws_payload,
};
use crate::plugin::lifecycle::VendorOperationTracker;

#[derive(Clone)]
struct UpstreamState {
    connections: Arc<AtomicUsize>,
    closed: mpsc::UnboundedSender<()>,
    response_waiting: Arc<tokio::sync::Notify>,
    response_release: Arc<tokio::sync::Notify>,
}

struct TestServer {
    url: String,
    connections: Arc<AtomicUsize>,
    closed: mpsc::UnboundedReceiver<()>,
    response_waiting: Arc<tokio::sync::Notify>,
    response_release: Arc<tokio::sync::Notify>,
    task: AbortHandle,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn websocket_handler(
    State(state): State<UpstreamState>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .on_upgrade(move |mut socket| async move {
            state.connections.fetch_add(1, Ordering::SeqCst);
            while let Some(Ok(message)) = socket.recv().await {
                let AxumMessage::Text(text) = message else {
                    continue;
                };
                if text == "disconnect-without-close" {
                    break;
                }
                if text == "close-before-response" {
                    socket
                        .send(AxumMessage::Close(Some(axum::extract::ws::CloseFrame {
                            code: 1001,
                            reason: "synthetic upstream shutdown".into(),
                        })))
                        .await
                        .expect("send real upstream Close");
                    break;
                }
                if text == "delayed-response" {
                    state.response_waiting.notify_one();
                    state.response_release.notified().await;
                }
                if socket
                    .send(AxumMessage::Text(format!("ack:{text}").into()))
                    .await
                    .is_err()
                {
                    break;
                }
                if text == "close-after-ack" {
                    socket
                        .send(AxumMessage::Close(None))
                        .await
                        .expect("close acknowledged test socket");
                    break;
                }
            }
            let _ = state.closed.send(());
        })
        .into_response()
}

async fn test_server() -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local WebSocket upstream");
    let address = listener.local_addr().expect("local upstream address");
    let connections = Arc::new(AtomicUsize::new(0));
    let (closed_tx, closed) = mpsc::unbounded_channel();
    let response_waiting = Arc::new(tokio::sync::Notify::new());
    let response_release = Arc::new(tokio::sync::Notify::new());
    let state = UpstreamState {
        connections: Arc::clone(&connections),
        closed: closed_tx,
        response_waiting: Arc::clone(&response_waiting),
        response_release: Arc::clone(&response_release),
    };
    let app = Router::new()
        .route("/socket", get(websocket_handler))
        .with_state(state);
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve local WebSocket upstream");
    });
    TestServer {
        url: format!("ws://{address}/socket"),
        connections,
        closed,
        response_waiting,
        response_release,
        task: task.abort_handle(),
    }
}

fn network(url: &str, pool: Arc<VendorWebSocketPool>) -> VendorNetwork {
    let operation = VendorOperationTracker::default()
        .begin("websocket-lifetime-test")
        .expect("begin vendor operation");
    let origin = url::Url::parse(url)
        .expect("parse local WebSocket URL")
        .origin()
        .ascii_serialization();
    VendorNetwork::new(
        Arc::new(super::transport::VendorTransport::new()),
        super::VendorNetworkConfig {
            shapes: Arc::new(super::shape::ShapeRegistry::builtin().expect("load shapes")),
            resolver: Arc::new(super::transport::SystemResolver),
        },
        crate::outbound_proxy::ResolvedOutboundProxy::Direct,
        crate::plugin::permissions::NetworkPolicy::compile([
            crate::plugin::permissions::NetworkOrigin::Exact(origin),
        ])
        .unwrap(),
        operation,
        CancellationToken::new(),
        "open-responses".into(),
    )
    .with_websocket_pool(pool, "test-scope".into(), Some("response-id".into()))
}

#[tokio::test]
async fn next_send_and_response_headers_each_invalidate_previous_probe_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let mut network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let evidence = Arc::new(parking_lot::Mutex::new(Some("prior request".to_owned())));
    network.transient_probe_failure = Some(evidence.clone());
    let response = network
        .http_start(Request::new("GET", &url), Options::new())
        .unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    super::transport::test_support::read_headers(&mut socket).await;
    assert!(evidence.lock().is_none());
    *evidence.lock() = Some("concurrent failure".to_owned());
    tokio::io::AsyncWriteExt::write_all(&mut socket, b"HTTP/1.1 204 No Content\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 204);
    assert!(evidence.lock().is_none());
}

#[tokio::test]
async fn send_failure_preserves_scrubbed_io_cause_and_clears_probe_evidence() {
    use super::transport::{TransportError, test_support};
    use crate::flight_recorder::{FlightRecorderEngine, PlatformOpHandle};
    let dir = tempfile::tempdir().unwrap();
    let engine = FlightRecorderEngine::new(dir.path().to_owned(), 7).unwrap();
    let op = PlatformOpHandle::start(engine.clone(), "provider_model_sync", None, None, 7);
    let mut network = network(
        "https://example.test/",
        Arc::new(VendorWebSocketPool::default()),
    )
    .with_operation_sink(Some(Arc::new(op.clone())));
    let evidence = Arc::new(parking_lot::Mutex::new(None));
    network.transient_probe_failure = Some(evidence.clone());
    let error = test_support::send_error(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        format!(
            "connection reset by peer https://example.test/?opaque=private-value {}",
            "文".repeat(2000)
        ),
    ))
    .await;
    let failure = network.transport_failure(error.into());
    assert!(evidence.lock().as_ref() == Some(&failure.message));
    network.transport_failure(TransportError::Timeout("deadline".into()));
    assert!(evidence.lock().is_none());
    op.finish_error("failed", "safe summary", None, true).await;
    let detail = engine.get_platform_error(op.op_id()).unwrap();
    let cause = detail
        .error_chain
        .iter()
        .find(|cause| cause.component == "protocol")
        .unwrap();
    assert!(cause.message.contains("connection reset by peer"));
    assert!(!cause.message.contains("private-value"));
    assert!(cause.message.chars().count() <= 1024);
}

#[tokio::test]
async fn transport_failure_pins_scrubbed_dns_cause() {
    use crate::flight_recorder::{FlightRecorderEngine, PlatformOpHandle};
    struct FailedDns;
    impl super::transport::Resolver for FailedDns {
        fn resolve<'a>(
            &'a self,
            _: &'a str,
            _: u16,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::io::Result<Vec<std::net::SocketAddr>>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(std::io::Error::other(
                    "lookup failed https://example.test/?opaque=private-value#private-fragment",
                ))
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let engine = FlightRecorderEngine::new(dir.path().to_owned(), 7).unwrap();
    let op = PlatformOpHandle::start(engine.clone(), "provider_model_sync", None, None, 7);
    let url = "https://example.test/";
    let mut network = network(url, Arc::new(VendorWebSocketPool::default()))
        .with_operation_sink(Some(Arc::new(op.clone())));
    network.resolver = Arc::new(FailedDns);
    let response = network
        .http_start(Request::new("GET", url), Options::new())
        .unwrap();
    let error = response.status().await.unwrap_err();
    op.finish_error("failed", "safe summary", None, true).await;
    let detail = engine.get_platform_error(op.op_id()).unwrap();
    let cause = detail
        .error_chain
        .iter()
        .find(|cause| cause.component == "dns")
        .expect("DNS error cause");
    assert!(cause.message.contains("lookup failed"));
    assert!(!cause.message.contains("private-"));
    assert!(!error.message.contains("private-"));
}

#[tokio::test]
async fn regex_policy_reauthorizes_http_redirect_before_sending() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination_url = format!("http://{}/forbidden", destination.local_addr().unwrap());
    let reached = Arc::new(AtomicUsize::new(0));
    let reached_by_handler = reached.clone();
    let app = Router::new().route(
        "/",
        get(move || {
            reached_by_handler.fetch_add(1, Ordering::SeqCst);
            let destination_url = destination_url.clone();
            async move { axum::response::Redirect::temporary(&destination_url) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/");
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut network = network(&url, Arc::new(VendorWebSocketPool::default()));
    network.origins = crate::plugin::permissions::NetworkPolicy::compile([
        crate::plugin::permissions::NetworkOrigin::HostRegex {
            scheme: "http".into(),
            port: address.port(),
            regex: r"127\.0\.0\.1".into(),
        },
    ])
    .unwrap();
    let response = network
        .http_start(Request::new("GET", &url), Options::new())
        .unwrap();
    let error = response
        .status()
        .await
        .expect_err("redirect port is outside frozen policy");
    assert!(matches!(error.kind, stravia_vendor_sdk::ErrorKind::Trapped));
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    let mut manual = Options::new();
    manual
        .set(stravia_vendor_sdk::net::keys::HTTP_REDIRECT, "manual")
        .unwrap();
    let response = network
        .http_start(Request::new("GET", url), manual)
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 307);
    let fields = response.headers().await.unwrap();
    let location = fields
        .iter()
        .find(|field| field.name.eq_ignore_ascii_case("location"))
        .unwrap();
    assert_eq!(
        location.bytes,
        format!("http://{}/forbidden", destination.local_addr().unwrap()).as_bytes()
    );
    assert_eq!(reached.load(Ordering::SeqCst), 2);
    assert_eq!(
        destination.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
    );
    task.abort();
}

#[tokio::test]
async fn optional_followup_get_respects_rpm_without_failing_the_primary_send() {
    use crate::rpm::{DestinationKey, RouteScheduler, RpmConfig, SendAdmission};
    use stravia_runtime_contract::Deadline;

    let admission = RouteScheduler::default();
    admission.apply_capacity_config(RpmConfig::from_setting(Some(
        r#"{"preferred_wait_ms":0,"total_wait_ms":0,"destinations":[{"provider_id":"p","model":"m","rpm_limit":1}]}"#,
    )).unwrap());
    let send = SendAdmission {
        admission,
        root: Default::default(),
        key: DestinationKey::for_provider("p", "m"),
        cancellation: CancellationToken::new(),
        deadline: Deadline::from_now(Duration::from_secs(30)),
        failure: Default::default(),
        sent: Default::default(),
        upstream_state: None,
        eligibility: None,
    };
    send.acquire().await.unwrap();
    let failure = send.failure.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let network =
        network(&url, Arc::new(VendorWebSocketPool::default())).with_send_admission(Some(send));
    let mut options = Options::new();
    options
        .set(stravia_vendor_sdk::net::keys::HTTP_OPTIONAL, "true")
        .unwrap();
    let response = network
        .http_start(Request::new("GET", &url), options)
        .unwrap();
    assert!(matches!(
        response.status().await.unwrap_err().kind,
        ErrorKind::Invalid
    ));
    assert!(failure.lock().is_none());
    let required = network
        .http_start(Request::new("GET", url), Options::new())
        .unwrap();
    assert!(required.status().await.is_err());
    assert!(matches!(
        *failure.lock(),
        Some(crate::rpm::AdmissionError::Exhausted { .. })
    ));
    assert_eq!(
        listener.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn header_timeout_ends_only_the_pending_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let mut options = Options::new();
    options
        .set(stravia_vendor_sdk::net::keys::HTTP_HEADERS_TIMEOUT, "100")
        .unwrap();
    let response = network
        .http_start(Request::new("GET", &url), options)
        .unwrap();
    let error = response.status().await.unwrap_err();
    assert_eq!(error.kind.model_error_kind(), Some(AiErrorKind::Timeout));
    let task = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/", get(|| async { "ok" })))
            .await
            .unwrap();
    });
    let next = network
        .http_start(Request::new("GET", url), Options::new())
        .unwrap();
    assert_eq!(next.status().await.unwrap(), 200);
    task.abort();
}

#[tokio::test]
async fn websocket_redirects_preserve_only_negotiation_across_origins() {
    use tokio::io::AsyncWriteExt;
    use tungstenite_deflate::handshake::derive_accept_key;

    for compression in [
        WsCompression::Disabled,
        WsCompression::Preferred,
        WsCompression::Required,
    ] {
        let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_url = format!("ws://{}/start", source.local_addr().unwrap());
        let destination_url = format!("ws://{}/final", destination.local_addr().unwrap());
        let source_task = tokio::spawn({
            let destination_url = destination_url.clone();
            async move {
                let mut requests = Vec::new();
                for location in ["/same-origin", destination_url.as_str()] {
                    let (mut socket, _) = source.accept().await.unwrap();
                    requests.push(capture_request(&mut socket).await.0);
                    socket.write_all(format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
                }
                requests
            }
        });
        let destination_task = tokio::spawn(async move {
            let (mut socket, _) = destination.accept().await.unwrap();
            let (head, _) = capture_request(&mut socket).await;
            let key = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                .unwrap()
                .1
                .trim();
            let accept = derive_accept_key(key.as_bytes());
            let extension = if compression == WsCompression::Disabled {
                ""
            } else {
                "Sec-WebSocket-Extensions: permessage-deflate\r\n"
            };
            socket.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: chat\r\n{extension}\r\n").as_bytes()).await.unwrap();
            head
        });
        let mut network = network(&source_url, Arc::new(VendorWebSocketPool::default()));
        network.origins = crate::plugin::permissions::NetworkPolicy::compile([
            crate::plugin::permissions::NetworkOrigin::Exact(
                url::Url::parse(&source_url)
                    .unwrap()
                    .origin()
                    .ascii_serialization(),
            ),
            crate::plugin::permissions::NetworkOrigin::Exact(
                url::Url::parse(&destination_url)
                    .unwrap()
                    .origin()
                    .ascii_serialization(),
            ),
        ])
        .unwrap();
        let mut fields = Fields::new();
        fields.append("Authorization", b"Bearer test-secret".to_vec());
        fields.append("Cookie", b"session=test-secret".to_vec());
        fields.append("X-Custom", b"private".to_vec());
        fields.append("sEc-WebSocket-Protocol", b"chat, other".to_vec());
        if compression != WsCompression::Disabled {
            fields.append(
                "sEc-WebSocket-Extensions",
                b"permessage-deflate; client_max_window_bits".to_vec(),
            );
        }
        let mut options = http1();
        options.ws_compression(compression).unwrap();
        let _socket = network
            .ws_connect(ConnectRequest::new(&source_url).fields(fields), options)
            .await
            .expect("redirected handshake succeeds");
        let source_heads = source_task.await.unwrap();
        for head in source_heads {
            let head = head.to_ascii_lowercase();
            assert!(head.contains("authorization: bearer test-secret\r\n"));
            assert!(head.contains("cookie: session=test-secret\r\n"));
            assert!(head.contains("x-custom: private\r\n"));
        }
        let head = destination_task.await.unwrap().to_ascii_lowercase();
        assert!(!head.contains("authorization:"));
        assert!(!head.contains("cookie:"));
        assert!(!head.contains("x-custom:"));
        assert!(head.contains("sec-websocket-protocol: chat, other\r\n"));
        assert_eq!(
            head.contains(
                "sec-websocket-extensions: permessage-deflate; client_max_window_bits\r\n"
            ),
            compression != WsCompression::Disabled
        );
        assert!(head.contains(&format!(
            "host: {}\r\n",
            url::Url::parse(&destination_url).unwrap().authority()
        )));
    }
}

#[tokio::test]
async fn regex_policy_reauthorizes_websocket_redirect_before_handshake() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination_url = format!("ws://{}/forbidden", destination.local_addr().unwrap());
    let reached = Arc::new(AtomicUsize::new(0));
    let reached_by_handler = reached.clone();
    let app = Router::new().route(
        "/",
        get(move || {
            reached_by_handler.fetch_add(1, Ordering::SeqCst);
            let destination_url = destination_url.clone();
            async move { axum::response::Redirect::temporary(&destination_url) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("ws://{address}/");
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut network = network(&url, Arc::new(VendorWebSocketPool::default()));
    network.origins = crate::plugin::permissions::NetworkPolicy::compile([
        crate::plugin::permissions::NetworkOrigin::HostRegex {
            scheme: "ws".into(),
            port: address.port(),
            regex: r"127\.0\.0\.1".into(),
        },
    ])
    .unwrap();
    let error = network
        .ws_connect(ConnectRequest::new(url), Options::new())
        .await
        .err()
        .expect("redirect port is outside frozen policy");
    assert!(matches!(error.kind, stravia_vendor_sdk::ErrorKind::Trapped));
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    assert_eq!(
        destination.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
    );
    task.abort();
}

#[tokio::test]
async fn regex_policy_rejects_previously_authorized_pooled_websocket() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let original = network(&server.url, pool.clone());
    round_trip_and_park(&original, &server.url, "tip").await;
    assert_eq!(pool.idle.lock().len(), 1);
    let requested = url::Url::parse(&server.url).unwrap();
    let mut current = network(&server.url, pool.clone());
    current.origins = crate::plugin::permissions::NetworkPolicy::compile([
        crate::plugin::permissions::NetworkOrigin::HostRegex {
            scheme: "ws".into(),
            port: requested.port_or_known_default().unwrap(),
            regex: "localhost".into(),
        },
    ])
    .unwrap();
    let error = require_tip(&current, &server.url, "tip", Vec::new())
        .await
        .err()
        .expect("unauthorized pooled destination must not be reused");
    assert!(matches!(error.kind, stravia_vendor_sdk::ErrorKind::Trapped));
    assert_eq!(pool.idle.lock().len(), 1);
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

async fn checkout(network: &VendorNetwork, url: &str) -> Arc<dyn HostWebSocket> {
    checkout_with_age(network, url, None).await
}

async fn checkout_with_age(
    network: &VendorNetwork,
    url: &str,
    reuse_max_age_millis: Option<u64>,
) -> Arc<dyn HostWebSocket> {
    let mut options = Options::new();
    if let Some(age) = reuse_max_age_millis {
        options.reuse_max_age(Duration::from_millis(age)).unwrap();
    }
    network
        .ws_connect(ConnectRequest::new(url), options)
        .await
        .expect("connect local WebSocket upstream")
}

async fn round_trip_and_park(network: &VendorNetwork, url: &str, request: &str) {
    round_trip_and_park_with_age(network, url, request, None).await;
}

async fn round_trip_and_park_with_age(
    network: &VendorNetwork,
    url: &str,
    request: &str,
    reuse_max_age_millis: Option<u64>,
) {
    let socket = checkout_with_age(network, url, reuse_max_age_millis).await;
    complete_and_park(&socket, request, Some(request)).await;
}

async fn complete_and_park(
    socket: &Arc<dyn HostWebSocket>,
    request: &str,
    continuation_id: Option<&str>,
) {
    socket
        .send(WebSocketMessage::Text(request.to_owned()))
        .await
        .expect("send local WebSocket request");
    let response = socket
        .next()
        .await
        .expect("receive local WebSocket response");
    assert!(matches!(
        response,
        Some(WebSocketMessage::Text(text)) if text == format!("ack:{request}")
    ));
    socket
        .close(continuation_id.map(str::to_owned))
        .await
        .expect("return socket to pool");
}

async fn require_tip(
    network: &VendorNetwork,
    url: &str,
    tip: &str,
    headers: Vec<(String, String)>,
) -> Result<Arc<dyn HostWebSocket>, stravia_vendor_runtime::HostFailure> {
    require_tip_with_age(network, url, tip, headers, None).await
}

async fn require_tip_with_age(
    network: &VendorNetwork,
    url: &str,
    tip: &str,
    headers: Vec<(String, String)>,
    reuse_max_age_millis: Option<u64>,
) -> Result<Arc<dyn HostWebSocket>, stravia_vendor_runtime::HostFailure> {
    let mut options = Options::new();
    options.continuation(tip).unwrap();
    if let Some(age) = reuse_max_age_millis {
        options.reuse_max_age(Duration::from_millis(age)).unwrap();
    }
    let mut fields = Fields::new();
    for (name, value) in headers {
        fields.append(name, value.into_bytes());
    }
    network
        .ws_connect(ConnectRequest::new(url).fields(fields), options)
        .await
}

fn assert_local_miss(error: stravia_vendor_runtime::HostFailure) {
    assert!(matches!(
        error.kind,
        stravia_vendor_sdk::ErrorKind::ContinuationUnavailable
    ));
    assert_eq!(error.upstream_status, None);
}

async fn capture_observer(
    directory: &std::path::Path,
    debug: bool,
) -> (
    crate::interaction_observation::InteractionObservation,
    crate::interaction_observation::RunObserver,
) {
    use crate::interaction_observation::{AdmissionFacts, IngressStart, RunStart};
    let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
    let observation = crate::interaction_observation::InteractionObservation::new(
        Some(pool),
        None,
        directory.to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::generation_chain::test_chain().await,
    )
    .await;
    let _ = debug;
    let observer = observation
        .observe_ingress(IngressStart {
            id: "ws-capture-ingress".into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        })
        .admit(
            RunStart {
                id: "ws-capture-run".into(),
                principal: "synthetic-owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "synthetic-route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            AdmissionFacts {
                client_request: stravia_runtime_contract::protocol::ir::AiRequest::new(
                    "synthetic-model",
                    Vec::new(),
                )
                .into(),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: None,
                generation_parent_id: None,
            },
        );
    (observation, observer)
}

async fn captured_records(
    observation: &crate::interaction_observation::InteractionObservation,
) -> Vec<serde_json::Value> {
    use crate::interaction_observation::{BundleRequest, BundleResourceKind, ForestQuery};
    use futures::StreamExt as _;
    use std::io::Read as _;
    observation.flush().await.unwrap();
    let forest = observation
        .query_forest(ForestQuery::default())
        .await
        .unwrap();
    let interaction = &forest.roots.first().unwrap().interactions[0];
    let ticket = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: interaction.id.clone(),
            through_sequence: Some(forest.snapshot_sequence),
        })
        .await
        .unwrap();
    let token = ticket.download_url.rsplit('/').next().unwrap();
    let mut stream = observation.consume_bundle_ticket(token).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut records: Vec<serde_json::Value> = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        if entry
            .name()
            .expect("valid bundle entry name")
            .ends_with("/events.jsonl")
        {
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            records.extend(text.lines().map(|line| serde_json::from_str(line).unwrap()));
        }
    }
    records.sort_by_key(|record| record["recorded_at"].as_i64());
    records
}

#[tokio::test]
async fn reused_websocket_pre_application_close_is_captured_before_failure() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool)
        .with_observer(Some(observer))
        .with_observation_scope(Some("ws-model-turn".into()), Some("ws-attempt".into()));
    round_trip_and_park(&network, &server.url, "first").await;
    let socket = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .unwrap();
    socket
        .send(WebSocketMessage::Text("close-before-response".into()))
        .await
        .unwrap();
    let failure = socket
        .next()
        .await
        .expect_err("reused Close must still fail");
    assert_eq!(
        failure.kind.transport_failure(),
        Some(stravia_vendor_sdk::TransportFailure::Websocket)
    );
    observation.flush().await.unwrap();
    let records = captured_records(&observation).await;
    let closes: Vec<_> = records
        .iter()
        .filter(|record| {
            record["direction"] == "upstream_response" && record["message_type"] == "close"
        })
        .collect();
    assert_eq!(closes.len(), 1, "real Close must be captured exactly once");
    assert_eq!(closes[0]["run_id"], "ws-capture-run");
    assert_eq!(closes[0]["model_turn_id"], "ws-model-turn");
    assert_eq!(closes[0]["attempt_id"], "ws-attempt");
    assert_eq!(
        closes[0]["payload"],
        serde_json::json!({"code": 1001, "reason": "synthetic upstream shutdown"})
    );
    // 对端已关闭，关闭握手允许失败；这里验证失败连接不会被重新归池。
    let _ = socket.close(Some("invalid-tip".into())).await;
    assert_local_miss(
        require_tip(&network, &server.url, "invalid-tip", Vec::new())
            .await
            .err()
            .unwrap(),
    );
    observation.shutdown().await;
}

#[tokio::test]
async fn abnormal_websocket_termination_has_no_phantom_received_close() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer))
        .with_observation_scope(Some("ws-model-turn".into()), Some("ws-attempt".into()));
    round_trip_and_park(&network, &server.url, "first").await;
    let socket = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .unwrap();
    socket
        .send(WebSocketMessage::Text("disconnect-without-close".into()))
        .await
        .unwrap();
    let failure = socket.next().await.unwrap_err();
    assert!(failure.message.contains("without closing handshake"));
    assert_eq!(
        failure.kind.transport_failure(),
        Some(stravia_vendor_sdk::TransportFailure::Websocket)
    );
    let send_failure = socket
        .send(WebSocketMessage::Text("synthetic-after-disconnect".into()))
        .await
        .expect_err("failed transport must reject subsequent sends");
    assert!(send_failure.message.contains("send failed"));
    assert_eq!(
        send_failure.kind.transport_failure(),
        Some(stravia_vendor_sdk::TransportFailure::Websocket)
    );
    // 传输已失败，关闭握手不再保证成功；失败连接仍不得被重新归池。
    let _ = socket.close(Some("abnormal-tip".into())).await;
    assert_local_miss(
        require_tip(&network, &server.url, "abnormal-tip", Vec::new())
            .await
            .err()
            .unwrap(),
    );
    observation.flush().await.unwrap();
    let records = captured_records(&observation).await;
    assert!(!records.iter().any(|record| {
        record["direction"] == "upstream_response" && record["message_type"] == "close"
    }));
    let wire_records: Vec<_> = records
        .iter()
        .filter(|record| record["layer"] == "wire" && record["run_id"] == "ws-capture-run")
        .collect();
    assert!(!wire_records.is_empty());
    assert!(wire_records.iter().all(|record| {
        record["model_turn_id"] == "ws-model-turn" && record["attempt_id"] == "ws-attempt"
    }));
    observation.shutdown().await;
}

#[tokio::test]
async fn websocket_eof_after_real_close_does_not_duplicate_the_received_frame() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer));
    let socket = checkout(&network, &server.url).await;
    socket
        .send(WebSocketMessage::Text("close-before-response".into()))
        .await
        .unwrap();
    assert!(matches!(
        socket.next().await.unwrap(),
        Some(WebSocketMessage::Close(Some((1001, _))))
    ));
    assert!(socket.next().await.is_err());
    observation.flush().await.unwrap();
    assert_eq!(
        captured_records(&observation)
            .await
            .iter()
            .filter(|record| {
                record["direction"] == "upstream_response" && record["message_type"] == "close"
            })
            .count(),
        1
    );
    observation.shutdown().await;
}

#[tokio::test]
async fn local_websocket_expiry_and_cancellation_do_not_capture_received_close() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer));
    let socket = checkout(&network, &server.url).await;
    // Admission persists asynchronously through SQLx. Settle it before advancing
    // Tokio's clock so the transport-age probe cannot expire its pool-acquire timeout.
    observation.flush().await.unwrap();
    assert_eq!(
        observation
            .query_forest(crate::interaction_observation::ForestQuery::default())
            .await
            .unwrap()
            .roots
            .len(),
        1,
        "WebSocket capture run must be admitted before the expiry probe"
    );
    tokio::time::pause();
    tokio::time::advance(MAX_WEBSOCKET_AGE).await;
    let expired = socket.next().await.unwrap_err();
    tokio::time::resume();
    assert!(expired.message.contains("maximum age"));
    assert!(
        socket
            .next()
            .await
            .unwrap_err()
            .message
            .contains("maximum age")
    );
    let socket = checkout(&network, &server.url).await;
    network.cancellation.cancel();
    assert!(matches!(
        socket.next().await.unwrap_err().kind,
        stravia_vendor_sdk::ErrorKind::Cancelled
    ));
    drop(socket);
    observation.flush().await.unwrap();
    assert!(!captured_records(&observation).await.iter().any(|record| {
        record["direction"] == "upstream_response" && record["message_type"] == "close"
    }));
    observation.shutdown().await;
}

#[tokio::test]
async fn always_on_websocket_close_retains_failure_and_wire_capture() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), false).await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer));
    round_trip_and_park(&network, &server.url, "first").await;
    let socket = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .unwrap();
    socket
        .send(WebSocketMessage::Text("close-before-response".into()))
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap_err().kind.transport_failure(),
        Some(stravia_vendor_sdk::TransportFailure::Websocket)
    );
    drop(socket);
    observation.flush().await.unwrap();
    assert!(!captured_records(&observation).await.is_empty());
    observation.shutdown().await;
}

#[tokio::test]
async fn local_websocket_close_is_only_an_outgoing_wire_frame() {
    let server = test_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    // 无池的显式释放会真正发送 Close；归池不应伪造该帧。
    let mut network = network(&server.url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer));
    network.websocket_pool = None;
    let socket = checkout(&network, &server.url).await;
    socket.close(None).await.unwrap();
    socket.close(None).await.unwrap();
    observation.flush().await.unwrap();
    let records = captured_records(&observation).await;
    let closes: Vec<_> = records
        .iter()
        .filter(|record| record["message_type"] == "close")
        .collect();
    assert_eq!(closes.len(), 1);
    assert_eq!(closes[0]["direction"], "upstream_request");
    assert_eq!(
        closes[0]["payload"],
        serde_json::json!({"code": 1000, "reason": ""})
    );
    observation.shutdown().await;
}

#[test]
fn websocket_transport_diagnostics_redact_source_chain_secrets() {
    #[derive(Debug)]
    struct SyntheticFailure(std::io::Error);
    impl std::fmt::Display for SyntheticFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("synthetic receive error")
        }
    }
    impl std::error::Error for SyntheticFailure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }
    let error = SyntheticFailure(std::io::Error::other(
        "https://synthetic.invalid/socket?api_key=synthetic-secret",
    ));
    let cause = super::transport_cause(&error);
    assert!(cause.contains("synthetic receive error"));
    assert!(!cause.contains("synthetic-secret"));
}

#[tokio::test]
async fn websocket_receive_failure_preserves_the_underlying_close_reason() {
    let server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    let socket = checkout(&network, &server.url).await;
    socket
        .send(WebSocketMessage::Text("disconnect-without-close".into()))
        .await
        .expect("ask local upstream to disconnect without a closing handshake");

    let failure = socket
        .next()
        .await
        .expect_err("an abnormal upstream close must fail the response stream");
    assert!(
        failure.message.contains("without closing handshake"),
        "the failure must distinguish an abnormal close from other WebSocket errors: {}",
        failure.message
    );
}

#[tokio::test]
async fn continuation_requires_exact_idle_tip_and_moves_forward_on_completion() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);

    let missing = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .err()
        .expect("no socket for requested tip");
    assert_local_miss(missing);
    assert_eq!(server.connections.load(Ordering::SeqCst), 0);

    round_trip_and_park(&network, &server.url, "first").await;
    let wrong = require_tip(&network, &server.url, "other", Vec::new())
        .await
        .err()
        .expect("another response ID cannot borrow this socket");
    assert_local_miss(wrong);
    let socket = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .expect("exact socket tip is available");
    let occupied = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .err()
        .expect("checkout is exclusive");
    assert_local_miss(occupied);
    complete_and_park(&socket, "second", Some("second")).await;
    let stale = require_tip(&network, &server.url, "first", Vec::new())
        .await
        .err()
        .expect("old response ID is no longer a tip");
    assert_local_miss(stale);
    let socket = require_tip(&network, &server.url, "second", Vec::new())
        .await
        .expect("latest response ID is available");
    complete_and_park(&socket, "third", None).await;
    let cleared = require_tip(&network, &server.url, "second", Vec::new())
        .await
        .err()
        .expect("close without a completed response clears previous tip");
    assert_local_miss(cleared);
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn continuation_does_not_cross_scope_affinity_or_credentials() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, Arc::clone(&pool));
    let headers: Vec<(String, String)> = vec![("authorization".into(), "Bearer first".into())];
    let mut fields = Fields::new();
    for (name, value) in &headers {
        fields.append(name.clone(), value.as_bytes().to_vec());
    }
    let socket = network
        .ws_connect(
            ConnectRequest::new(&server.url).fields(fields),
            Options::new(),
        )
        .await
        .expect("open credential-bound socket");
    complete_and_park(&socket, "response", Some("response")).await;

    for foreign in [
        network.clone().with_websocket_pool(
            Arc::clone(&pool),
            "another-account".into(),
            Some("response-id".into()),
        ),
        network.clone().with_websocket_pool(
            Arc::clone(&pool),
            "test-scope".into(),
            Some("another-affinity".into()),
        ),
    ] {
        let error = require_tip(&foreign, &server.url, "response", headers.clone())
            .await
            .err()
            .expect("another account or response affinity cannot resume");
        assert_local_miss(error);
    }
    let credential_error = require_tip(
        &network,
        &server.url,
        "response",
        vec![("authorization".into(), "Bearer second".into())],
    )
    .await
    .err()
    .expect("different credentials cannot borrow this socket");
    assert_local_miss(credential_error);
    let same = require_tip(&network, &server.url, "response", headers)
        .await
        .expect("original credential-bound socket remains available");
    complete_and_park(&same, "next", None).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn expired_or_server_closed_tip_never_opens_a_replacement_connection() {
    let mut server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);
    round_trip_and_park(&network, &server.url, "old").await;
    tokio::time::pause();
    tokio::time::advance(MAX_WEBSOCKET_AGE).await;
    tokio::time::resume();
    let error = require_tip(&network, &server.url, "old", Vec::new())
        .await
        .err()
        .expect("expired tip cannot be resumed");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("expired socket was released")
        .expect("upstream observed expired socket");

    let socket = checkout(&network, &server.url).await;
    complete_and_park(&socket, "close-after-ack", Some("closed")).await;
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("server closed one socket")
        .expect("upstream close notification");
    let error = require_tip(&network, &server.url, "closed", Vec::new())
        .await
        .err()
        .expect("closed tip cannot be resumed");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn evicted_tip_cannot_be_resumed_even_while_newer_tip_remains() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);
    let mut sockets = Vec::new();
    for _ in 0..=super::MAX_IDLE_WEBSOCKETS {
        sockets.push(checkout(&network, &server.url).await);
    }
    let oldest = sockets.remove(0);
    complete_and_park(&oldest, "oldest", Some("oldest")).await;
    for (index, socket) in sockets.iter().enumerate() {
        let id = format!("new-{index}");
        complete_and_park(socket, &id, Some(&id)).await;
    }
    let error = require_tip(&network, &server.url, "oldest", Vec::new())
        .await
        .err()
        .expect("evicted socket tip is gone");
    assert_local_miss(error);
    let newest = require_tip(
        &network,
        &server.url,
        &format!("new-{}", super::MAX_IDLE_WEBSOCKETS - 1),
        Vec::new(),
    )
    .await
    .expect("recent socket tip remains available");
    newest.close(None).await.expect("release recent socket");
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        super::MAX_IDLE_WEBSOCKETS + 1
    );
}

const GZIP_BODY: &[u8] = &[
    31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 75, 73, 77, 206, 79, 73, 77, 81, 40, 45, 40, 46, 41, 74, 77,
    204, 85, 72, 202, 79, 169, 4, 0, 62, 59, 204, 84, 21, 0, 0, 0,
];

async fn read_all(response: &dyn stravia_vendor_runtime::HostHttpResponse) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = response.read_body().await.expect("read upstream body") {
        body.extend(chunk);
    }
    body
}

#[tokio::test]
async fn compression_policy_isolates_pool_checkout_and_continuation() {
    let server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    for (compression, tip) in [
        (WsCompression::Disabled, "disabled"),
        (WsCompression::Preferred, "preferred"),
    ] {
        let mut fields = Fields::new();
        if compression == WsCompression::Preferred {
            fields.append(
                "Sec-WebSocket-Extensions",
                b"permessage-deflate; client_max_window_bits".to_vec(),
            );
        }
        for _ in 0..2 {
            let mut options = Options::new();
            options.ws_compression(compression).unwrap();
            let socket = network
                .ws_connect(
                    ConnectRequest::new(&server.url).fields(fields.clone()),
                    options,
                )
                .await
                .unwrap();
            complete_and_park(&socket, tip, Some(tip)).await;
        }
    }
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    let mut options = Options::new();
    options.ws_compression(WsCompression::Required).unwrap();
    options.continuation("preferred").unwrap();
    let mut fields = Fields::new();
    fields.append(
        "Sec-WebSocket-Extensions",
        b"permessage-deflate; client_max_window_bits".to_vec(),
    );
    let error = network
        .ws_connect(ConnectRequest::new(&server.url).fields(fields), options)
        .await
        .err()
        .expect("compression policy cannot cross a socket tip");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn websocket_extension_policy_is_validated_before_pool_reuse() {
    let server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append(
        "Sec-WebSocket-Extensions",
        b"permessage-deflate; client_max_window_bits".to_vec(),
    );
    let mut preferred = Options::new();
    preferred.ws_compression(WsCompression::Preferred).unwrap();
    let socket = network
        .ws_connect(
            ConnectRequest::new(&server.url).fields(fields.clone()),
            preferred.clone(),
        )
        .await
        .unwrap();
    complete_and_park(&socket, "offered", Some("offered")).await;
    let mut disabled = Options::new();
    disabled.ws_compression(WsCompression::Disabled).unwrap();
    assert!(
        network
            .ws_connect(
                ConnectRequest::new(&server.url).fields(fields.clone()),
                disabled
            )
            .await
            .is_err()
    );
    let socket = network
        .ws_connect(ConnectRequest::new(&server.url).fields(fields), preferred)
        .await
        .unwrap();
    complete_and_park(&socket, "reused", None).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

// Capture bytes from an actual HTTP/1 peer rather than a normalized HeaderMap.
async fn capture_request(socket: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).await.unwrap();
        bytes.push(byte[0]);
        assert!(bytes.len() < 65536, "request head exceeds test bound");
    }
    let head = String::from_utf8(bytes).unwrap();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
        .unwrap_or(0);
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    (head, body)
}

fn http1() -> Options {
    let mut options = Options::new();
    options.http_version(HttpVersion::Http1).unwrap();
    options
}

#[tokio::test]
async fn http_wire_preserves_accept_absence_order_duplicates_and_framing_slots() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = capture_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
            .await
            .unwrap();
        request
    });
    let url = format!("http://{address}/ordered");
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append("X-First", b"one".to_vec());
    fields.slot("Host");
    fields.append("X-Repeat", b"first".to_vec());
    fields.slot("Content-Length");
    fields.append("x-repeat", b"second".to_vec());
    fields.append("X-Last", b"end".to_vec());
    let response = network
        .http_start(
            Request::new("POST", url)
                .fields(fields)
                .body(b"abc".to_vec()),
            http1(),
        )
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 200);
    assert_eq!(read_all(response.as_ref()).await, b"OK");
    let (head, body) = server.await.unwrap();
    assert_eq!(
        head,
        format!(
            "POST /ordered HTTP/1.1\r\nX-First: one\r\nHost: {address}\r\nX-Repeat: first\r\nContent-Length: 3\r\nx-repeat: second\r\nX-Last: end\r\n\r\n"
        )
    );
    assert_eq!(body, b"abc");
}

#[tokio::test]
async fn explicit_accept_and_compression_are_sent_and_decoded() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = capture_request(&mut socket).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                    GZIP_BODY.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.write_all(GZIP_BODY).await.unwrap();
        request
    });
    let url = format!("http://{address}/gzip");
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append("Accept", b"application/json".to_vec());
    fields.append("Accept-Encoding", b"gzip".to_vec());
    let mut options = http1();
    options.response_decoding(&[Coding::Gzip]).unwrap();
    let response = network
        .http_start(Request::new("GET", url).fields(fields), options)
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 200);
    assert_eq!(read_all(response.as_ref()).await, b"decoded upstream body");
    let headers = response.headers().await.unwrap();
    assert!(
        !headers
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case("content-encoding"))
    );
    let (head, _) = server.await.unwrap();
    assert!(
        head.contains("Accept: application/json\r\nAccept-Encoding: gzip\r\n"),
        "{head:?}"
    );
}

#[tokio::test]
async fn explicit_accept_encoding_order_and_duplicates_are_not_rewritten() {
    use tokio::io::AsyncWriteExt;
    for (value, codings) in [
        (
            "br, gzip, deflate",
            vec![Coding::Br, Coding::Gzip, Coding::Deflate],
        ),
        (
            "zstd, br, zstd, gzip",
            vec![Coding::Zstd, Coding::Br, Coding::Gzip],
        ),
        ("identity", Vec::new()),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = capture_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .unwrap();
            request
        });
        let network = network(&url, Arc::new(VendorWebSocketPool::default()));
        let mut fields = Fields::new();
        fields.append("Accept-Encoding", value.as_bytes().to_vec());
        let mut options = http1();
        options.response_decoding(&codings).unwrap();
        let response = network
            .http_start(Request::new("GET", url).fields(fields), options)
            .unwrap();
        assert_eq!(response.status().await.unwrap(), 204);
        let (head, _) = server.await.unwrap();
        assert!(
            head.contains(&format!("Accept-Encoding: {value}\r\n")),
            "{head:?}"
        );
        assert_eq!(
            head.to_ascii_lowercase()
                .matches("accept-encoding:")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn compression_declarations_are_required_and_wire_response_can_remain_encoded() {
    let app = Router::new()
        .route(
            "/gzip",
            get(|| async { ([("content-encoding", "gzip")], GZIP_BODY) }),
        )
        .route(
            "/unknown",
            get(|| async { ([("content-encoding", "custom")], GZIP_BODY) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/gzip", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let plain = network
        .http_start(Request::new("GET", &url), http1())
        .unwrap();
    assert_eq!(read_all(plain.as_ref()).await, GZIP_BODY);
    let unknown_url = url.replace("/gzip", "/unknown");
    let unknown = network
        .http_start(Request::new("GET", unknown_url), http1())
        .unwrap();
    let headers = unknown.headers().await.unwrap();
    assert!(
        headers
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case("content-encoding") && f.bytes == b"custom")
    );
    assert_eq!(read_all(unknown.as_ref()).await, GZIP_BODY);
    let mut decoding = http1();
    decoding.response_decoding(&[Coding::Gzip]).unwrap();
    assert!(
        network
            .http_start(Request::new("GET", &url), decoding)
            .is_err()
    );
    let mut encoding = http1();
    encoding.request_encoding(Coding::Gzip).unwrap();
    assert!(
        network
            .http_start(
                Request::new("POST", &url).body(b"body".to_vec()),
                encoding.clone()
            )
            .is_err()
    );
    let mut fields = Fields::new();
    fields.append("Content-Encoding", b"br".to_vec());
    assert!(
        network
            .http_start(
                Request::new("POST", &url)
                    .fields(fields)
                    .body(b"body".to_vec()),
                encoding
            )
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn fixed_length_redirects_preserve_body_and_rewrite_removes_body_headers() {
    let (tx, mut rx) = mpsc::channel(2);
    let app = Router::new().fallback(move |request: axum::extract::Request| {
        let tx = tx.clone();
        async move {
            let (parts, body) = request.into_parts();
            let path = parts.uri.path().to_owned();
            let body = axum::body::to_bytes(body, 1024).await.unwrap();
            if path == "/temporary" {
                return axum::response::Redirect::temporary("/received").into_response();
            }
            if path == "/see-other" {
                return axum::response::Redirect::to("/received").into_response();
            }
            tx.send((parts, body)).await.unwrap();
            axum::http::StatusCode::NO_CONTENT.into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&base, Arc::new(VendorWebSocketPool::default()));
    for path in ["temporary", "see-other"] {
        let mut fields = Fields::new();
        fields.append("Content-Type", b"application/json".to_vec());
        let response = network
            .http_start(
                Request::new("POST", format!("{base}/{path}"))
                    .fields(fields)
                    .body(b"payload".to_vec()),
                http1(),
            )
            .unwrap();
        assert_eq!(response.status().await.unwrap(), 204);
        let (parts, body) = rx.recv().await.unwrap();
        if path == "temporary" {
            assert_eq!(parts.method, axum::http::Method::POST);
            assert_eq!(body.as_ref(), b"payload");
            assert_eq!(parts.headers["content-type"], "application/json");
        } else {
            assert_eq!(parts.method, axum::http::Method::GET);
            assert!(body.is_empty());
            assert!(!parts.headers.contains_key("content-type"));
            assert!(!parts.headers.contains_key("content-length"));
        }
    }
    server.abort();
}

#[tokio::test]
async fn cross_origin_redirect_with_body_is_rejected_before_destination_io() {
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination_url = format!("http://{}/received", destination.local_addr().unwrap());
    let app = Router::new().route(
        "/",
        axum::routing::post(move || {
            let destination_url = destination_url.clone();
            async move { axum::response::Redirect::temporary(&destination_url) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let destination_origin = format!("http://{}", destination.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let source_origin = url::Url::parse(&url)
        .unwrap()
        .origin()
        .ascii_serialization();
    network.origins = crate::plugin::permissions::NetworkPolicy::compile([
        crate::plugin::permissions::NetworkOrigin::Exact(source_origin),
        crate::plugin::permissions::NetworkOrigin::Exact(destination_origin),
    ])
    .unwrap();
    let response = network
        .http_start(Request::new("POST", url).body(b"private".to_vec()), http1())
        .unwrap();
    assert!(response.status().await.is_err());
    assert_eq!(
        destination.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    server.abort();
}

#[tokio::test]
async fn invalid_request_fields_fail_before_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    for (name, value) in [
        ("bad name", &b"x"[..]),
        ("x-header", &b"bad\r\nvalue"[..]),
        ("Proxy-Authorization", &b"secret"[..]),
        ("Host", &b"other.example"[..]),
        ("Content-Length", &b"99"[..]),
    ] {
        let mut fields = Fields::new();
        fields.append(name, value.to_vec());
        let failure = match network.http_start(
            Request::new("POST", &url)
                .fields(fields)
                .body(b"body".to_vec()),
            http1(),
        ) {
            Err(failure) => failure,
            Ok(_) => panic!("invalid {name} accepted"),
        };
        assert!(matches!(failure.kind, ErrorKind::Invalid), "{name}");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn invalid_websocket_fields_fail_before_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    for (name, value) in [
        ("Host", "other.example"),
        ("Proxy-Connection", "close"),
        ("Sec-WebSocket-Key", "not-a-slot"),
    ] {
        let mut fields = Fields::new();
        fields.append(name, value.as_bytes().to_vec());
        let failure = match network
            .ws_connect(ConnectRequest::new(&url).fields(fields), Options::new())
            .await
        {
            Err(failure) => failure,
            Ok(_) => panic!("invalid {name} accepted"),
        };
        assert!(matches!(failure.kind, ErrorKind::Invalid), "{name}");
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn compressed_content_length_is_checked_against_wire_body() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let body =
        br#"{"messages":[{"role":"user","content":"synthetic payload"}],"stream":true}"#.to_vec();
    let mut options = http1();
    options.request_encoding(Coding::Gzip).unwrap();
    let encoded = http::encode(body.clone().into(), &options).await.unwrap();
    assert_ne!(encoded.len(), body.len());

    let mut malformed = Fields::new();
    malformed.append("Content-Encoding", b"gzip".to_vec());
    malformed.append("Content-Length", b"not-a-length".to_vec());
    let failure = match network.http_start(
        Request::new("POST", &url)
            .fields(malformed)
            .body(body.clone()),
        options.clone(),
    ) {
        Err(failure) => failure,
        Ok(_) => panic!("malformed length admitted while awaiting content encoding"),
    };
    assert!(matches!(failure.kind, ErrorKind::Invalid));

    let mut fields = Fields::new();
    fields.append("Content-Encoding", b"gzip".to_vec());
    fields.append("Content-Length", body.len().to_string().into_bytes());
    let response = network
        .http_start(
            Request::new("POST", &url).fields(fields).body(body.clone()),
            options.clone(),
        )
        .unwrap();
    let failure = match response.status().await {
        Err(failure) => failure,
        Ok(_) => panic!("bad encoded length accepted"),
    };
    assert!(matches!(failure.kind, ErrorKind::Invalid));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = capture_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        request
    });
    let mut fields = Fields::new();
    fields.append("Accept", b"text/event-stream".to_vec());
    fields.append("Content-Encoding", b"gzip".to_vec());
    fields.slot("Content-Length");
    fields.append("Accept-Encoding", b"gzip, compress, deflate, br".to_vec());
    fields.slot("Host");
    options
        .response_decoding(&[Coding::Gzip, Coding::Deflate, Coding::Br])
        .unwrap();
    let response = network
        .http_start(
            Request::new("POST", &url).fields(fields).body(body.clone()),
            options,
        )
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 204);
    let (head, wire_body) = server.await.unwrap();
    assert_eq!(
        head,
        format!(
            "POST / HTTP/1.1\r\nAccept: text/event-stream\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nAccept-Encoding: gzip, compress, deflate, br\r\nHost: {}\r\n\r\n",
            wire_body.len(),
            url::Url::parse(&url).unwrap().authority(),
        )
    );
    assert_eq!(wire_body, encoded.as_ref());
    use tokio::io::AsyncReadExt;
    let mut decoder =
        async_compression::tokio::bufread::GzipDecoder::new(std::io::Cursor::new(&wire_body));
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).await.unwrap();
    assert_eq!(decoded, body);
    assert_eq!(decoder.into_inner().position() as usize, wire_body.len());
}

#[tokio::test]
async fn chunked_wire_framing_and_invalid_header_combinations() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for (payload, encoding) in [
            (Vec::new(), ""),
            (Vec::new(), "chunked"),
            (
                (0..=255).cycle().take(128 * 1024 + 19).collect::<Vec<u8>>(),
                "",
            ),
            (
                (0..=255).cycle().take(128 * 1024 + 19).collect::<Vec<u8>>(),
                "chunked",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/chunked", listener.local_addr().unwrap());
            let network = network(&url, Arc::new(VendorWebSocketPool::default()));
            for invalid in [
                vec![("Transfer-Encoding", "gzip")],
                vec![("Transfer-Encoding", " ")],
                vec![("Transfer-Encoding", "chunked"), ("Content-Length", "7")],
                vec![("Transfer-Encoding", ""), ("Content-Length", "7")],
                vec![
                    ("Transfer-Encoding", "chunked"),
                    ("transfer-encoding", "chunked"),
                ],
            ] {
                let mut fields = Fields::new();
                for (name, value) in invalid {
                    fields.append(name, value.as_bytes().to_vec());
                }
                let failure = match network.http_start(
                    Request::new("POST", &url)
                        .fields(fields)
                        .body(b"payload".to_vec()),
                    http1(),
                ) {
                    Err(failure) => failure,
                    Ok(_) => panic!("invalid fields accepted"),
                };
                assert!(matches!(failure.kind, ErrorKind::Invalid));
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), listener.accept())
                        .await
                        .is_err()
                );
            }
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                let mut head = String::new();
                loop {
                    line.clear();
                    assert_ne!(
                        socket.read_line(&mut line).await.unwrap(),
                        0,
                        "EOF before end of request head"
                    );
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = Vec::new();
                loop {
                    line.clear();
                    assert_ne!(
                        socket.read_line(&mut line).await.unwrap(),
                        0,
                        "EOF before final chunk"
                    );
                    let size = usize::from_str_radix(line.trim(), 16).unwrap();
                    let start = body.len();
                    body.resize(start + size, 0);
                    socket.read_exact(&mut body[start..]).await.unwrap();
                    let mut crlf = [0; 2];
                    socket.read_exact(&mut crlf).await.unwrap();
                    assert_eq!(&crlf, b"\r\n");
                    if size == 0 {
                        break;
                    }
                }
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
                (head, body)
            });
            let mut fields = Fields::new();
            fields.append("X-Before", b"one".to_vec());
            fields.append("tRaNsFeR-EnCoDiNg", encoding.as_bytes().to_vec());
            fields.append("x-After", b"two".to_vec());
            let response = network
                .http_start(
                    Request::new("POST", url)
                        .fields(fields)
                        .body(payload.clone()),
                    http1(),
                )
                .unwrap();
            assert_eq!(response.status().await.unwrap(), 204);
            let (head, body) = server.await.unwrap();
            assert!(
                head.contains("X-Before: one\r\ntRaNsFeR-EnCoDiNg: chunked\r\nx-After: two\r\n"),
                "{head:?}"
            );
            assert!(!head.to_ascii_lowercase().contains("content-length:"));
            assert_eq!(body, payload);
        }
    })
    .await
    .expect("chunked request did not complete");
}

#[tokio::test]
async fn chunked_redirect_preserves_encoded_body_or_removes_all_body_headers() {
    use tokio::io::AsyncReadExt;
    let (tx, mut rx) = mpsc::channel(2);
    let app = Router::new()
        .route(
            "/temporary",
            axum::routing::post(|| async { axum::response::Redirect::temporary("/received") }),
        )
        .route(
            "/see-other",
            axum::routing::post(|| async { axum::response::Redirect::to("/received") }),
        )
        .route(
            "/received",
            axum::routing::any(
                move |method: axum::http::Method,
                      headers: axum::http::HeaderMap,
                      body: bytes::Bytes| {
                    let tx = tx.clone();
                    async move {
                        tx.send((method, headers, body)).await.unwrap();
                        axum::http::StatusCode::NO_CONTENT
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&base, Arc::new(VendorWebSocketPool::default()));
    let original = b"preserve an encoded body across redirects";
    for path in ["temporary", "see-other"] {
        let mut fields = Fields::new();
        fields.append("Transfer-Encoding", b"chunked".to_vec());
        fields.append("Content-Type", b"application/json".to_vec());
        fields.append("Content-Encoding", b"gzip".to_vec());
        let mut options = http1();
        options.request_encoding(Coding::Gzip).unwrap();
        let response = network
            .http_start(
                Request::new("POST", format!("{base}/{path}"))
                    .fields(fields)
                    .body(original.to_vec()),
                options,
            )
            .unwrap();
        assert_eq!(response.status().await.unwrap(), 204);
        let (method, headers, body) = rx.recv().await.unwrap();
        if path == "temporary" {
            assert_eq!(method, axum::http::Method::POST);
            assert_eq!(headers["transfer-encoding"], "chunked");
            assert!(!headers.contains_key("content-length"));
            assert_eq!(headers["content-encoding"], "gzip");
            let mut decoded = Vec::new();
            async_compression::tokio::bufread::GzipDecoder::new(body.as_ref())
                .read_to_end(&mut decoded)
                .await
                .unwrap();
            assert_eq!(decoded, original);
        } else {
            assert_eq!(method, axum::http::Method::GET);
            assert!(body.is_empty());
            assert!(!headers.contains_key("transfer-encoding"));
            assert!(!headers.contains_key("content-encoding"));
            assert!(!headers.contains_key("content-type"));
        }
    }
    server.abort();
}

#[tokio::test]
async fn gzip_request_encoding_survives_a_307_redirect() {
    use tokio::io::AsyncReadExt;
    let (tx, mut rx) = mpsc::channel(1);
    let app = Router::new()
        .route(
            "/redirect",
            axum::routing::post(|| async { axum::response::Redirect::temporary("/received") }),
        )
        .route(
            "/received",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
                let tx = tx.clone();
                async move {
                    tx.send((headers, body)).await.unwrap();
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&base, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append("Content-Encoding", b"gzip".to_vec());
    let mut options = http1();
    options.request_encoding(Coding::Gzip).unwrap();
    let response = network
        .http_start(
            Request::new("POST", format!("{base}/redirect"))
                .fields(fields)
                .body(b"replay this body".to_vec()),
            options,
        )
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 204);
    let (headers, body) = rx.recv().await.unwrap();
    assert_eq!(headers["content-encoding"], "gzip");
    let mut decoded = Vec::new();
    async_compression::tokio::bufread::GzipDecoder::new(body.as_ref())
        .read_to_end(&mut decoded)
        .await
        .unwrap();
    assert_eq!(decoded, b"replay this body");
    server.abort();
}

#[tokio::test]
async fn decoded_response_rejects_unknown_and_truncated_codings() {
    let app = Router::new()
        .route(
            "/unknown",
            get(|| async { ([("content-encoding", "custom")], GZIP_BODY) }),
        )
        .route(
            "/truncated",
            get(|| async {
                (
                    [("content-encoding", "gzip")],
                    &GZIP_BODY[..GZIP_BODY.len() - 5],
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&base, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append("Accept-Encoding", b"gzip".to_vec());
    let mut options = http1();
    options.response_decoding(&[Coding::Gzip]).unwrap();
    let unknown = network
        .http_start(
            Request::new("GET", format!("{base}/unknown")).fields(fields.clone()),
            options.clone(),
        )
        .unwrap();
    assert!(unknown.status().await.is_err());
    let truncated = network
        .http_start(
            Request::new("GET", format!("{base}/truncated")).fields(fields),
            options,
        )
        .unwrap();
    assert_eq!(truncated.status().await.unwrap(), 200);
    loop {
        match truncated.read_body().await {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("truncated gzip must not be reported as EOF"),
            Err(_) => break,
        }
    }
    server.abort();
}

#[tokio::test]
async fn gzip_response_is_decoded_in_bounded_chunks() {
    use tokio::io::AsyncWriteExt;
    let expected = vec![b'x'; 128 * 1024 + 17];
    let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
    encoder.write_all(&expected).await.unwrap();
    encoder.shutdown().await.unwrap();
    let compressed = encoder.into_inner();
    let app = Router::new().route(
        "/",
        get(move || {
            let compressed = compressed.clone();
            async move { ([("content-encoding", "gzip")], compressed) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let mut fields = Fields::new();
    fields.append("Accept-Encoding", b"gzip".to_vec());
    let mut options = http1();
    options.response_decoding(&[Coding::Gzip]).unwrap();
    let response = network
        .http_start(Request::new("GET", url).fields(fields), options)
        .unwrap();
    let mut decoded = Vec::new();
    let mut chunks = 0;
    while let Some(chunk) = response.read_body().await.unwrap() {
        assert!(!chunk.is_empty() && chunk.len() <= 16 * 1024);
        chunks += 1;
        decoded.extend(chunk);
    }
    assert!(chunks > 1);
    assert_eq!(decoded, expected);
    server.abort();
}

#[tokio::test]
async fn multi_member_zstd_and_gzip_responses_decode_completely_and_reject_truncated_tail() {
    use tokio::io::AsyncWriteExt;

    async fn zstd_frame(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = async_compression::tokio::write::ZstdEncoder::new(Vec::new());
        encoder.write_all(bytes).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder.into_inner()
    }
    async fn gzip_member(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
        encoder.write_all(bytes).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder.into_inner()
    }

    let part_one = br#"{"models":[{"slug":"gpt-6.2-sol","description":""#;
    let part_two = br#"multi-frame-body"}]}"#;
    let expected = [part_one.as_slice(), part_two.as_slice()].concat();

    let mut multi_zstd = zstd_frame(part_one).await;
    multi_zstd.extend(zstd_frame(part_two).await);

    let mut truncated_tail_zstd = zstd_frame(part_one).await;
    let second_frame = zstd_frame(part_two).await;
    truncated_tail_zstd.extend(&second_frame[..second_frame.len() - 3]);

    let mut multi_gzip = gzip_member(part_one).await;
    multi_gzip.extend(gzip_member(part_two).await);
    let multi_xgzip = multi_gzip.clone();

    let app = Router::new()
        .route(
            "/zstd-multi",
            get(move || {
                let body = multi_zstd.clone();
                async move { ([("content-encoding", "zstd")], body) }
            }),
        )
        .route(
            "/zstd-truncated-tail",
            get(move || {
                let body = truncated_tail_zstd.clone();
                async move { ([("content-encoding", "zstd")], body) }
            }),
        )
        .route(
            "/gzip-multi",
            get(move || {
                let body = multi_gzip.clone();
                async move { ([("content-encoding", "gzip")], body) }
            }),
        )
        .route(
            "/xgzip-multi",
            get(move || {
                let body = multi_xgzip.clone();
                async move { ([("content-encoding", "x-gzip")], body) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = network(&base, Arc::new(VendorWebSocketPool::default()));

    let mut fields = Fields::new();
    fields.append("Accept-Encoding", b"zstd,gzip".to_vec());
    let mut options = http1();
    options
        .response_decoding(&[Coding::Zstd, Coding::Gzip])
        .unwrap();

    for path in ["/zstd-multi", "/gzip-multi", "/xgzip-multi"] {
        let response = network
            .http_start(
                Request::new("GET", format!("{base}{path}")).fields(fields.clone()),
                options.clone(),
            )
            .unwrap();
        assert_eq!(response.status().await.unwrap(), 200);
        let mut decoded = Vec::new();
        while let Some(chunk) = response.read_body().await.unwrap() {
            decoded.extend(chunk);
        }
        assert_eq!(decoded, expected, "{path} must decode all members/frames");
    }

    let truncated = network
        .http_start(
            Request::new("GET", format!("{base}/zstd-truncated-tail")).fields(fields),
            options,
        )
        .unwrap();
    assert_eq!(truncated.status().await.unwrap(), 200);
    loop {
        match truncated.read_body().await {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("truncated second zstd frame must not report EOF"),
            Err(_) => break,
        }
    }

    server.abort();
}

#[tokio::test]
async fn host_validates_options_before_http_or_websocket_io() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/");
    let host_network = network(&url, Arc::new(VendorWebSocketPool::default()));
    assert!(host_network.validate_net_option("shape", "default").is_ok());
    for (key, value) in [
        ("shape", "does-not-exist"),
        ("http.version", "http3"),
        ("ws.reuse-max-age-millis", "18446744073709551616"),
        ("future.option", "x"),
    ] {
        assert!(
            host_network.validate_net_option(key, value).is_err(),
            "{key}={value}"
        );
    }
    let mut options = Options::new();
    options.set("future.option", "x").unwrap();
    assert!(
        host_network
            .http_start(Request::new("GET", &url), options.clone())
            .is_err()
    );
    let ws_url = format!("ws://{address}/");
    let ws_network = network(&ws_url, Arc::new(VendorWebSocketPool::default()));
    assert!(
        ws_network
            .ws_connect(ConnectRequest::new(ws_url), options)
            .await
            .is_err()
    );
    assert_eq!(
        listener.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn cancellation_interrupts_pending_http_response() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let network = network(&url, Arc::new(VendorWebSocketPool::default()));
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        capture_request(&mut socket).await;
        let _ = seen_tx.send(());
        std::future::pending::<()>().await;
    });
    let response = network
        .http_start(Request::new("GET", url), http1())
        .unwrap();
    let waiting = tokio::spawn(async move { response.status().await });
    tokio::time::timeout(Duration::from_secs(2), seen_rx)
        .await
        .unwrap()
        .unwrap();
    network.cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error.kind,
        stravia_vendor_sdk::ErrorKind::Cancelled
    ));
    server.abort();
}

#[test]
fn wire_payloads_preserve_text_media_and_non_utf8_websocket_messages() {
    let media = r#"{"image":"data:image/png;base64,AAECA/8="}"#;
    assert_eq!(
        bytes_value(media.as_bytes()),
        serde_json::Value::String(media.into())
    );
    assert_eq!(
        bytes_value(&[0xff, 0x00, 0x80]),
        serde_json::json!({"encoding": "base64", "data": "/wCA"})
    );

    let text = WebSocketMessage::Text("ws-雪".into());
    assert_eq!(ws_message_type(&text), "text");
    assert_eq!(ws_payload(&text), "ws-雪");
    let binary = WebSocketMessage::Binary(vec![0xff, 0x00, 0x80]);
    assert_eq!(ws_message_type(&binary), "binary");
    assert_eq!(
        ws_payload(&binary),
        serde_json::json!({"encoding": "base64", "data": "/wCA"})
    );
}

#[tokio::test]
async fn requested_age_retires_original_connection_and_requires_full_request() {
    let mut server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);

    round_trip_and_park_with_age(&network, &server.url, "first", Some(55 * 60 * 1000)).await;
    for (elapsed, previous, next) in [
        (20 * 60, "first", "second"),
        (20 * 60, "second", "third"),
        (14 * 60, "third", "latest"),
    ] {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        tokio::time::resume();
        let socket = require_tip_with_age(
            &network,
            &server.url,
            previous,
            Vec::new(),
            Some(60 * 60 * 1000),
        )
        .await
        .expect("continuation available before requested retirement");
        complete_and_park(&socket, next, Some(next)).await;
    }
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert!(server.closed.try_recv().is_err());

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("idle connection released at its original requested 55-minute deadline")
        .expect("upstream observed retirement without a new request");
    let error = require_tip(&network, &server.url, "latest", Vec::new())
        .await
        .err()
        .expect("retired connection-local tip must be unavailable");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);

    round_trip_and_park(&network, &server.url, "full-request").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn requested_age_does_not_expire_default_upstream_connections() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let generic = network(&server.url, Arc::clone(&pool));
    let requested = generic.clone().with_websocket_pool(
        pool,
        "test-scope".into(),
        Some("another-affinity".into()),
    );
    round_trip_and_park(&generic, &server.url, "generic-tip").await;
    round_trip_and_park_with_age(
        &requested,
        &server.url,
        "requested-tip",
        Some(55 * 60 * 1000),
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(55 * 60)).await;
    tokio::time::resume();

    let socket = require_tip(&generic, &server.url, "generic-tip", Vec::new())
        .await
        .expect("generic upstream retains its 60-minute lifetime");
    complete_and_park(&socket, "generic-still-live", Some("generic-still-live")).await;
    let error = require_tip(&requested, &server.url, "requested-tip", Vec::new())
        .await
        .err()
        .expect("requested-age tip retired independently in the shared pool");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn requested_age_inflight_response_completes_without_reparking_retired_tip() {
    let mut server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);
    round_trip_and_park_with_age(&network, &server.url, "original-tip", Some(55 * 60 * 1000)).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(54 * 60)).await;
    tokio::time::resume();
    let socket = require_tip(&network, &server.url, "original-tip", Vec::new())
        .await
        .expect("checkout before retirement");
    socket
        .send(WebSocketMessage::Text("delayed-response".into()))
        .await
        .expect("start response before retirement");
    server.response_waiting.notified().await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2 * 60)).await;
    tokio::time::resume();
    assert!(
        server.closed.try_recv().is_err(),
        "retirement must not close an in-flight response"
    );
    let error = require_tip(&network, &server.url, "original-tip", Vec::new())
        .await
        .err()
        .expect("exclusive checkout leaves no available original tip");
    assert_local_miss(error);
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    round_trip_and_park(&network, &server.url, "new-tip").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);

    server.response_release.notify_one();
    assert!(matches!(
        socket.next().await.expect("finish response after 55 minutes"),
        Some(WebSocketMessage::Text(text)) if text == "ack:delayed-response"
    ));
    let (released, resumed) = tokio::join!(
        socket.close(Some("expired-tip".into())),
        require_tip(&network, &server.url, "expired-tip", Vec::new()),
    );
    released.expect("release expired response");
    assert!(
        !network
            .response_continuation_available
            .load(Ordering::Acquire)
    );
    let error = resumed
        .err()
        .expect("expired park must not restore a continuation tip");
    assert_local_miss(error);
    let fresh = require_tip(&network, &server.url, "new-tip", Vec::new())
        .await
        .expect("concurrent fresh connection remains reusable");
    complete_and_park(&fresh, "fresh-continuation", Some("fresh-continuation")).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn requested_age_active_connection_keeps_sixty_minute_limit() {
    let server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    let socket = checkout_with_age(&network, &server.url, Some(55 * 60 * 1000)).await;
    tokio::time::pause();
    tokio::time::advance(MAX_WEBSOCKET_AGE).await;
    let error = socket
        .send(WebSocketMessage::Text("past-active-limit".into()))
        .await
        .expect_err("requested reuse age retains the 60-minute active hard limit");
    tokio::time::resume();
    assert_eq!(
        error.kind.model_error_kind(),
        Some(AiErrorKind::ServiceUnavailable)
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn requested_age_zero_disables_reuse_and_continuation() {
    let mut server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    round_trip_and_park(&network, &server.url, "existing-tip").await;

    // A full request with zero age must not borrow even an otherwise reusable socket.
    round_trip_and_park_with_age(&network, &server.url, "zero-tip", Some(0)).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("zero-age socket released immediately")
        .expect("upstream observed zero-age release");
    assert_local_miss(
        require_tip(&network, &server.url, "zero-tip", Vec::new())
            .await
            .err()
            .expect("zero-age completed response cannot be reused"),
    );
    assert_local_miss(
        require_tip_with_age(&network, &server.url, "existing-tip", Vec::new(), Some(0))
            .await
            .err()
            .expect("zero-age continuation cannot borrow an existing socket"),
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    round_trip_and_park(&network, &server.url, "full-request").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn requested_age_above_sixty_minutes_is_capped() {
    let mut server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    round_trip_and_park_with_age(&network, &server.url, "first", Some(u64::MAX)).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(59 * 60)).await;
    tokio::time::resume();
    let socket = require_tip_with_age(&network, &server.url, "first", Vec::new(), Some(u64::MAX))
        .await
        .expect("capped socket remains reusable before sixty minutes");
    complete_and_park(&socket, "latest", Some("latest")).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("capped socket released at sixty minutes")
        .expect("upstream observed capped release");
    assert_local_miss(
        require_tip(&network, &server.url, "latest", Vec::new())
            .await
            .err()
            .expect("requested age cannot exceed the sixty-minute cap"),
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn requested_age_shorter_checkout_tightens_original_deadline() {
    let mut server = test_server().await;
    let network = network(&server.url, Arc::new(VendorWebSocketPool::default()));
    round_trip_and_park(&network, &server.url, "first").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20 * 60)).await;
    tokio::time::resume();
    let socket = require_tip_with_age(
        &network,
        &server.url,
        "first",
        Vec::new(),
        Some(55 * 60 * 1000),
    )
    .await
    .expect("shorter checkout remains before original handshake deadline");
    complete_and_park(&socket, "shortened", Some("shortened")).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(34 * 60)).await;
    tokio::time::resume();
    let socket = require_tip(&network, &server.url, "shortened", Vec::new())
        .await
        .expect("default checkout cannot extend the shortened deadline");
    complete_and_park(&socket, "latest", Some("latest")).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("shortened socket retires at handshake plus fifty-five minutes")
        .expect("upstream observed shortened release");
    assert_local_miss(
        require_tip(&network, &server.url, "latest", Vec::new())
            .await
            .err()
            .expect("shortened tip unavailable"),
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn requested_age_shorter_checkout_retires_only_matching_affinity() {
    let mut server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let matching = network(&server.url, Arc::clone(&pool));
    let other = matching.clone().with_websocket_pool(
        pool,
        "test-scope".into(),
        Some("another-affinity".into()),
    );
    // Identical tips ensure that affinity, not the response ID, isolates retirement.
    round_trip_and_park(&matching, &server.url, "shared-tip").await;
    round_trip_and_park(&other, &server.url, "shared-tip").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30 * 60)).await;
    tokio::time::resume();
    assert_local_miss(
        require_tip_with_age(
            &matching,
            &server.url,
            "shared-tip",
            Vec::new(),
            Some(20 * 60 * 1000),
        )
        .await
        .err()
        .expect("shorter requested age retires matching socket immediately"),
    );
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("matching socket released on shortened checkout")
        .expect("upstream observed matching release");
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    let socket = require_tip(&other, &server.url, "shared-tip", Vec::new())
        .await
        .expect("different affinity retains its original default lifetime");
    complete_and_park(&socket, "other-latest", Some("other-latest")).await;
    assert!(server.closed.try_recv().is_err());
    round_trip_and_park(&matching, &server.url, "full-request").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn repeated_reuse_does_not_extend_the_connection_lifetime() {
    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);

    round_trip_and_park(&network, &server.url, "first").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20 * 60)).await;
    tokio::time::resume();
    round_trip_and_park(&network, &server.url, "second").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20 * 60)).await;
    tokio::time::resume();
    round_trip_and_park(&network, &server.url, "third").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(15 * 60)).await;
    tokio::time::resume();
    let socket = checkout(&network, &server.url).await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    let send = socket
        .send(WebSocketMessage::Text("past-max-age".into()))
        .await;
    tokio::time::resume();

    assert!(
        send.is_err(),
        "an actively checked-out socket must stop at its original max-age"
    );
}

#[tokio::test]
async fn requested_age_none_releases_parked_socket_at_sixty_minutes() {
    let mut server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let network = network(&server.url, pool);

    round_trip_and_park(&network, &server.url, "only-request").await;
    assert!(server.closed.try_recv().is_err());

    let boundary_margin = Duration::from_secs(5 * 60);
    tokio::time::pause();
    tokio::time::advance(MAX_WEBSOCKET_AGE - boundary_margin).await;
    tokio::task::yield_now().await;
    assert!(server.closed.try_recv().is_err());

    tokio::time::advance(boundary_margin).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(1), server.closed.recv())
        .await
        .expect("idle socket close notification before timeout")
        .expect("local upstream observed socket release");
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_start_and_websocket_expand_deferred_inline_media_body_only() {
    use async_trait::async_trait;
    use base64::Engine as _;
    use bytes::Bytes;
    use std::collections::HashMap;
    use stravia_runtime_contract::Principal;
    use stravia_runtime_contract::artifact::{
        ArtifactByteStream, ArtifactDownload, ArtifactError, ArtifactId, ArtifactReader,
        ArtifactRef, ArtifactSettings, ArtifactStore,
    };

    struct InlineStubStore {
        blobs: HashMap<ArtifactId, (String, Bytes)>,
    }

    #[async_trait]
    impl ArtifactStore for InlineStubStore {
        async fn configure(&self, _settings: &ArtifactSettings) -> Result<(), ArtifactError> {
            Ok(())
        }

        async fn ingest(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _mime_type: &str,
            _declared_size: Option<u64>,
            _stream: ArtifactByteStream,
            _retention: Duration,
        ) -> Result<ArtifactRef, ArtifactError> {
            unreachable!()
        }

        async fn download(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }

        async fn download_relay(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }

        async fn read_download(&self, _token: &str) -> Result<ArtifactReader, ArtifactError> {
            unreachable!()
        }

        async fn read_bytes(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(ArtifactRef, Bytes), ArtifactError> {
            let (mime, bytes) = self.blobs.get(id).ok_or(ArtifactError::NotFound)?;
            Ok((
                ArtifactRef {
                    id: id.clone(),
                    mime_type: mime.clone(),
                    size: bytes.len() as u64,
                },
                bytes.clone(),
            ))
        }

        async fn open(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
        ) -> Result<ArtifactReader, ArtifactError> {
            unreachable!()
        }

        async fn extend_retention(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(), ArtifactError> {
            Ok(())
        }

        async fn sweep_expired(&self) -> Result<u64, ArtifactError> {
            Ok(0)
        }
    }

    let id = ArtifactId::new("d".repeat(64));
    // 1.5 MiB synthetic blob to verify multi-megabyte body expansion + exact Content-Length slot.
    let raw_blob = Bytes::from(vec![0xABu8; 1_500_000]);
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_blob);
    let store = Arc::new(InlineStubStore {
        blobs: HashMap::from([(id.clone(), ("image/png".into(), raw_blob.clone()))]),
    });

    let mut registry = crate::media::inline_registry::InlineMediaRegistry::new();
    let token = registry.register(
        id,
        raw_blob.len() as u64,
        store,
        Principal::new("key-inline"),
        Duration::from_secs(60),
    );
    let registry = Arc::new(registry);

    // 1. Verify HTTP POST expands body, sets exact expanded Content-Length, and never expands headers.
    let captured = Arc::new(parking_lot::Mutex::new(None::<(String, String, Vec<u8>)>));
    let captured_handler = Arc::clone(&captured);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/upload",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: Bytes| {
                let captured = Arc::clone(&captured_handler);
                async move {
                    let content_len = headers
                        .get("content-length")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let echo_hdr = headers
                        .get("x-handle-header")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    *captured.lock() = Some((content_len, echo_hdr, body.to_vec()));
                    axum::http::StatusCode::OK
                }
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::disable());
    let http_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let http_url = format!("http://{address}/upload");
    let http_net = network(&http_url, Arc::new(VendorWebSocketPool::default()))
        .with_inline_media(Some(Arc::clone(&registry)));
    let mut headers = Fields::new();
    headers.slot("Content-Length");
    headers.append("content-type", "application/json");
    headers.append("x-handle-header", token.as_str());
    let body_json = serde_json::json!({ "data": token });
    let response = http_net
        .http_start(
            Request {
                method: "POST".into(),
                url: http_url.clone(),
                headers,
                body: serde_json::to_vec(&body_json).unwrap(),
            },
            Options::new(),
        )
        .expect("start deferred-media HTTP request");
    assert_eq!(response.status().await.unwrap(), 200);
    let (content_len, echo_hdr, wire_body) = captured.lock().take().expect("captured HTTP request");
    assert_eq!(
        echo_hdr, token,
        "deferred inline handles must never be expanded inside HTTP headers"
    );
    assert_eq!(
        content_len,
        wire_body.len().to_string(),
        "Content-Length slot must reflect exact expanded body length"
    );
    let wire_json: serde_json::Value = serde_json::from_slice(&wire_body).unwrap();
    assert_eq!(wire_json["data"], expected_b64);

    // 1b. Compatibility: a plugin supplying a literal Content-Length equal to the unexpanded
    // template length gets updated to the exact expanded length; a wrong length still errors.
    let template_bytes = serde_json::to_vec(&body_json).unwrap();
    let mut literal_headers = Fields::new();
    literal_headers.append("Content-Length", template_bytes.len().to_string());
    literal_headers.append("content-type", "application/json");
    let literal_resp = http_net
        .http_start(
            Request {
                method: "POST".into(),
                url: http_url.clone(),
                headers: literal_headers,
                body: template_bytes.clone(),
            },
            Options::new(),
        )
        .expect("start literal Content-Length request");
    assert_eq!(literal_resp.status().await.unwrap(), 200);
    let (literal_cl, _, literal_wire_body) = captured
        .lock()
        .take()
        .expect("captured literal Content-Length request");
    assert_eq!(literal_cl, literal_wire_body.len().to_string());

    let mut wrong_headers = Fields::new();
    wrong_headers.append("Content-Length", "999");
    wrong_headers.append("content-type", "application/json");
    let wrong_resp = http_net
        .http_start(
            Request {
                method: "POST".into(),
                url: http_url,
                headers: wrong_headers,
                body: template_bytes,
            },
            Options::new(),
        )
        .expect("spawn mismatched Content-Length request");
    assert!(
        wrong_resp.status().await.is_err(),
        "genuinely mismatched literal Content-Length must still fail"
    );
    http_task.abort();

    // 2. Verify WebSocket text send expands deferred handles before transmission.
    let ws_server = test_server().await;
    let ws_net = network(&ws_server.url, Arc::new(VendorWebSocketPool::default()))
        .with_inline_media(Some(registry));
    let socket = checkout(&ws_net, &ws_server.url).await;
    socket
        .send(WebSocketMessage::Text(format!("{{\"img\":\"{token}\"}}")))
        .await
        .expect("send expanded WebSocket text frame");
    let reply = socket
        .next()
        .await
        .expect("read WebSocket echo")
        .expect("echo frame");
    let WebSocketMessage::Text(ack_text) = reply else {
        panic!("expected echoed text frame");
    };
    assert_eq!(ack_text, format!("ack:{{\"img\":\"{expected_b64}\"}}"));
}

#[tokio::test]
async fn compressed_http_request_records_uncompressed_json_for_dedup_and_oauth_redaction() {
    use async_compression::tokio::write::{GzipDecoder, ZstdDecoder};
    use tokio::io::AsyncWriteExt as _;

    // 1. 验证 RunObserver 链路下 gzip / zstd 压缩请求：
    //    - 上游收到合法压缩线字节与匹配的 Content-Encoding / Content-Length；
    //    - FlightRecorder 收到压缩前明文 JSON（payload_encoding = "json"），
    //      且滚动存储可正常触发 $stravia_content_ref 去重并无损导出。
    let repeated_prompt = "synthetic-prefix-block-".repeat(400);
    let payload_json = serde_json::json!({
        "model": "synthetic-model",
        "messages": [
            {"role": "system", "content": repeated_prompt},
            {"role": "user", "content": "hello"}
        ]
    });
    let payload_bytes = serde_json::to_vec(&payload_json).unwrap();

    for (coding, encoding_name) in [(Coding::Gzip, "gzip"), (Coding::Zstd, "zstd")] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = capture_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            req
        });

        let directory = tempfile::tempdir().unwrap();
        let pool = crate::test_support::migrated_sqlite_pool().await.unwrap();
        let observation = crate::interaction_observation::InteractionObservation::new(
            Some(pool),
            None,
            directory.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            true,
            crate::generation_chain::test_chain().await,
        )
        .await;
        let observer = observation
            .observe_ingress(crate::interaction_observation::IngressStart {
                id: format!("compressed-ingress-{encoding_name}"),
                method: "POST".into(),
                path: "/v1/responses".into(),
                protocol: "responses".into(),
            })
            .admit(
                crate::interaction_observation::RunStart {
                    id: format!("compressed-run-{encoding_name}"),
                    principal: "synthetic-owner".into(),
                    api_key_id: None,
                    api_key_name: None,
                    route_id: "synthetic-route".into(),
                    model_display_name: None,
                    ingress_protocol: "responses".into(),
                },
                crate::interaction_observation::AdmissionFacts {
                    client_request: stravia_runtime_contract::protocol::ir::AiRequest::new(
                        "synthetic-model",
                        vec![stravia_runtime_contract::protocol::ir::AiItem {
                            role: stravia_runtime_contract::protocol::ir::Role::System,
                            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                                Arc::new(repeated_prompt.clone()),
                            ),
                            tool_calls: None,
                            tool_call_id: None,
                            meta: None,
                        }],
                    )
                    .into(),
                    has_new_user: true,
                    has_matching_pending_tool_result: false,
                    generation_root_id: None,
                    generation_parent_id: None,
                },
            );
        let net =
            network(&url, Arc::new(VendorWebSocketPool::default())).with_observer(Some(observer));
        let mut options = http1();
        options.request_encoding(coding).unwrap();
        let mut headers = Fields::new();
        headers.append("Content-Type", b"application/json".to_vec());
        headers.append("Content-Encoding", encoding_name.as_bytes().to_vec());
        headers.slot("Content-Length");
        let response = net
            .http_start(
                Request::new("POST", &url)
                    .fields(headers)
                    .body(payload_bytes.clone()),
                options,
            )
            .unwrap();
        assert_eq!(response.status().await.unwrap(), 200);

        let (head, wire_body) = server.await.unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-encoding: {encoding_name}")),
            "wire headers must keep Content-Encoding: {encoding_name}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}", wire_body.len())),
            "Content-Length must equal compressed wire byte length"
        );
        assert_ne!(wire_body.as_slice(), payload_bytes.as_slice());

        // 解压线上字节必须精确还原原始 JSON。
        let decompressed = match coding {
            Coding::Gzip => {
                let mut decoder = GzipDecoder::new(Vec::new());
                decoder.write_all(&wire_body).await.unwrap();
                decoder.shutdown().await.unwrap();
                decoder.into_inner()
            }
            Coding::Zstd => {
                let mut decoder = ZstdDecoder::new(Vec::new());
                decoder.write_all(&wire_body).await.unwrap();
                decoder.shutdown().await.unwrap();
                decoder.into_inner()
            }
            _ => unreachable!(),
        };
        assert_eq!(decompressed, payload_bytes);

        observation.flush().await.unwrap();
        let records = captured_records(&observation).await;
        let req_record = records
            .iter()
            .find(|r| r["direction"] == "upstream_request" && r["message_type"] == "request")
            .expect("recorded upstream_request");
        assert_eq!(req_record["payload_encoding"], "json");
        let recorded_payload: serde_json::Value = serde_json::from_str(
            req_record["payload"]
                .as_str()
                .expect("recorded json payload text"),
        )
        .expect("recorded payload must be valid uncompressed JSON");
        assert_eq!(recorded_payload, payload_json);
        let recorded_headers = req_record["headers"].as_object().expect("headers object");
        assert!(recorded_headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-encoding") && value.as_str() == Some(encoding_name)
        }));

        // 验证落盘 FlightRecorder 存储确实触发了压缩/去重，且远小于原始长提示 JSON。
        fn dir_file_bytes(root: &std::path::Path) -> u64 {
            let mut total = 0u64;
            let Ok(entries) = std::fs::read_dir(root) else {
                return 0;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    total += dir_file_bytes(&path);
                } else if let Ok(meta) = entry.metadata() {
                    total += meta.len();
                }
            }
            total
        }
        let disk_bytes = dir_file_bytes(&directory.path().join("observation-debug"));
        assert!(
            disk_bytes > 0 && disk_bytes < (payload_bytes.len() as u64) / 2,
            "uncompressed JSON request should deduplicate repeated prompt in FlightRecorder ({encoding_name}: disk={disk_bytes}, raw={})",
            payload_bytes.len()
        );
        observation.shutdown().await;
    }

    // 2. 验证 OAuthAuth 脱敏模式下 gzip 请求仍执行字段级脱敏，不泄露明文或压缩态令牌。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = capture_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        req
    });
    let oauth_body = serde_json::to_vec(&serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": "synthetic-refresh-secret-value",
        "client_secret": "synthetic-client-secret-value"
    }))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let recorder =
        crate::flight_recorder::FlightRecorderEngine::new(directory.path().to_path_buf(), 7)
            .unwrap();
    let op = crate::flight_recorder::PlatformOpHandle::start(
        recorder.clone(),
        "oauth_refresh",
        Some("synthetic-provider".into()),
        None,
        7,
    );
    let net = network(&url, Arc::new(VendorWebSocketPool::default()))
        .with_operation_sink(Some(Arc::new(op.clone())));
    let mut options = http1();
    options.request_encoding(Coding::Gzip).unwrap();
    let mut headers = Fields::new();
    headers.append("Content-Type", b"application/json".to_vec());
    headers.append("Content-Encoding", b"gzip".to_vec());
    headers.slot("Content-Length");
    let response = net
        .http_start(
            Request::new("POST", &url)
                .fields(headers)
                .body(oauth_body.clone()),
            options,
        )
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 500);
    let _ = server.await.unwrap();
    op.finish_error("failed", "oauth token error", Some(500), false)
        .await;

    let detail = recorder
        .get_platform_error(op.op_id())
        .expect("platform error detail");
    let snap = recorder
        .snapshot(&detail.summary.trace_id, i64::MAX)
        .await
        .expect("oauth trace snapshot");
    let mut exported = Vec::new();
    crate::flight_recorder::materialize_snapshot_records(
        &snap,
        |_, _| Ok(None),
        |value| {
            exported.push(value);
            Ok(())
        },
    )
    .unwrap();
    let req_record = exported
        .iter()
        .find(|r| r["direction"] == "upstream_request" && r["message_type"] == "request")
        .expect("recorded oauth upstream_request");
    assert_eq!(req_record["payload_encoding"], "json");
    let serialized = serde_json::to_string(req_record).unwrap();
    assert!(
        !serialized.contains("synthetic-refresh-secret-value"),
        "compressed OAuth request refresh_token must be redacted in FlightRecorder"
    );
    assert!(
        !serialized.contains("synthetic-client-secret-value"),
        "compressed OAuth request client_secret must be redacted in FlightRecorder"
    );
    assert!(
        req_record["redactions"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("oauth_body"))),
        "compressed OAuth request should trigger oauth_body redaction kind: {req_record}"
    );
    recorder.shutdown().await;
}

#[tokio::test]
async fn compressed_http_request_with_inline_media_records_compact_placeholder_and_sends_expanded_compressed_wire()
 {
    use async_compression::tokio::write::GzipDecoder;
    use async_trait::async_trait;
    use base64::Engine as _;
    use bytes::Bytes;
    use std::collections::HashMap;
    use stravia_runtime_contract::Principal;
    use stravia_runtime_contract::artifact::{
        ArtifactByteStream, ArtifactDownload, ArtifactError, ArtifactId, ArtifactReader,
        ArtifactRef, ArtifactSettings, ArtifactStore,
    };
    use tokio::io::AsyncWriteExt as _;

    struct CompactStubStore {
        blobs: HashMap<ArtifactId, (String, Bytes)>,
    }

    #[async_trait]
    impl ArtifactStore for CompactStubStore {
        async fn configure(&self, _settings: &ArtifactSettings) -> Result<(), ArtifactError> {
            Ok(())
        }
        async fn ingest(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _mime_type: &str,
            _declared_size: Option<u64>,
            _stream: ArtifactByteStream,
            _retention: Duration,
        ) -> Result<ArtifactRef, ArtifactError> {
            unreachable!()
        }
        async fn download(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }
        async fn download_relay(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
            _settings: &ArtifactSettings,
        ) -> Result<ArtifactDownload, ArtifactError> {
            unreachable!()
        }
        async fn read_download(&self, _token: &str) -> Result<ArtifactReader, ArtifactError> {
            unreachable!()
        }
        async fn read_bytes(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(ArtifactRef, Bytes), ArtifactError> {
            let (mime, bytes) = self.blobs.get(id).ok_or(ArtifactError::NotFound)?;
            Ok((
                ArtifactRef {
                    id: id.clone(),
                    mime_type: mime.clone(),
                    size: bytes.len() as u64,
                },
                bytes.clone(),
            ))
        }
        async fn open(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
        ) -> Result<ArtifactReader, ArtifactError> {
            unreachable!()
        }
        async fn extend_retention(
            &self,
            _principal: &stravia_runtime_contract::DataPrincipal,
            _id: &ArtifactId,
            _retention: Duration,
        ) -> Result<(), ArtifactError> {
            Ok(())
        }
        async fn sweep_expired(&self) -> Result<u64, ArtifactError> {
            Ok(0)
        }
    }

    let id = ArtifactId::new("e".repeat(64));
    let raw_blob = Bytes::from(vec![0x5Au8; 64 * 1024]);
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_blob);
    let store = Arc::new(CompactStubStore {
        blobs: HashMap::from([(id.clone(), ("image/png".into(), raw_blob.clone()))]),
    });
    let mut registry = crate::media::inline_registry::InlineMediaRegistry::new();
    let token = registry.register(
        id,
        raw_blob.len() as u64,
        store,
        Principal::new("key-inline-gzip"),
        Duration::from_secs(60),
    );
    let registry = Arc::new(registry);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/upload", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = capture_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
            .await
            .unwrap();
        req
    });

    let directory = tempfile::tempdir().unwrap();
    let (observation, observer) = capture_observer(directory.path(), true).await;
    let net = network(&url, Arc::new(VendorWebSocketPool::default()))
        .with_observer(Some(observer))
        .with_inline_media(Some(registry));
    let mut options = http1();
    options.request_encoding(Coding::Gzip).unwrap();
    let mut headers = Fields::new();
    headers.append("Content-Type", b"application/json".to_vec());
    headers.append("Content-Encoding", b"gzip".to_vec());
    headers.slot("Content-Length");
    let template_json = serde_json::json!({ "data": token });
    let response = net
        .http_start(
            Request::new("POST", &url)
                .fields(headers)
                .body(serde_json::to_vec(&template_json).unwrap()),
            options,
        )
        .unwrap();
    assert_eq!(response.status().await.unwrap(), 200);

    // 上游必须收到展开后完整 base64 的合法 gzip 压缩正文。
    let (_head, wire_body) = server.await.unwrap();
    let mut decoder = GzipDecoder::new(Vec::new());
    decoder.write_all(&wire_body).await.unwrap();
    decoder.shutdown().await.unwrap();
    let wire_json: serde_json::Value = serde_json::from_slice(&decoder.into_inner()).unwrap();
    assert_eq!(wire_json["data"], expected_b64);

    // FlightRecorder 必须记录紧凑占位符 JSON（不克隆展开后的大 base64 缓冲区）。
    observation.flush().await.unwrap();
    let records = captured_records(&observation).await;
    let req_record = records
        .iter()
        .find(|r| r["direction"] == "upstream_request" && r["message_type"] == "request")
        .expect("recorded upstream_request");
    assert_eq!(req_record["payload_encoding"], "json");
    let recorded_payload: serde_json::Value = serde_json::from_str(
        req_record["payload"]
            .as_str()
            .expect("recorded json payload text"),
    )
    .expect("recorded payload must be valid uncompressed JSON");
    assert_eq!(recorded_payload, template_json);
    observation.shutdown().await;
}

#[tokio::test]
async fn websocket_pool_isolates_idle_connection_after_a_to_b_to_a_trajectory_switch() {
    use crate::plugin::store::{EffectiveProvider, ModelTurnCursor};
    use crate::plugin::trajectory::{ExecutionTrajectory, TrajectoryInputs};

    let server = test_server().await;
    let pool = Arc::new(VendorWebSocketPool::default());
    let conv = "0195c8a0-2222-7000-8000-000000000001";
    let base_ws_a = "base-ws-affinity-a";

    let mut effective_provider: Option<EffectiveProvider> = None;
    let mut persisted_epoch = 0u64;

    // 1. 首次 A (epoch 0)：建立连接并归还到空闲池。
    let a_first = ExecutionTrajectory::derive(TrajectoryInputs {
        principal: Some("ws-principal"),
        vendor_id: "vendor-a",
        provider_id: "provider-a",
        oauth_connection_id: None,
        conversation_id: Some(conv),
        base_session_affinity: Some("sess-a"),
        base_transport_affinity: Some(base_ws_a),
        base_websocket_affinity: Some(base_ws_a),
        previous_effective_provider: effective_provider.as_ref(),
        persisted_epoch,
    });
    let net_a_first = network(&server.url, Arc::clone(&pool)).with_websocket_pool(
        Arc::clone(&pool),
        "provider-a-scope".into(),
        a_first.websocket_affinity.clone(),
    );
    round_trip_and_park(&net_a_first, &server.url, "resp-a-1").await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);

    ModelTurnCursor::advance_effective_provider(
        &mut effective_provider,
        &mut persisted_epoch,
        &EffectiveProvider {
            vendor_id: "vendor-a".into(),
            provider_id: "provider-a".into(),
            oauth_connection_id: None,
        },
    );

    // 2. 连续 A (epoch 0)：应直接复用第一次 A 留下的空闲 WebSocket 连接。
    let a_same = ExecutionTrajectory::derive(TrajectoryInputs {
        principal: Some("ws-principal"),
        vendor_id: "vendor-a",
        provider_id: "provider-a",
        oauth_connection_id: None,
        conversation_id: Some(conv),
        base_session_affinity: Some("sess-a"),
        base_transport_affinity: Some(base_ws_a),
        base_websocket_affinity: Some(base_ws_a),
        previous_effective_provider: effective_provider.as_ref(),
        persisted_epoch,
    });
    assert_eq!(a_same.websocket_affinity, a_first.websocket_affinity);
    let net_a_same = network(&server.url, Arc::clone(&pool)).with_websocket_pool(
        Arc::clone(&pool),
        "provider-a-scope".into(),
        a_same.websocket_affinity.clone(),
    );
    round_trip_and_park(&net_a_same, &server.url, "resp-a-2").await;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        1,
        "continuous turns on A should reuse pooled websocket"
    );

    // 3. 切换至 B 并发布终态 -> persisted_epoch = 1。
    ModelTurnCursor::advance_effective_provider(
        &mut effective_provider,
        &mut persisted_epoch,
        &EffectiveProvider {
            vendor_id: "vendor-b".into(),
            provider_id: "provider-b".into(),
            oauth_connection_id: None,
        },
    );
    assert_eq!(persisted_epoch, 1);

    // 4. 切回 A (epoch 2)：websocket_affinity 混入新世代，不得复用第一次 A 的空闲连接。
    let a_return = ExecutionTrajectory::derive(TrajectoryInputs {
        principal: Some("ws-principal"),
        vendor_id: "vendor-a",
        provider_id: "provider-a",
        oauth_connection_id: None,
        conversation_id: Some(conv),
        base_session_affinity: Some("sess-a"),
        base_transport_affinity: Some(base_ws_a),
        base_websocket_affinity: Some(base_ws_a),
        previous_effective_provider: effective_provider.as_ref(),
        persisted_epoch,
    });
    assert_eq!(a_return.trajectory_epoch, 2);
    assert_ne!(a_return.websocket_affinity, a_first.websocket_affinity);
    let net_a_return = network(&server.url, Arc::clone(&pool)).with_websocket_pool(
        Arc::clone(&pool),
        "provider-a-scope".into(),
        a_return.websocket_affinity.clone(),
    );
    round_trip_and_park(&net_a_return, &server.url, "resp-a-return-1").await;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        2,
        "A -> B -> A return must not reuse pre-switch idle websocket"
    );

    // 5. 切回后的连续 A 轮次 (epoch 2) 应复用新建立的 WebSocket 连接。
    ModelTurnCursor::advance_effective_provider(
        &mut effective_provider,
        &mut persisted_epoch,
        &EffectiveProvider {
            vendor_id: "vendor-a".into(),
            provider_id: "provider-a".into(),
            oauth_connection_id: None,
        },
    );
    let a_return_next = ExecutionTrajectory::derive(TrajectoryInputs {
        principal: Some("ws-principal"),
        vendor_id: "vendor-a",
        provider_id: "provider-a",
        oauth_connection_id: None,
        conversation_id: Some(conv),
        base_session_affinity: Some("sess-a"),
        base_transport_affinity: Some(base_ws_a),
        base_websocket_affinity: Some(base_ws_a),
        previous_effective_provider: effective_provider.as_ref(),
        persisted_epoch,
    });
    assert_eq!(
        a_return_next.websocket_affinity,
        a_return.websocket_affinity
    );
    let net_a_return_next = network(&server.url, Arc::clone(&pool)).with_websocket_pool(
        Arc::clone(&pool),
        "provider-a-scope".into(),
        a_return_next.websocket_affinity.clone(),
    );
    round_trip_and_park(&net_a_return_next, &server.url, "resp-a-return-2").await;
    assert_eq!(
        server.connections.load(Ordering::SeqCst),
        2,
        "subsequent turns in epoch 2 should reuse epoch-2 pooled websocket"
    );
}
