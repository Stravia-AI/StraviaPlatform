//! 统一读取路径的资源取得入口：把原 media 下载器并入 fetch 的 `HttpBackend` 网络缝。
//!
//! 公网 URL 与 Artifact 字节下载共用此处实现：按每跳动态/显式代理决策决定直连或代理：
//! - 直连 / 无系统代理 / 命中绕过规则时，DNS 先解析并核验全部公网地址，连接固定到
//!   已验证地址并禁用环境代理，实际连接地址再次核验；
//! - 显式代理时由代理承担 origin 解析，代理无效或不可达时直接失败，绝不静默回退直连；
//! - 重定向复用父级逐跳复验算法，每跳预算为 5 跳，且每跳重验 URL 公网策略与代理规则。
//!
//! 内置 Stage-1 Web Fetch 在单次请求中取得 HTML/文件正文（按网页 10MiB、其他资源 100MiB
//! 施加字节上限），不再先探头后丢弃正文再二次抓取。完整 Content-Type 与最终 URL 原样保留。

use std::{net::IpAddr, time::Duration};

use futures::StreamExt;
use url::Url;

use super::{
    get_redirects, policy, BackendFuture, FetchError, FetchErrorCode, FetchTransportFailure,
    HttpBackend, HttpResponse, DOWNLOAD_BYTE_CAP,
};

/// 单请求（含正文流式读取）总超时，沿用原 media 下载器语义。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// 资源下载的重定向预算。
const RESOURCE_REDIRECT_LIMIT: usize = 5;
/// 非网页资源的字节上限；网页正文仍使用父级 [`DOWNLOAD_BYTE_CAP`]。
pub(crate) const RESOURCE_DOWNLOAD_BYTE_CAP: usize = 100 * 1024 * 1024;
/// Stage-1 非 2xx 响应体读取上限，仅用于识别 WAF/JS 挑战信号。
const STAGE1_ERROR_BODY_CAP: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchProxyTarget {
    /// Direct connection: MUST enforce public DNS check, pinning, and `remote_addr` validation.
    Direct,
    /// Route through this validated proxy URL. Never silently falls back to `Direct`.
    Proxy { url: Url, force_http1: bool },
}

pub trait FetchProxyResolver: Send + Sync {
    /// Resolves the proxy target for a single validated public URL (or redirect hop).
    /// Returning `Err` aborts immediately and never falls back to direct.
    fn resolve(&self, url: &Url) -> Result<FetchProxyTarget, FetchError>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DirectProxyResolver;

impl FetchProxyResolver for DirectProxyResolver {
    fn resolve(&self, _url: &Url) -> Result<FetchProxyTarget, FetchError> {
        Ok(FetchProxyTarget::Direct)
    }
}

/// 统一读取的资源取得结果。
///
/// `body` 为 `None` 表示 HTML 探测在响应头结束；`Some`（包括空文本）表示
/// 已一次请求取得完整正文。`content_type` 是完整 Content-Type 头，
/// `final_url` 是重定向链结束后的最终 URL。
#[derive(Debug)]
pub struct ReadResource {
    pub content_type: String,
    pub final_url: String,
    pub body: Option<Vec<u8>>,
}

/// Stage-1 内置轻量 HTTP 单次抓取结果（用于网页与非网页的统一首跳判断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage1HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub final_url: String,
    pub headers_waf_challenge: bool,
    pub body: Vec<u8>,
    pub attempts: u32,
    pub transferred_bytes: u64,
}

#[derive(Clone, Copy)]
enum FetchBackendMode {
    Resource { stop_at_html: bool },
    Stage1WebFetch,
}

/// 取得一个公网 HTTP(S) 资源（直连语义，保持兼容）。
pub async fn fetch_read_resource(
    value: &str,
    stop_at_html: bool,
) -> Result<ReadResource, FetchError> {
    fetch_read_resource_with_proxy(value, stop_at_html, &DirectProxyResolver).await
}

/// 取得一个公网 HTTP(S) 资源，并在每一跳应用代理决策与 SSRF 校验。
pub async fn fetch_read_resource_with_proxy(
    value: &str,
    stop_at_html: bool,
    proxy: &dyn FetchProxyResolver,
) -> Result<ReadResource, FetchError> {
    let backend = ResourceBackend {
        mode: FetchBackendMode::Resource { stop_at_html },
        proxy,
    };
    fetch_read_resource_with(value, stop_at_html, &backend).await
}

