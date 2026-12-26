use crate::GatewayAdminExt;
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use base64::Engine as _;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::provider_allowance::{
    AllowanceCondition, AllowanceKind, ExhaustionForecastStatus, ProviderAllowanceStatus,
};
use stravia_core::Gateway;
use stravia_core::auth::types::AuthBindingStatus;
use stravia_core::auth::{
    AuthCompletionInput, AuthCompletionValue, AuthSessionCandidate, AuthSessionStatusData,
    OAuthCallbackMode, OAuthSessionStartOptions,
};
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{CreateProvider, ProviderCredentialInput, ProviderSourceInput};

#[path = "../../crates/stravia-vendor-antigravity/tests/gateway/auxiliary.rs"]
mod antigravity_auxiliary_tests;
#[path = "../../crates/stravia-vendor-antigravity/tests/gateway/search.rs"]
mod antigravity_search_tests;
#[path = "../../crates/stravia-vendor-antigravity/tests/gateway/shape.rs"]
mod antigravity_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-base/tests/gateway/auxiliary.rs"]
mod base_auxiliary_tests;
#[path = "../../crates/stravia-vendor-claudecode/tests/gateway/shape.rs"]
mod claude_shape_acceptance_tests;
#[path = "http.rs"]
mod cli_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-codex/tests/gateway/auxiliary.rs"]
mod codex_auxiliary_tests;
#[path = "../../crates/stravia-vendor-base/tests/gateway/search.rs"]
mod deepseek_search_tests;
#[path = "../../crates/stravia-vendor-devin/tests/gateway/auxiliary.rs"]
mod devin_auxiliary_tests;
#[path = "../../crates/stravia-vendor-grok/tests/gateway/auxiliary.rs"]
mod grok_auxiliary_tests;

use devin_auxiliary_tests::{
    DEVIN_CONTRACT_TOKEN, devin_oauth_provider, devin_token_response, sign_in_devin_manually,
};

#[tokio::test]
async fn default_shape_matches_existing_reqwest_client_hello() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = tokio::spawn(async move {
        client
            .get(format!("https://localhost:{}/", address.port()))
            .send()
            .await
    });
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).await.unwrap();
    let len = u16::from_be_bytes([header[3], header[4]]) as usize;
    let mut record = header.to_vec();
    record.resize(5 + len, 0);
    stream.read_exact(&mut record[5..]).await.unwrap();
    drop(stream);
    request
        .await
        .unwrap()
        .expect_err("capture closes the peer before completing TLS");
    stravia_core::plugin::network::shape::tests::assert_default_matches_client_hello(&record);
}

const DEEPSEEK_HOST: &str = "api.deepseek.com";
const DEVIN_HOST: &str = "server.codeium.com";
const DEVIN_BASE_URL: &str = "https://server.codeium.com";
const DEVIN_TOKEN_PATH: &str =
    "/exa.seat_management_pb.SeatManagementService/ExchangeDevinCLIPKCECode";

#[derive(Clone, Debug)]
struct ObservedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct LocalResponse {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
    release: Option<Arc<Notify>>,
}

impl LocalResponse {
    fn json(body: Value) -> Self {
        Self {
            status: "200 OK",
            content_type: "application/json",
            body: serde_json::to_vec(&body).expect("fixture JSON"),
            release: None,
        }
    }

    fn protobuf(body: Vec<u8>) -> Self {
        Self {
            status: "200 OK",
            content_type: "application/proto",
            body,
            release: None,
        }
    }
}

async fn write_local_response(
    socket: &mut (impl AsyncWrite + Unpin),
    response: LocalResponse,
) -> io::Result<()> {
    if let Some(release) = response.release {
        release.notified().await;
    }
    let head = format!(
        "HTTP/1.1 {}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        response.status,
        response.content_type,
        response.body.len()
    );
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(&response.body).await
}

// 使用真实时间限制测试等待，并持续yield，避免暂停的Tokio时钟自动推进。
async fn with_real_time_limit<F: Future>(future: F) -> anyhow::Result<F::Output> {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    tokio::pin!(future);
    loop {
        anyhow::ensure!(
            std::time::Instant::now() < until,
            "loopback operation exceeded ten seconds of real time"
        );
        tokio::select! {
            biased;
            result = &mut future => return Ok(result),
            _ = tokio::task::yield_now() => {}
        }
    }
}

