use super::*;
use crate::GatewayAdminExt;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use stravia_core::db::models::{CreateApiKey, CreateRoute, CreateTarget, RoutePurpose};
use stravia_core::provider_models::CreateManualProviderModel;
use tower::ServiceExt;

#[path = "../../crates/stravia-vendor-command-code/tests/gateway/shape.rs"]
mod command_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-devin/tests/gateway/shape.rs"]
mod devin_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-grok/tests/gateway/shape.rs"]
mod grok_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-kiro/tests/gateway/shape.rs"]
mod kiro_shape_acceptance_tests;
#[path = "../../crates/stravia-vendor-opencode-free/tests/gateway/shape.rs"]
mod opencode_shape_acceptance_tests;

struct CapturedInference {
    hello: Vec<u8>,
    head: String,
    body: Vec<u8>,
}

struct CapturedH2 {
    hello: Vec<u8>,
    fields: Vec<(String, String)>,
    settings: Vec<(u16, u32)>,
    windows: Vec<(u32, u32)>,
    body: Vec<u8>,
}

async fn write_h2_frame(
    socket: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    flags: u8,
    stream: u32,
    payload: &[u8],
) -> anyhow::Result<()> {
    let len = payload.len();
    let id = stream.to_be_bytes();
    socket
        .write_all(&[
            (len >> 16) as u8,
            (len >> 8) as u8,
            len as u8,
            kind,
            flags,
            id[0],
            id[1],
            id[2],
            id[3],
        ])
        .await?;
    socket.write_all(payload).await?;
    socket.flush().await?;
    Ok(())
}

async fn h1_capture_server(
    hostname: &str,
    response: LocalResponse,
) -> anyhow::Result<(
    LocalTlsServer,
    tokio::sync::oneshot::Receiver<CapturedInference>,
)> {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![hostname.to_owned()])?;
    let certificate_der = cert.der().to_vec();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (capture_tx, capture_rx) = tokio::sync::oneshot::channel();
    let (_request_tx, requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await?;
        // Read a complete record rather than polling a partially arrived TCP packet.
        // The tested host ClientHello fits one TLS record, including hybrid shares.
        let mut record = [0; 5];
        tcp.read_exact(&mut record).await?;
        anyhow::ensure!(record[0] == 22, "expected ClientHello record");
        let len = usize::from(u16::from_be_bytes([record[3], record[4]]));
        anyhow::ensure!(
            (4..=16384).contains(&len),
            "invalid ClientHello record length"
        );
        let mut hello = record.to_vec();
        hello.resize(5 + len, 0);
        tcp.read_exact(&mut hello[5..]).await?;
        anyhow::ensure!(
            hello[5] == 1
                && u32::from_be_bytes([0, hello[6], hello[7], hello[8]]) as usize + 4 == len,
            "expected a complete ClientHello handshake"
        );
        let (reader, writer) = tcp.into_split();
        let replay = std::io::Cursor::new(hello.clone()).chain(reader);
        let mut socket = acceptor.accept(tokio::io::join(replay, writer)).await?;
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        let (head_end, body_len) = loop {
            let count = socket.read(&mut buffer).await?;
            anyhow::ensure!(
                count > 0 && received.len() < 4 * 1024 * 1024,
                "incomplete inference request"
            );
            received.extend_from_slice(&buffer[..count]);
            if let Some(end) = received.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let head = std::str::from_utf8(&received[..end])?;
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .context("inference Content-Length")?
                    .1
                    .trim()
                    .parse::<usize>()?;
                anyhow::ensure!(length <= 4 * 1024 * 1024, "oversized inference body");
                break (end + 4, length);
            }
        };
        while received.len() < head_end + body_len {
            let count = socket.read(&mut buffer).await?;
            anyhow::ensure!(count > 0, "truncated inference body");
            received.extend_from_slice(&buffer[..count]);
        }
        let capture = CapturedInference {
            hello,
            head: String::from_utf8(received[..head_end].to_vec())?,
            body: received[head_end..head_end + body_len].to_vec(),
        };
        write_local_response(&mut socket, response).await?;
        capture_tx
            .send(capture)
            .map_err(|_| anyhow::anyhow!("inference capture receiver dropped"))?;
        Ok(Vec::new())
    });
    Ok((
        LocalTlsServer {
            address,
            certificate_der,
            requests,
            task,
        },
        capture_rx,
    ))
}

async fn inference_gateway(
    server: &LocalTlsServer,
    vendor: &str,
) -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let directory = tempfile::tempdir()?;
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let gateway = stravia_core::plugin::test_support::gateway_from_storage_with_loopback_tls(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(stravia_core::storage::SqliteStorage::from_pool(pool)),
        server.address,
        &server.certificate_der,
        ALLOWED_TEST_HOSTS,
        Some(Arc::new(crate::AdminRuntime::new())),
    )
    .await?;
    stravia_core::plugin::test_support::install_distributed_vendor(&gateway, vendor).await?;
    Ok((directory, gateway))
}

async fn route_key(
    gateway: &Gateway,
    provider_id: &str,
    model: &str,
    route_name: &str,
) -> anyhow::Result<String> {
    gateway.admin().create_manual_provider_model(provider_id, model, CreateManualProviderModel {
        metadata: json!({"id":model, "name":model, "modalities":{"input":["text"],"output":["text"]}}),
        template_id: None,
    }).await?;
    gateway
        .admin()
        .create_model(CreateRoute {
            model_id: route_name.into(),
            display_name: None,
            purpose: RoutePurpose::Inference,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider_id.into(),
                worker_id: None,
                worker_engine_id: None,
                model: model.into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: Some(0),
                target_cooldown_ms: Some(0),
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    Ok(gateway
        .admin()
        .create_api_key(CreateApiKey {
            project_id: None,
            key: None,
            name: route_name.into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?
        .token)
}