/// 执行一次内置 Stage-1 HTTP(S) GET，并在单次请求中保留正文与状态码用于 T1 判定。
pub async fn fetch_stage1_resource(
    value: &str,
    proxy: &dyn FetchProxyResolver,
) -> Result<Stage1HttpResponse, FetchError> {
    let backend = ResourceBackend {
        mode: FetchBackendMode::Stage1WebFetch,
        proxy,
    };
    fetch_stage1_resource_with(value, &backend).await
}

async fn fetch_read_resource_with(
    value: &str,
    stop_at_html: bool,
    backend: &impl HttpBackend,
) -> Result<ReadResource, FetchError> {
    let requested_url = policy::validate_url(value)?;
    let (final_url, response, _) =
        get_redirects(requested_url, backend, RESOURCE_REDIRECT_LIMIT).await?;
    if !(200..300).contains(&response.status) {
        return Err(FetchError::unavailable(format!(
            "HTTP request returned status {}",
            response.status
        )));
    }
    let content_type = response
        .content_type
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".into());
    let body = if stop_at_html && is_html_content(&content_type) {
        None
    } else {
        Some(response.body)
    };
    Ok(ReadResource {
        content_type,
        final_url: final_url.into(),
        body,
    })
}

async fn fetch_stage1_resource_with(
    value: &str,
    backend: &impl HttpBackend,
) -> Result<Stage1HttpResponse, FetchError> {
    let requested_url = policy::validate_url(value)?;
    let (final_url, response, attempts) =
        get_redirects(requested_url, backend, RESOURCE_REDIRECT_LIMIT).await?;
    let content_type = response
        .content_type
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "application/octet-stream".into());
    let transferred_bytes = response.body.len() as u64;
    Ok(Stage1HttpResponse {
        status: response.status,
        content_type,
        final_url: final_url.into(),
        headers_waf_challenge: response.headers_waf_challenge,
        body: response.body,
        attempts,
        transferred_bytes,
    })
}

/// 按跳执行代理决策 + 直连 SSRF 校验的资源后端。
struct ResourceBackend<'a> {
    mode: FetchBackendMode,
    proxy: &'a dyn FetchProxyResolver,
}

impl HttpBackend for ResourceBackend<'_> {
    fn resolve_proxy(&self, url: &Url) -> Result<FetchProxyTarget, FetchError> {
        self.proxy.resolve(url)
    }

    fn resolve<'a>(&'a self, url: &'a Url) -> BackendFuture<'a, Result<Vec<IpAddr>, FetchError>> {
        Box::pin(super::resolve_url_ips(url))
    }

    fn get<'a>(
        &'a self,
        url: &'a Url,
        proxy: &'a FetchProxyTarget,
        addresses: &'a [IpAddr],
    ) -> BackendFuture<'a, Result<HttpResponse, FetchError>> {
        Box::pin(async move {
            let (response, exchange) = match proxy {
                FetchProxyTarget::Direct => {
                    let client = super::build_pinned_direct_client(
                        url,
                        addresses,
                        DOWNLOAD_TIMEOUT,
                        "resource",
                    )?;
                    super::send_verified_get(&client, url, addresses, "resource").await?
                }
                FetchProxyTarget::Proxy {
                    url: proxy_url,
                    force_http1,
                } => {
                    let client = super::build_proxied_client(
                        proxy_url,
                        *force_http1,
                        DOWNLOAD_TIMEOUT,
                        "resource",
                    )?;
                    super::send_proxied_get(&client, url, "resource").await?
                }
            };
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            let content_type = header("content-type");
            let location = header("location");
            let headers_waf_challenge = has_waf_challenge_headers(response.headers());
            let status = response.status().as_u16();
            let html = content_type.as_deref().is_some_and(is_html_content);

            if (300..400).contains(&status) {
                if let Some(exchange) = &exchange {
                    exchange.gap("http_resource_body_not_consumed");
                }
                return Ok(HttpResponse {
                    status,
                    content_type,
                    location,
                    headers_waf_challenge,
                    body: Vec::new(),
                });
            }

            if !(200..300).contains(&status) {
                match self.mode {
                    FetchBackendMode::Resource { .. } => {
                        if let Some(exchange) = &exchange {
                            exchange.gap("http_resource_body_not_consumed");
                        }
                        return Ok(HttpResponse {
                            status,
                            content_type,
                            location,
                            headers_waf_challenge,
                            body: Vec::new(),
                        });
                    }
                    FetchBackendMode::Stage1WebFetch => {
                        let body =
                            read_bounded_error_body(response, exchange, STAGE1_ERROR_BODY_CAP)
                                .await;
                        return Ok(HttpResponse {
                            status,
                            content_type,
                            location,
                            headers_waf_challenge,
                            body,
                        });
                    }
                }
            }

            if matches!(self.mode, FetchBackendMode::Resource { stop_at_html: true }) && html {
                if let Some(exchange) = &exchange {
                    exchange.gap("http_resource_body_not_consumed");
                }
                return Ok(HttpResponse {
                    status,
                    content_type,
                    location,
                    headers_waf_challenge,
                    body: Vec::new(),
                });
            }

            let cap = body_cap(html);
            if let Some(size) = response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<usize>().ok())
            {
                if size > cap {
                    if let Some(exchange) = &exchange {
                        exchange.gap("http_response_declared_size_limit");
                    }
                    return Err(response_too_large(cap));
                }
            }
            let stream = crate::wire::stream(response, exchange);
            futures::pin_mut!(stream);
            let mut body = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| {
                    if error.is_timeout() {
                        FetchError::with_transport(
                            FetchErrorCode::Unavailable,
                            FetchTransportFailure::Timeout,
                            format!("resource body timed out: {error}"),
                        )
                    } else {
                        FetchError::unavailable(format!("resource body failed: {error}"))
                    }
                })?;
                if body.len().saturating_add(chunk.len()) > cap {
                    return Err(response_too_large(cap));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpResponse {
                status,
                content_type,
                location,
                headers_waf_challenge,
                body,
            })
        })
    }
}