const ALLOWED_TEST_HOSTS: &[&str] = &[
    DEEPSEEK_HOST,
    DEVIN_HOST,
    "oauth2.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
    "cloudcode-pa.googleapis.com",
    "aicode.googleapis.com",
    "generativelanguage.googleapis.com",
    "www.googleapis.com",
    "auth.openai.com",
    "chatgpt.com",
    "api.anthropic.com",
    "claude.ai",
    "claude.com",
    "platform.claude.com",
    "opencode.ai",
    "api.commandcode.ai",
    "api2.cursor.sh",
    "cursor.com",
    "auth.x.ai",
    "api.x.ai",
    "runtime.us-east-1.kiro.dev",
    "management.us-east-1.kiro.dev",
    "localhost",
];

struct LocalTlsServer {
    address: SocketAddr,
    certificate_der: Vec<u8>,
    requests: mpsc::UnboundedReceiver<ObservedRequest>,
    task: tokio::task::JoinHandle<anyhow::Result<Vec<ObservedRequest>>>,
}

async fn local_tls_server(
    request_count: usize,
    response: impl Fn(&ObservedRequest) -> LocalResponse + Send + Sync + 'static,
) -> anyhow::Result<LocalTlsServer> {
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(
        [
            DEEPSEEK_HOST,
            DEVIN_HOST,
            "oauth2.googleapis.com",
            "daily-cloudcode-pa.googleapis.com",
            "cloudcode-pa.googleapis.com",
            "aicode.googleapis.com",
            "www.googleapis.com",
            "auth.openai.com",
            "chatgpt.com",
            "api.anthropic.com",
            "claude.ai",
            "claude.com",
            "platform.claude.com",
            "api2.cursor.sh",
            "auth.x.ai",
            "runtime.us-east-1.kiro.dev",
            "localhost",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>(),
    )?;
    let certificate_der = cert.der().to_vec();
    let private_key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], private_key)?;
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_config));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let response = Arc::new(response);
    let (request_tx, requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut observed = Vec::with_capacity(request_count);
        for _ in 0..request_count {
            let (socket, _) = listener.accept().await?;
            let mut socket = acceptor.accept(socket).await?;
            let request = read_http_request(&mut socket).await?;
            request_tx
                .send(request.clone())
                .map_err(|_| anyhow::anyhow!("request observer dropped"))?;
            let reply = response(&request);
            observed.push(request);
            // 取消或超时可能在fixture释放响应前关闭客户端连接。
            if let Err(error) = write_local_response(&mut socket, reply).await {
                tracing::debug!(
                    ?error,
                    "local TLS fixture client closed before reply completed"
                );
            }
        }
        Ok(observed)
    });
    Ok(LocalTlsServer {
        address,
        certificate_der,
        requests,
        task,
    })
}

async fn read_http_request(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> anyhow::Result<ObservedRequest> {
    let mut bytes = Vec::new();
    let mut scratch = [0_u8; 4096];
    let (header_end, content_length) = loop {
        let read = socket.read(&mut scratch).await?;
        anyhow::ensure!(
            read != 0,
            "local TLS upstream closed before request headers"
        );
        bytes.extend_from_slice(&scratch[..read]);
        if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_text = std::str::from_utf8(&bytes[..header_end])?;
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            break (header_end + 4, content_length);
        }
        anyhow::ensure!(
            bytes.len() <= 1024 * 1024,
            "local TLS request headers too large"
        );
    };
    while bytes.len() < header_end + content_length {
        let read = socket.read(&mut scratch).await?;
        anyhow::ensure!(read != 0, "local TLS upstream closed before request body");
        bytes.extend_from_slice(&scratch[..read]);
    }

    let header_text = std::str::from_utf8(&bytes[..header_end - 4])?;
    let mut lines = header_text.lines();
    let mut request_line = lines.next().unwrap_or_default().split_ascii_whitespace();
    let method = request_line.next().unwrap_or_default().to_string();
    let path = request_line.next().unwrap_or_default().to_string();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Ok(ObservedRequest {
        method,
        path,
        headers,
        body: bytes[header_end..header_end + content_length].to_vec(),
    })
}

async fn gateway_for(
    server: &LocalTlsServer,
    vendors: &[&str],
) -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    gateway_for_storage(
        server,
        vendors,
        Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await
}

async fn gateway_for_storage(
    server: &LocalTlsServer,
    vendors: &[&str],
    storage: stravia_core::storage::traits::DynStorage,
) -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let directory = tempfile::tempdir()?;
    let gateway = stravia_core::plugin::test_support::gateway_from_storage_with_loopback_tls(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        storage,
        server.address,
        &server.certificate_der,
        ALLOWED_TEST_HOSTS,
        Some(Arc::new(crate::AdminRuntime::new())),
    )
    .await?;
    for vendor in vendors {
        stravia_core::plugin::test_support::install_distributed_vendor(&gateway, vendor).await?;
    }
    Ok((directory, gateway))
}

