//! Core-internal white-box Codex shape & generation-chain acceptance tests.
//! Mounted inside `stravia-core` so they can inspect `generation_chains`,
//! `JournalScope`, and `plugin::network::shape::tests` directly.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use base64::Engine as _;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::Gateway;
use crate::config::GatewayConfig;

#[path = "../../crates/stravia-vendor-codex/tests/gateway/shape.rs"]
mod codex_shape_acceptance_tests;

const ALLOWED_CODEX_HOSTS: &[&str] = &["auth.openai.com", "chatgpt.com", "localhost"];

#[derive(Clone, Debug)]
struct ObservedRequest {}

struct LocalTlsServer {
    address: SocketAddr,
    certificate_der: Vec<u8>,
    #[allow(dead_code)]
    requests: mpsc::UnboundedReceiver<ObservedRequest>,
    #[allow(dead_code)]
    task: tokio::task::JoinHandle<anyhow::Result<Vec<ObservedRequest>>>,
}

fn local_vendor_network(
    address: SocketAddr,
    certificate_der: &[u8],
) -> anyhow::Result<crate::plugin::network::VendorNetworkConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(certificate_der))?;
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    )
    .build()?;
    struct CodexLoopbackResolver(SocketAddr);
    impl crate::plugin::network::transport::Resolver for CodexLoopbackResolver {
        fn resolve<'a>(
            &'a self,
            host: &'a str,
            _port: u16,
        ) -> std::pin::Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>
        {
            Box::pin(async move {
                if ALLOWED_CODEX_HOSTS.contains(&host) {
                    Ok(vec![self.0])
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("test DNS blocked undeclared host {host}"),
                    ))
                }
            })
        }
    }
    Ok(crate::plugin::network::VendorNetworkConfig {
        shapes: Arc::new(
            crate::plugin::network::shape::ShapeRegistry::builtin_with_verifier(verifier)?,
        ),
        resolver: Arc::new(CodexLoopbackResolver(address)),
    })
}

async fn gateway_for_storage(
    server: &LocalTlsServer,
    vendors: &[&str],
    storage: crate::storage::traits::DynStorage,
) -> anyhow::Result<(tempfile::TempDir, Gateway)> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::from_storage_with_vendor_network(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        storage,
        local_vendor_network(server.address, &server.certificate_der)?,
        None,
    )
    .await?;
    for vendor in vendors {
        crate::plugin::test_support::install_distributed_vendor(&gateway, vendor).await?;
    }
    Ok((directory, gateway))
}

async fn synthetic_oauth_provider(
    gateway: &Gateway,
    vendor: &str,
    _expired: bool,
) -> anyhow::Result<crate::db::models::Provider> {
    let provider = gateway
        .storage
        .providers()
        .create(crate::db::models::CreateProviderRecord {
            name: format!("{vendor} synthetic"),
            vendor: Some(vendor.into()),
            protocol: "open-responses".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            preset_key: Some("openai".into()),
            channel: Some("codex".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            crate::db::models::UpsertOAuthCredential {
                driver_key: vendor.into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "synthetic-old-access".into(),
                refresh_token: Some("synthetic-old-refresh".into()),
                expires_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
                resource_url: Some("https://chatgpt.com/backend-api/codex".into()),
                ..Default::default()
            },
        )
        .await?;
    Ok(provider)
}