async fn read_bounded_error_body(
    response: reqwest::Response,
    exchange: Option<crate::wire::Exchange>,
    cap: usize,
) -> Vec<u8> {
    let stream = crate::wire::stream(response, exchange);
    futures::pin_mut!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            break;
        };
        let remaining = cap.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    body
}

fn has_waf_challenge_headers(headers: &reqwest::header::HeaderMap) -> bool {
    let header_contains = |name: &str, needle: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains(needle))
    };
    header_contains("cf-mitigated", "challenge")
        || header_contains("x-amzn-waf-action", "challenge")
        || header_contains("x-amzn-waf-action", "captcha")
        || header_contains("x-datadome", "protected")
}

#[must_use]
pub fn is_html_content(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
}

fn body_cap(html: bool) -> usize {
    if html {
        DOWNLOAD_BYTE_CAP
    } else {
        RESOURCE_DOWNLOAD_BYTE_CAP
    }
}

fn response_too_large(cap: usize) -> FetchError {
    FetchError::new(
        FetchErrorCode::ResponseTooLarge,
        format!("resource exceeds the {cap}-byte safety cap"),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::atomic::Ordering,
    };

    use crate::fetch::tests::StubBackend;

    use super::*;

    fn redirect(location: &str) -> HttpResponse {
        HttpResponse {
            status: 302,
            content_type: None,
            location: Some(location.into()),
            headers_waf_challenge: false,
            body: Vec::new(),
        }
    }

    fn set_responses(backend: &StubBackend, responses: impl IntoIterator<Item = HttpResponse>) {
        *backend.responses.lock() = responses.into_iter().collect();
    }

    fn requested(backend: &StubBackend) -> Vec<String> {
        backend.requested_urls.lock().clone()
    }

    fn request_count(backend: &StubBackend) -> usize {
        backend.requests.load(Ordering::Relaxed)
    }

    #[tokio::test]
    async fn rejects_non_public_urls_before_network_io() {
        for url in [
            "file:///etc/passwd",
            "http://user:password@example.com/",
            "http://localhost/",
            "http://service.local/",
            "http://127.0.0.1/",
            "http://192.168.1.1/",
            "http://127.0.0.1../",
            "http://[::1]/",
            "http://[2002:a00:100::1]/",
        ] {
            let backend = StubBackend::response("text/plain", "unused");
            let error = fetch_read_resource_with(url, false, &backend)
                .await
                .unwrap_err();
            assert_eq!(error.code(), FetchErrorCode::InvalidUrl, "{url}");
            assert_eq!(request_count(&backend), 0, "{url}");
        }
    }

    #[tokio::test]
    async fn rejects_private_dns_answers_before_http() {
        struct PrivateDns;
        impl HttpBackend for PrivateDns {
            fn resolve<'a>(
                &'a self,
                _url: &'a Url,
            ) -> BackendFuture<'a, Result<Vec<IpAddr>, FetchError>> {
                Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]) })
            }

            fn get<'a>(
                &'a self,
                _url: &'a Url,
                _proxy: &'a FetchProxyTarget,
                _addresses: &'a [IpAddr],
            ) -> BackendFuture<'a, Result<HttpResponse, FetchError>> {
                Box::pin(async { unreachable!("private DNS answers must stop before HTTP") })
            }
        }
        let error = fetch_read_resource_with("https://example.com/asset", false, &PrivateDns)
            .await
            .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::InvalidUrl);
    }

    #[tokio::test]
    async fn rejects_redirect_into_private_network_before_second_request() {
        let backend = StubBackend::default();
        set_responses(&backend, [redirect("http://192.168.1.1/asset")]);
        let error = fetch_read_resource_with("https://example.com/asset", false, &backend)
            .await
            .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::InvalidUrl);
        assert_eq!(request_count(&backend), 1);
    }

    #[tokio::test]
    async fn html_probe_ends_at_headers_without_a_body() {
        let backend = StubBackend::response("text/html; charset=utf-8", "ignored body");
        let resource =
            fetch_read_resource_with("https://example.com/page?utm=source", true, &backend)
                .await
                .expect("html probe succeeds");
        assert_eq!(resource.body, None);
        assert_eq!(resource.content_type, "text/html; charset=utf-8");
        assert_eq!(resource.final_url, "https://example.com/page?utm=source");
        assert_eq!(request_count(&backend), 1);
    }

    #[tokio::test]
    async fn full_download_preserves_signed_query_content_type_and_final_url() {
        let backend = StubBackend::default();
        set_responses(
            &backend,
            [
                redirect("https://cdn.example.net/file.png?sig=a%2Bb&question=platform"),
                HttpResponse {
                    status: 200,
                    content_type: Some("image/png; name=\"asset.png\"".into()),
                    location: None,
                    headers_waf_challenge: false,
                    body: vec![1, 2, 3],
                },
            ],
        );
        // `:download` 选择器被剥离，其余源 URL（含 `question=` 查询参数）原样保留。
        let stravia_web_access_contract::read_path::ReadTarget::Resource(path) =
            stravia_web_access_contract::read_path::parse_read_input(
                &stravia_web_access_contract::read_path::ReadInput {
                    path: "https://example.com/file.png?sig=a%2Bb&question=platform:download"
                        .into(),
                    body: None,
                },
            )
            .expect("resource path")
        else {
            panic!("resource target")
        };
        assert_eq!(
            path.url,
            "https://example.com/file.png?sig=a%2Bb&question=platform"
        );
        let resource = fetch_read_resource_with(&path.url, false, &backend)
            .await
            .expect("resource download succeeds");
        assert_eq!(resource.body, Some(vec![1, 2, 3]));
        assert_eq!(resource.content_type, "image/png; name=\"asset.png\"");
        assert_eq!(
            resource.final_url,
            "https://cdn.example.net/file.png?sig=a%2Bb&question=platform"
        );
        // 源 URL 的签名查询串按原始顺序原样抵达每一跳，不被重排或重编码。
        assert_eq!(
            requested(&backend),
            [
                "https://example.com/file.png?sig=a%2Bb&question=platform",
                "https://cdn.example.net/file.png?sig=a%2Bb&question=platform",
            ]
        );
    }

    #[tokio::test]
    async fn empty_text_resource_is_readable() {
        let backend = StubBackend::response("text/plain; charset=utf-8", Vec::<u8>::new());
        let resource = fetch_read_resource_with("https://example.com/empty.txt", false, &backend)
            .await
            .expect("empty text succeeds");
        assert_eq!(resource.body, Some(Vec::new()));
        assert_eq!(request_count(&backend), 1);
    }

    #[tokio::test]
    async fn redirect_budget_is_five_hops() {
        let five_hops = StubBackend::default();
        set_responses(
            &five_hops,
            (0..5)
                .map(|index| redirect(&format!("https://example.com/hop{index}")))
                .chain([HttpResponse {
                    status: 200,
                    content_type: Some("text/plain".into()),
                    location: None,
                    headers_waf_challenge: false,
                    body: b"final".to_vec(),
                }]),
        );
        let resource = fetch_read_resource_with("https://example.com/start", false, &five_hops)
            .await
            .expect("five redirects stay within the resource budget");
        assert_eq!(resource.body, Some(b"final".to_vec()));
        assert_eq!(resource.final_url, "https://example.com/hop4");
        assert_eq!(request_count(&five_hops), 6);

        let exhausted = StubBackend::default();
        set_responses(
            &exhausted,
            (0..6).map(|index| redirect(&format!("https://example.com/hop{index}"))),
        );
        let error = fetch_read_resource_with("https://example.com/start", false, &exhausted)
            .await
            .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::Unavailable);
        assert_eq!(request_count(&exhausted), 6);
    }

    #[tokio::test]
    async fn rejects_http_error_status() {
        let backend = StubBackend::default();
        set_responses(
            &backend,
            [HttpResponse {
                status: 404,
                content_type: Some("text/plain".into()),
                location: None,
                headers_waf_challenge: false,
                body: Vec::new(),
            }],
        );
        let error = fetch_read_resource_with("https://example.com/missing", false, &backend)
            .await
            .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::Unavailable);
    }

    #[tokio::test]
    async fn proxy_to_direct_redirect_revalidates_dns_on_direct_hop() {
        struct SplitHopBackend;
        impl HttpBackend for SplitHopBackend {
            fn resolve_proxy(&self, url: &Url) -> Result<FetchProxyTarget, FetchError> {
                if url.host_str() == Some("proxied.example.com") {
                    Ok(FetchProxyTarget::Proxy {
                        url: Url::parse("http://127.0.0.1:8080").unwrap(),
                        force_http1: false,
                    })
                } else {
                    Ok(FetchProxyTarget::Direct)
                }
            }

            fn resolve<'a>(
                &'a self,
                url: &'a Url,
            ) -> BackendFuture<'a, Result<Vec<IpAddr>, FetchError>> {
                Box::pin(async move {
                    if url.host_str() == Some("proxied.example.com") {
                        unreachable!("proxied hop must not trigger local DNS resolution");
                    }
                    // Redirect target resolves to private IP -> MUST be rejected before HTTP.
                    Ok(vec![IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40))])
                })
            }

            fn get<'a>(
                &'a self,
                url: &'a Url,
                proxy: &'a FetchProxyTarget,
                _addresses: &'a [IpAddr],
            ) -> BackendFuture<'a, Result<HttpResponse, FetchError>> {
                Box::pin(async move {
                    assert!(
                        matches!(proxy, FetchProxyTarget::Proxy { .. }),
                        "bypassed private hop must be stopped before HTTP: {url}"
                    );
                    Ok(redirect("https://bypassed-private-dns.example.com/secret"))
                })
            }
        }

        let error =
            fetch_stage1_resource_with("https://proxied.example.com/start", &SplitHopBackend)
                .await
                .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::InvalidUrl);
    }

    #[tokio::test]
    async fn unreachable_explicit_proxy_fails_directly_without_direct_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = listener.local_addr().unwrap();
        drop(listener);

        struct DeadProxyResolver(Url);
        impl FetchProxyResolver for DeadProxyResolver {
            fn resolve(&self, _url: &Url) -> Result<FetchProxyTarget, FetchError> {
                Ok(FetchProxyTarget::Proxy {
                    url: self.0.clone(),
                    force_http1: false,
                })
            }
        }

        let resolver = DeadProxyResolver(Url::parse(&format!("http://{dead_addr}")).unwrap());
        let error = fetch_stage1_resource("https://unresolvable-proxy-test.invalid/", &resolver)
            .await
            .unwrap_err();
        assert_eq!(error.code(), FetchErrorCode::Unavailable);
        assert_eq!(
            error.transport_failure(),
            Some(FetchTransportFailure::ProxyConnect)
        );
        assert_eq!(error.stage1_escalation_reason(), None);
    }

    #[tokio::test]
    async fn explicit_socks5h_proxy_serves_stage1_html_redirect_and_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 302 Found\r\nLocation: http://unresolvable-proxy-test.invalid/article\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 109\r\nConnection: close\r\n\r\n<html><head><title>Proxied Title</title></head><body><article><p>Proxied stage1 body</p></article></body></html>",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut greeting = [0; 2];
                socket.read_exact(&mut greeting).await.unwrap();
                let mut methods = vec![0; usize::from(greeting[1])];
                socket.read_exact(&mut methods).await.unwrap();
                socket.write_all(&[5, 0]).await.unwrap();
                let mut header = [0; 4];
                socket.read_exact(&mut header).await.unwrap();
                assert_eq!(header, [5, 1, 0, 3]);
                let len = socket.read_u8().await.unwrap();
                let mut host = vec![0; usize::from(len)];
                socket.read_exact(&mut host).await.unwrap();
                assert_eq!(host, b"unresolvable-proxy-test.invalid");
                assert_eq!(socket.read_u16().await.unwrap(), 80);
                socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).await.unwrap();
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    req.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        struct SocksResolver(Url);
        impl FetchProxyResolver for SocksResolver {
            fn resolve(&self, _url: &Url) -> Result<FetchProxyTarget, FetchError> {
                Ok(FetchProxyTarget::Proxy {
                    url: self.0.clone(),
                    force_http1: false,
                })
            }
        }

        let resolver = SocksResolver(Url::parse(&format!("socks5h://{proxy_addr}")).unwrap());
        let response =
            fetch_stage1_resource("http://unresolvable-proxy-test.invalid/start", &resolver)
                .await
                .expect("proxied stage1 succeeds across redirect");
        assert_eq!(response.status, 200);
        assert_eq!(
            response.final_url,
            "http://unresolvable-proxy-test.invalid/article"
        );
        assert_eq!(response.attempts, 2);
        let converted = crate::fetch::convert_read_bytes(
            &response.body,
            &response.content_type,
            Some(&Url::parse(&response.final_url).unwrap()),
            false,
        )
        .unwrap();
        assert_eq!(converted.title.as_deref(), Some("Proxied Title"));
        assert!(converted.text.contains("Proxied stage1 body"));
        server.await.unwrap();
    }

    #[test]
    fn t1_escalation_classifier_matches_exact_boundaries() {
        use crate::fetch::{classify_stage1_http_escalation, Stage1EscalationReason};

        assert_eq!(
            classify_stage1_http_escalation(401, "text/html", false, b"auth", None),
            Some(Stage1EscalationReason::Http401)
        );
        assert_eq!(
            classify_stage1_http_escalation(403, "text/html", false, b"forbidden", None),
            Some(Stage1EscalationReason::Http403)
        );
        assert_eq!(
            classify_stage1_http_escalation(429, "text/html", false, b"rate", None),
            Some(Stage1EscalationReason::Http429)
        );
        assert_eq!(
            classify_stage1_http_escalation(503, "text/html", false, b"busy", None),
            Some(Stage1EscalationReason::Http503)
        );
        assert_eq!(
            classify_stage1_http_escalation(404, "text/html", true, b"cf-turnstile", None),
            None
        );
        assert_eq!(
            classify_stage1_http_escalation(410, "text/html", true, b"Just a moment...", None),
            None
        );
        assert_eq!(
            classify_stage1_http_escalation(202, "text/html", true, b"<html></html>", Some("")),
            Some(Stage1EscalationReason::WafChallenge)
        );
        assert_eq!(
            classify_stage1_http_escalation(
                200,
                "text/html",
                false,
                b"<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>",
                Some("")
            ),
            Some(Stage1EscalationReason::SpaEmpty)
        );
        assert_eq!(
            classify_stage1_http_escalation(
                200,
                "text/html",
                false,
                b"<html><body><div id=\"__next\"><p>Loading...</p></div><script src=\"/chunk.js\"></script></body></html>",
                Some("Loading...")
            ),
            Some(Stage1EscalationReason::SpaShort)
        );
        // Short static HTML without SPA/JS challenge hints must NOT escalate.
        assert_eq!(
            classify_stage1_http_escalation(
                200,
                "text/html",
                false,
                b"<html><body><p>Hello static page.</p></body></html>",
                Some("Hello static page.")
            ),
            None
        );
        // Long prose article mentioning Cloudflare / Please enable JavaScript must NOT escalate.
        let long_prose = "Cloudflare and Please enable JavaScript discussion. ".repeat(10);
        assert_eq!(
            classify_stage1_http_escalation(
                200,
                "text/html",
                false,
                long_prose.as_bytes(),
                Some(&long_prose)
            ),
            None
        );
        // Non-HTML 200 never escalates.
        assert_eq!(
            classify_stage1_http_escalation(200, "application/json", false, b"{}", None),
            None
        );
    }
}