async fn create_vendor_provider(
    gateway: &Gateway,
    name: &str,
    vendor: &str,
    channel: &str,
    protocol: &str,
    base_url: &str,
    credential: ProviderCredentialInput,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some(name.into()),
            source: ProviderSourceInput::Custom {
                vendor: vendor.into(),
                channel: channel.into(),
                protocol: Some(protocol.into()),
                base_url: base_url.into(),
                models_source: None,
                static_models: None,
            },
            credential,
            vendor_options: Default::default(),
            proxy_mode: "none".into(),
        })
        .await
}

fn proto_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return out;
        }
    }
}

fn proto_u64(field: u32, value: u64) -> Vec<u8> {
    let mut out = proto_varint(u64::from(field) << 3);
    out.extend(proto_varint(value));
    out
}

fn proto_len(field: u32, value: &[u8]) -> Vec<u8> {
    let mut out = proto_varint((u64::from(field) << 3) | 2);
    out.extend(proto_varint(value.len() as u64));
    out.extend_from_slice(value);
    out
}

fn proto_string(field: u32, value: &str) -> Vec<u8> {
    proto_len(field, value.as_bytes())
}

fn query_parameter(url: &str, key: &str) -> anyhow::Result<String> {
    reqwest::Url::parse(url)?
        .query_pairs()
        .find_map(|(name, value)| (name == key).then(|| value.into_owned()))
        .ok_or_else(|| anyhow::anyhow!("missing `{key}` in authorization URL"))
}

async fn synthetic_oauth_provider(
    gateway: &Gateway,
    vendor: &str,
    expired: bool,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    synthetic_oauth_provider_named(gateway, vendor, &format!("synthetic {vendor}"), expired).await
}

async fn synthetic_oauth_provider_named(
    gateway: &Gateway,
    vendor: &str,
    name: &str,
    expired: bool,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    synthetic_oauth_connection(gateway, vendor, name, expired, None).await
}

async fn synthetic_oauth_connection(
    gateway: &Gateway,
    vendor: &str,
    name: &str,
    expired: bool,
    source: Option<&str>,
) -> anyhow::Result<stravia_core::db::models::Provider> {
    let (channel, protocol, base_url) = match vendor {
        "antigravity" => (
            "oauth",
            "google-gemini",
            "https://daily-cloudcode-pa.googleapis.com",
        ),
        "openai-codex" => (
            "codex",
            "open-responses",
            "https://chatgpt.com/backend-api/codex",
        ),
        "xai-grok" => ("grok", "cursor-run-inference-v1", "https://api2.cursor.sh"),
        _ => anyhow::bail!("undeclared synthetic OAuth vendor"),
    };
    let session = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: vendor.into(),
                channel: channel.into(),
                provider_id: None,
                base_url: base_url.into(),
                protocol: Some(protocol.into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://localhost:1457/auth/callback".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    let bundle = stravia_core::auth::CredentialBundle {
        access_token: Some("synthetic-old-access".into()),
        refresh_token: Some("synthetic-refresh".into()),
        expires_at: Some("2099-01-01T00:00:00Z".into()),
        resource_url: Some(base_url.into()),
        // 只有 Antigravity 的 OAuth 连接携带项目范围；其他驱动续期不会回传此字段。
        raw: if vendor == "antigravity" {
            json!({"project_id": "synthetic-project"})
        } else {
            json!({})
        },
        ..Default::default()
    };
    let runtime = {
        let mut sessions = gateway.auth_sessions.write().await;
        let record = sessions
            .get_mut(&session.session_id)
            .context("synthetic session")?;
        record.status = stravia_core::auth::AuthSessionStatus::Ready.as_str().into();
        record.result_json = Some(serde_json::to_string(&bundle)?);
        record.expires_at = bundle.expires_at.clone();
        record
            .vendor_runtime
            .clone()
            .context("synthetic session runtime")?
    };
    let (_, operation, _) = gateway.vendor_plugins.acquire(vendor)?;
    let publication = operation.publication_fence(
        runtime.cancellation.clone(),
        stravia_runtime_contract::Deadline::fixed(
            std::time::Instant::now() + Duration::from_secs(600),
        ),
    );
    drop(operation);
    *runtime.publication.lock().await = Some(publication);
    let input = CreateProvider {
        name: Some(name.to_owned()),
        source: ProviderSourceInput::Custom {
            vendor: vendor.into(),
            channel: channel.into(),
            protocol: Some(protocol.into()),
            base_url: base_url.into(),
            models_source: None,
            static_models: None,
        },
        credential: ProviderCredentialInput::None,
        vendor_options: Default::default(),
        proxy_mode: "none".into(),
    };
    let provider = if let Some(source) = source {
        let (provider, published) = gateway
            .admin()
            .connect_provider_copy(
                source,
                uuid::Uuid::new_v4(),
                true,
                input,
                Some(&session.session_id),
            )
            .await?;
        assert!(published);
        provider
    } else {
        gateway
            .admin()
            .create_provider_with_oauth_session(&session.session_id, input)
            .await?
    };
    if expired {
        let credential = gateway
            .storage
            .oauth_credentials()
            .get(&provider.id)
            .await?
            .context("synthetic OAuth credential")?;
        gateway
            .storage
            .oauth_credentials()
            .upsert(
                &provider.id,
                stravia_core::db::models::UpsertOAuthCredential {
                    driver_key: vendor.into(),
                    scheme: credential.scheme,
                    access_token: credential.access_token,
                    refresh_token: credential.refresh_token,
                    expires_at: Some("2000-01-01T00:00:00Z".into()),
                    resource_url: credential.resource_url,
                    meta: Some(credential.meta),
                    ..Default::default()
                },
            )
            .await?;
    }
    Ok(provider)
}

