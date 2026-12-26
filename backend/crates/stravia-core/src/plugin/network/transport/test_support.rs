use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt};

// 从真实 HTTP/1 连接驱动获取带 IO source 的 Rama 错误，避免依赖其私有构造器。
pub(in crate::plugin::network) async fn send_error(error: std::io::Error) -> rama_http_core::Error {
    use bytes::Bytes;
    let reader = tokio_util::io::StreamReader::new(futures::stream::iter([Err::<Bytes, _>(error)]));
    let io = rama_core::ServiceInput::new(tokio::io::join(reader, tokio::io::sink()));
    let (mut sender, connection) = rama_http_core::client::conn::http1::handshake(io)
        .await
        .unwrap();
    let request = rama_http_types::Request::builder()
        .uri("/")
        .body(super::body::RequestBody::new(Bytes::new(), false))
        .unwrap();
    let (response, _) = tokio::join!(biased; sender.send_request(request), connection);
    response.unwrap_err()
}

// Used when TLS is unused or intentionally fails before certificate verification.
pub(super) fn untrusted_tls() -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth()
}

// Read exactly the HTTP head, leaving any following body or upgraded bytes untouched.
pub(in crate::plugin::network) async fn read_headers(
    stream: &mut (impl AsyncRead + Unpin),
) -> Vec<u8> {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 8192, "HTTP headers exceeded test limit");
        headers.push(stream.read_u8().await.unwrap());
    }
    headers
}