#[tokio::test]
async fn gateway_background_discovery_and_allowance_keep_distinct_phases_and_stop_on_shutdown()
-> anyhow::Result<()> {
    use stravia_core::flight_recorder::RingTracingLayer;
    use tracing_subscriber::layer::SubscriberExt;
    // 并行测试可能在无订阅器的线程上首次触发同一 vendor 日志点。保留空分发器，
    // 让 tracing 按所有存活分发器计算兴趣，避免单分发器快路径缓存其他线程的 Never。
    let _unobserved = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(RingTracingLayer::filtered()),
    );
    let first_sample = Arc::new(Notify::new());
    let first_release = Arc::clone(&first_sample);
    // 后台任务在构造时捕获HTTP客户端；使用字面量loopback地址而非替换前台客户端。
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let (request_tx, mut requests) = mpsc::unbounded_channel();
    let server_task = tokio::spawn(async move {
        let mut allowance_calls = 0;
        let mut model_calls = 0;
        let mut pending_sample = None;
        // 保持监听至 shutdown，避免已关闭的观察通道让关停断言失效。
        for _ in 0..12 {
            let (mut socket, _) = listener.accept().await?;
            let request = read_http_request(&mut socket).await?;
            if request.path != "/oauth/exchange" {
                request_tx
                    .send(request.clone())
                    .map_err(|_| anyhow::anyhow!("request observer dropped"))?;
            }
            if request.path == "/models" {
                model_calls += 1;
            }
            let response = match request.path.as_str() {
                "/oauth/exchange" => LocalResponse::json(json!({
                    "access_token": "schedule-token",
                    "refresh_token": "schedule-refresh-token",
                    "expires_at_unix_ms": 4_102_444_800_000_i64
                })),
                "/allowance" => {
                    allowance_calls += 1;
                    if allowance_calls == 4 {
                        // 只读采样在响应头前断开；fixture 使用 POST，连接池不能代为重发。
                        continue;
                    }
                    if allowance_calls == 1 {
                        let mut response =
                            LocalResponse::json(json!({"error": "temporarily unavailable"}));
                        response.status = "503 Service Unavailable";
                        response.release = Some(Arc::clone(&first_release));
                        pending_sample = Some((socket, response));
                        continue;
                    } else if allowance_calls <= 3 {
                        // 成功去重使用真实单调时钟，虚拟时间推进不会令它到期。
                        let mut response = LocalResponse::json(json!({}));
                        response.status = "503 Service Unavailable";
                        response
                    } else {
                        LocalResponse::json(json!({"remaining": "7.25"}))
                    }
                }
                "/models" if model_calls == 1 => {
                    let mut response = LocalResponse::json(json!({}));
                    response.status = "502 Bad Gateway";
                    response
                }
                "/oauth/refresh" => LocalResponse::json(json!({
                    "access_token": rand::random::<u64>().to_string(),
                    "refresh_token": rand::random::<u64>().to_string(),
                    "expires_at_unix_ms": 4_102_444_800_000_i64
                })),
                "/models" if model_calls == 2 => {
                    let mut response = LocalResponse::json(json!({}));
                    response.status = "401 Unauthorized";
                    response
                }
                "/models" if model_calls == 3 => continue,
                "/models" => LocalResponse::json(json!({
                    "models": [{"id": "scheduled-model", "display_name": "Scheduled Model", "family": "management", "selector": "management-selector"}],
                    "next_cursor": null
                })),
                path => panic!("unexpected scheduled upstream request: {path}"),
            };
            write_local_response(&mut socket, response).await?;
            if let Some((mut socket, response)) = pending_sample.take() {
                write_local_response(&mut socket, response).await?;
            }
        }
        Ok::<(), anyhow::Error>(())
    });
    tokio::time::pause();
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::from_storage_with_admin(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            allowance_background_refresh: true,
            ..Default::default()
        },
        Arc::new(stravia_core::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
        Some(crate::AdminRuntime::shared()),
    )
    .await?;
    let artifact = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-test-fixtures/management-v2.wasm");
    let preview = gateway
        .admin()
        .preview_vendor_plugin(std::fs::read(&artifact)?)
        .await?;
    gateway
        .admin()
        .confirm_vendor_plugin(stravia_core::plugin::ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    let authorization = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "fixture.management".into(),
                channel: "default".into(),
                provider_id: None,
                base_url: base_url.clone(),
                protocol: Some("fixture-management".into()),
                options: BTreeMap::from([("workspace".into(), json!("schedule-workspace"))]),
                credentials: BTreeMap::new(),
                proxy_mode: "none".into(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://127.0.0.1:18765/callback".into(),
                listener_port: None,
                fallback_reason: None,
            },
        )
        .await?;
    let state = query_parameter(
        authorization
            .auth_url
            .as_deref()
            .context("fixture authorization URL")?,
        "state",
    )?;
    gateway
        .admin()
        .complete_oauth_session(
            &authorization.session_id,
            AuthCompletionInput {
                input: AuthCompletionValue::CallbackUrl {
                    value: format!(
                        "{}?code=fixture-code&state={state}",
                        authorization.redirect_uri
                    ),
                },
            },
        )
        .await?;
    let provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &authorization.session_id,
            CreateProvider {
                name: Some("Scheduled management maintenance".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "fixture.management".into(),
                    channel: "default".into(),
                    protocol: Some("fixture-management".into()),
                    base_url,
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: BTreeMap::from([("workspace".into(), json!("schedule-workspace"))])
                    .into_iter()
                    .collect(),
                proxy_mode: "none".into(),
            },
        )
        .await?;
    // 构造前固定调度时钟，guard只阻止自动跳时，不改变产品std::Instant预算。
    // 先推进首个毫秒，唤醒timer wheel中启动即到期的维护任务。
    tokio::time::advance(Duration::from_millis(1)).await;
    let result =
        async {
            // 无请求窗口仅为有界佐证；主要以60分钟模型往返、库存发布后的请求顺序验证错峰。
            let settle = || async {
                let until = std::time::Instant::now() + Duration::from_millis(100);
                while std::time::Instant::now() < until {
                    tokio::task::yield_now().await;
                }
            };
            async fn next_request(
                requests: &mut mpsc::UnboundedReceiver<ObservedRequest>,
            ) -> anyhow::Result<ObservedRequest> {
                with_real_time_limit(requests.recv())
                    .await?
                    .context("scheduled loopback request observer closed")
            }
            // 新建 Provider 仍立即刷新，不等待首轮定时采样。
            assert_eq!(
                next_request(&mut requests)
                    .await
                    .context("initial provider allowance refresh must issue its first request")?
                    .path,
                "/allowance"
            );
            let admin = gateway.admin();
            let pending = admin.get_provider_allowance(&provider.id);
            tokio::pin!(pending);
            // 先经公开API加入被fixture阻塞的采样，再释放503，避免错误后另起刷新。
            tokio::select! {
                biased;
                _ = &mut pending => panic!("withheld first sample must still be pending"),
                _ = std::future::ready(()) => {}
            }
            // 在采样尚未返回时发起另一个操作，同窗口的 WARN 必须可独立归因。
            assert!(
                with_real_time_limit(admin.sync_provider_models(&provider.id))
                    .await?
                    .is_err()
            );
            assert_eq!(next_request(&mut requests).await?.path, "/models");
            first_sample.notify_one();
            let failed = with_real_time_limit(&mut pending)
                .await
                .context("failed scheduled sample was not published")??
                .expect("failed allowance sample");
            assert_eq!(failed.status, ProviderAllowanceStatus::Error);
            assert!(failed.error.is_some());
            assert!(failed.allowances.is_empty());
            for (domain, code, status) in [
                ("provider_model_sync", "provider_model_sync_failed", 502),
                ("provider_allowance", "UpstreamUnavailable", 503),
            ] {
                let detail = admin
                    .observation_platform_error_ids()
                    .iter()
                    .filter_map(|id| admin.observation_platform_error(id))
                    .find(|d| d.summary.domain == domain)
                    .expect("pinned probe failure");
                assert_eq!(detail.summary.error_code.as_deref(), Some(code));
                assert_eq!(detail.summary.http_status, Some(status));
                let diagnostic = format!("management fixture upstream returned HTTP {status}");
                assert!(
                    !detail
                        .summary
                        .message
                        .as_deref()
                        .unwrap()
                        .contains(&diagnostic)
                );
                assert!(
                    detail
                        .error_chain
                        .iter()
                        .any(|cause| cause.message.contains(&diagnostic)
                            && cause.http_status == Some(status))
                );
                assert!(detail.tracing_window.iter().any(|entry| entry.target
                    == "stravia::vendor"
                    && entry.message.contains(&diagnostic)
                    && entry.op_id.as_ref() == Some(&detail.summary.id)
                    && entry.provider_id.as_ref() == Some(&provider.id)));
            }
            // 503 不应重试。启动 4 分钟时尚未到达首次定时采样。
            tokio::time::advance(Duration::from_secs(240)).await;
            settle().await;
            assert!(requests.try_recv().is_err());
            // 5m、35m 各采样一次，等本轮失败发布完毕再推进调度时钟。
            for (seconds, expected) in [(60, 2), (30 * 60, 3)] {
                tokio::time::advance(Duration::from_secs(seconds)).await;
                assert_eq!(next_request(&mut requests).await?.path, "/allowance");
                with_real_time_limit(async {
                    let query = stravia_core::flight_recorder::PlatformErrorQuery {
                        domain: Some("provider_allowance".into()),
                        ..Default::default()
                    };
                    while admin.observation_platform_errors(query.clone()).total < expected {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                settle().await;
                assert!(requests.try_recv().is_err());
            }
            // T+60m15s 启动模型批次，逐项抖动后首个请求断开。
            tokio::time::advance(Duration::from_secs(25 * 60 + 15)).await;
            settle().await;
            tokio::time::advance(Duration::from_secs(1)).await;
            // 首次 401 后只刷新一次；刷新后的首个请求断连，重试必须继续使用新凭据。
            let expired = next_request(&mut requests).await?;
            assert_eq!(expired.path, "/models");
            assert_eq!(next_request(&mut requests).await?.path, "/oauth/refresh");
            let refreshed = next_request(&mut requests).await?;
            assert_eq!(refreshed.path, "/models");
            assert!(expired.headers["authorization"] != refreshed.headers["authorization"]);
            settle().await;
            tokio::time::advance(Duration::from_secs(6)).await;
            let replay = next_request(&mut requests).await?;
            assert_eq!(replay.path, "/models");
            assert!(
                replay.headers["authorization"] == refreshed.headers["authorization"],
                "probe reused pre-refresh credentials"
            );
            with_real_time_limit(async {
                loop {
                    let inventory = gateway.admin().list_provider_models(&provider.id).await?;
                    if inventory
                        .models
                        .iter()
                        .any(|model| model.id == "scheduled-model")
                    {
                        return Ok::<(), anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .context("scheduled discovery result was not published")??;
            settle().await;
            assert!(requests.try_recv().is_err());
            tokio::time::advance(Duration::from_secs(5 * 60 - 22)).await;
            assert_eq!(next_request(&mut requests).await?.path, "/allowance");
            settle().await;
            tokio::time::advance(Duration::from_secs(6)).await;
            assert_eq!(next_request(&mut requests).await?.path, "/allowance");
            let snapshot = with_real_time_limit(async {
                loop {
                    if let Some(snapshot) = admin.get_provider_allowance(&provider.id).await?
                        && snapshot.status == ProviderAllowanceStatus::Fresh
                    {
                        return Ok::<_, anyhow::Error>(snapshot);
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .context("scheduled allowance result was not published")??;
            assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
            let remaining = snapshot.allowances[0]
                .remaining
                .as_ref()
                .expect("sampled balance");
            assert_eq!(remaining.value, 7.25);
            assert_eq!(remaining.unit, "requests");
            assert_eq!(remaining.currency, None);
            assert!(requests.try_recv().is_err());
            gateway.shutdown().await;
            tokio::time::advance(Duration::from_secs(2 * 60 * 60)).await;
            settle().await;
            assert!(
                requests.try_recv().is_err(),
                "shutdown must cancel future maintenance"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
    gateway.shutdown().await;
    server_task.abort();
    clock_guard.abort();
    tokio::time::resume();
    result
}

#[tokio::test]
async fn claudecode_and_antigravity_and_grok_and_devin_support_refresh_token_login()
-> anyhow::Result<()> {
    let server = local_tls_server(6, move |request| {
        let host = request
            .headers
            .get("host")
            .map(String::as_str)
            .unwrap_or("");
        match (host, request.path.as_str()) {
            ("platform.claude.com", "/v1/oauth/token") => {
                let body: Value = serde_json::from_slice(&request.body).expect("claude token JSON");
                assert_eq!(body["grant_type"], "refresh_token");
                assert_eq!(body["refresh_token"], "rt-claude");
                LocalResponse::json(json!({
                    "access_token": "sk-ant-oat01-new",
                    "refresh_token": "rt-claude-rotated",
                    "expires_in": 3600,
                    "scope": "user:inference user:profile"
                }))
            }
            ("api.anthropic.com", path) if path.starts_with("/api/claude_cli/bootstrap") => {
                LocalResponse::json(json!({
                    "oauth_account": {
                        "account_uuid": "acc-claude",
                        "account_email": "claude@example.com",
                        "organization_uuid": "org-claude",
                        "organization_name": "Claude Org"
                    }
                }))
            }
            ("oauth2.googleapis.com", "/token") => {
                let form: BTreeMap<String, String> = url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect();
                assert_eq!(
                    form.get("grant_type").map(String::as_str),
                    Some("refresh_token")
                );
                assert_eq!(
                    form.get("refresh_token").map(String::as_str),
                    Some("rt-antigravity")
                );
                assert!(
                    form["scope"]
                        .split_ascii_whitespace()
                        .any(|scope| scope == "https://www.googleapis.com/auth/aicode")
                );
                assert_eq!(request.headers["user-agent"], "Go-http-client/1.1");
                assert!(!request.headers.contains_key("x-aicode-account-track"));
                LocalResponse::json(json!({
                    "access_token": "ag-access",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }))
            }
            ("daily-cloudcode-pa.googleapis.com", "/v1internal:loadCodeAssist") => {
                LocalResponse::json(json!({
                    "cloudaicompanionProject": "ag-project-123",
                    "currentTier": { "id": "standard-tier" }
                }))
            }
            ("api2.cursor.sh", "/oauth/token") => {
                let body: Value =
                    serde_json::from_slice(&request.body).expect("cursor refresh JSON");
                assert_eq!(body["grant_type"], "refresh_token");
                assert_eq!(body["refresh_token"], "rt-grok");
                LocalResponse::json(json!({
                    "access_token": "grok-access",
                    "refresh_token": "rt-grok-rotated",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }))
            }
            (DEVIN_HOST, path) if path == DEVIN_TOKEN_PATH => {
                let body: Value = serde_json::from_slice(&request.body).expect("devin token JSON");
                assert_eq!(body["grant_type"], "refresh_token");
                assert_eq!(body["refresh_token"], "rt-devin");
                LocalResponse::json(json!({
                    "sessionToken": "devin-access",
                    "refreshToken": "rt-devin-rotated",
                    "expiresIn": 3600,
                    "apiServerUrl": DEVIN_BASE_URL
                }))
            }
            other => panic!("unexpected request: {other:?}"),
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(
        &server,
        &["claude-code", "antigravity", "xai-grok", "devin"],
    )
    .await?;

    let claude_ready = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "claude-code".into(),
                channel: "oauth".into(),
                provider_id: None,
                base_url: "https://api.anthropic.com".into(),
                protocol: Some("anthropic-messages".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-claude".into(),
        )
        .await?;
    let claude_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &claude_ready.session_id,
            CreateProvider {
                name: Some("Claude Refresh".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "claude-code".into(),
                    channel: "oauth".into(),
                    protocol: Some("anthropic-messages".into()),
                    base_url: "https://api.anthropic.com".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            },
        )
        .await?;
    let claude_cred = gateway
        .storage
        .oauth_credentials()
        .get(&claude_provider.id)
        .await?
        .expect("claude cred");
    assert_eq!(claude_cred.access_token, "sk-ant-oat01-new");
    assert_eq!(
        claude_cred.refresh_token.as_deref(),
        Some("rt-claude-rotated")
    );
    let claude_meta: Value = serde_json::from_str(&claude_cred.meta)?;
    assert_eq!(claude_meta["email"], "claude@example.com");
    assert_eq!(claude_meta["organization_uuid"], "org-claude");

    let ag_ready = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "antigravity".into(),
                channel: "oauth".into(),
                provider_id: None,
                base_url: "https://daily-cloudcode-pa.googleapis.com".into(),
                protocol: Some("google-gemini".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-antigravity".into(),
        )
        .await?;
    let ag_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &ag_ready.session_id,
            CreateProvider {
                name: Some("Antigravity Refresh".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "antigravity".into(),
                    channel: "oauth".into(),
                    protocol: Some("google-gemini".into()),
                    base_url: "https://daily-cloudcode-pa.googleapis.com".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            },
        )
        .await?;
    let ag_cred = gateway
        .storage
        .oauth_credentials()
        .get(&ag_provider.id)
        .await?
        .expect("antigravity cred");
    assert_eq!(ag_cred.access_token, "ag-access");
    assert_eq!(ag_cred.refresh_token.as_deref(), Some("rt-antigravity"));
    let ag_meta: Value = serde_json::from_str(&ag_cred.meta)?;
    assert_eq!(ag_meta["project_id"], "ag-project-123");
    assert_eq!(ag_meta["flexible_api"], true);

    let grok_ready = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "xai-grok".into(),
                channel: "grok".into(),
                provider_id: None,
                base_url: "https://api2.cursor.sh".into(),
                protocol: Some("cursor-run-inference-v1".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-grok".into(),
        )
        .await?;
    let grok_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &grok_ready.session_id,
            CreateProvider {
                name: Some("Grok Refresh".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "xai-grok".into(),
                    channel: "grok".into(),
                    protocol: Some("cursor-run-inference-v1".into()),
                    base_url: "https://api2.cursor.sh".into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            },
        )
        .await?;
    let grok_cred = gateway
        .storage
        .oauth_credentials()
        .get(&grok_provider.id)
        .await?
        .expect("grok cred");
    assert_eq!(grok_cred.access_token, "grok-access");
    assert_eq!(grok_cred.refresh_token.as_deref(), Some("rt-grok-rotated"));

    let devin_ready = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: DEVIN_BASE_URL.into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-devin".into(),
        )
        .await?;
    let devin_provider = gateway
        .admin()
        .create_provider_with_oauth_session(
            &devin_ready.session_id,
            CreateProvider {
                name: Some("Devin Refresh".into()),
                source: ProviderSourceInput::Custom {
                    vendor: "devin".into(),
                    channel: "devin".into(),
                    protocol: Some("devin-connect".into()),
                    base_url: DEVIN_BASE_URL.into(),
                    models_source: None,
                    static_models: None,
                },
                credential: ProviderCredentialInput::None,
                vendor_options: Default::default(),
                proxy_mode: "none".into(),
            },
        )
        .await?;
    let devin_cred = gateway
        .storage
        .oauth_credentials()
        .get(&devin_provider.id)
        .await?
        .expect("devin cred");
    assert_eq!(devin_cred.access_token, "devin-access");
    assert_eq!(
        devin_cred.refresh_token.as_deref(),
        Some("rt-devin-rotated")
    );

    gateway.shutdown().await;
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn refresh_token_login_rejects_kiro_and_invalid_tokens_without_leaking_sessions()
-> anyhow::Result<()> {
    let server = local_tls_server(1, move |_| LocalResponse {
        status: "400 Bad Request",
        content_type: "application/json",
        body: serde_json::to_vec(&json!({ "error": "invalid_grant" })).expect("error JSON"),
        release: None,
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &["kiro", "openai-codex"]).await?;

    let blank_err = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: None,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: Some("open-responses".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "   ".into(),
        )
        .await
        .expect_err("blank token must fail");
    assert!(
        blank_err
            .to_string()
            .contains("AUTH_REFRESH_TOKEN_REQUIRED")
    );

    let control_err = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: None,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: Some("open-responses".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "bad\ntoken".into(),
        )
        .await
        .expect_err("control chars must fail");
    assert!(
        control_err
            .to_string()
            .contains("AUTH_REFRESH_TOKEN_INVALID")
    );

    let kiro_err = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "kiro".into(),
                channel: "oauth".into(),
                provider_id: None,
                base_url: "https://runtime.us-east-1.kiro.dev".into(),
                protocol: Some("kiro-generate-assistant-response-oauth".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-kiro".into(),
        )
        .await
        .expect_err("kiro must not support refresh-token-only login");
    assert!(
        kiro_err
            .to_string()
            .contains("AUTH_REFRESH_TOKEN_NOT_SUPPORTED")
    );

    let upstream_err = gateway
        .admin()
        .init_oauth_session_with_refresh_token(
            AuthSessionCandidate {
                vendor_id: "openai-codex".into(),
                channel: "codex".into(),
                provider_id: None,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                protocol: Some("open-responses".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".into(),
            },
            "rt-revoked".into(),
        )
        .await
        .expect_err("invalid_grant must fail");
    assert!(upstream_err.to_string().contains("AUTH_EXCHANGE_REJECTED"));
    assert!(gateway.auth_sessions.read().await.is_empty());

    gateway.shutdown().await;
    server.task.await??;
    Ok(())
}
