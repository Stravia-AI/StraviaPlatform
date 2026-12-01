mod extract;
pub(crate) mod policy;
pub mod resource;

use std::{future::Future, net::IpAddr, pin::Pin, time::Duration};

use serde::Serialize;
use url::{Host, Url};

use crate::address_policy::is_public_ip;
use extract::ContentKind;

pub(crate) const DOWNLOAD_BYTE_CAP: usize = 10 * 1024 * 1024;
const LOSSY_DECODE_LIMITATION: &str = "The source encoding could not be decoded reliably; the returned text may contain substitutions. Use :download for the original bytes.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchErrorCode {
    InvalidUrl,
    Unavailable,
    UnsupportedMediaType,
    ResponseTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchTransportFailure {
    ProxyUnavailable,
    ProxyConnect,
    Connect,
    Tls,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage1EscalationReason {
    Http401,
    Http403,
    Http429,
    Http503,
    WafChallenge,
    SpaEmpty,
    SpaShort,
    ConnectError,
    TlsError,
    Timeout,
}

impl Stage1EscalationReason {
    #[must_use]
    pub const fn as_fallback_reason(self) -> &'static str {
        match self {
            Self::Http401 => "http_401_upgraded",
            Self::Http403 => "http_403_upgraded",
            Self::Http429 => "http_429_upgraded",
            Self::Http503 => "http_503_upgraded",
            Self::WafChallenge => "waf_challenge_upgraded",
            Self::SpaEmpty => "spa_empty_upgraded",
            Self::SpaShort => "spa_short_upgraded",
            Self::ConnectError => "http_connect_error_upgraded",
            Self::TlsError => "http_tls_error_upgraded",
            Self::Timeout => "http_timeout_upgraded",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct FetchError {
    code: FetchErrorCode,
    transport_failure: Option<FetchTransportFailure>,
    message: String,
}

impl FetchError {
    #[must_use]
    pub fn code(&self) -> FetchErrorCode {
        self.code
    }

    #[must_use]
    pub fn transport_failure(&self) -> Option<FetchTransportFailure> {
        self.transport_failure
    }

    /// Returns `Some(Stage1EscalationReason)` only when a builtin Stage-1 transport error
    /// qualifies for conditional Stage-2 escalation under T1.
    ///
    /// Invalid/SSRF URLs and explicit/system proxy unavailability or proxy connection
    /// failures MUST NOT escalate or fall back to direct.
    #[must_use]
    pub fn stage1_escalation_reason(&self) -> Option<Stage1EscalationReason> {
        if self.code != FetchErrorCode::Unavailable {
            return None;
        }
        match self.transport_failure? {
            FetchTransportFailure::Connect => Some(Stage1EscalationReason::ConnectError),
            FetchTransportFailure::Tls => Some(Stage1EscalationReason::TlsError),
            FetchTransportFailure::Timeout => Some(Stage1EscalationReason::Timeout),
            FetchTransportFailure::ProxyUnavailable | FetchTransportFailure::ProxyConnect => None,
        }
    }

    fn new(code: FetchErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            transport_failure: None,
            message: message.into(),
        }
    }

    pub fn with_transport(
        code: FetchErrorCode,
        transport_failure: FetchTransportFailure,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            transport_failure: Some(transport_failure),
            message: message.into(),
        }
    }

    pub fn proxy_unavailable(message: impl Into<String>) -> Self {
        Self::with_transport(
            FetchErrorCode::Unavailable,
            FetchTransportFailure::ProxyUnavailable,
            message,
        )
    }

    fn invalid_url(value: &str) -> Self {
        Self::new(
            FetchErrorCode::InvalidUrl,
            format!("URL must be public HTTP(S): {value}"),
        )
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(FetchErrorCode::Unavailable, message)
    }
}

/// Text produced by the pure in-memory read conversion pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadText {
    pub text: String,
    pub representation: String,
    pub title: Option<String>,
    pub limitations: Vec<String>,
    pub source_truncated: bool,
}

/// Converts already-downloaded bytes into readable text without any network,
/// script, or secondary resource access.
///
/// HTML uses Readability plus Markdown conversion, with absolute links only
/// when a trusted base URL is supplied. JSON, XML, and text are returned
/// verbatim. `raw` bypasses Readability, Markdown, and reformatting entirely
/// and strictly decodes the source bytes, failing on unknown or invalid
/// character sets instead of substituting replacement characters.
pub fn convert_read_bytes(
    body: &[u8],
    content_type: &str,
    base_url: Option<&Url>,
    raw: bool,
) -> Result<ReadText, FetchError> {
    if raw {
        let decoded = extract::decode_strict(body, content_type)?;
        return match extract::classify(content_type, &decoded) {
            ContentKind::Unsupported => Err(extract::unsupported(content_type)),
            ContentKind::Html
            | ContentKind::Markdown
            | ContentKind::Plain
            | ContentKind::Json
            | ContentKind::Xml => Ok(ReadText {
                text: decoded,
                representation: "raw".into(),
                title: None,
                limitations: Vec::new(),
                source_truncated: false,
            }),
        };
    }
    let decoded = extract::decode_lossy(body, content_type);
    let limitations = decoded
        .lossy
        .then(|| LOSSY_DECODE_LIMITATION.to_string())
        .into_iter()
        .collect::<Vec<_>>();
    match extract::classify(content_type, &decoded.text) {
        ContentKind::Html => {
            let extract = extract::extract_html(&decoded.text, base_url)?;
            Ok(ReadText {
                text: extract.markdown,
                representation: "markdown".into(),
                title: extract.title,
                limitations,
                source_truncated: false,
            })
        }
        ContentKind::Markdown => Ok(ReadText {
            text: decoded.text,
            representation: "markdown".into(),
            title: None,
            limitations,
            source_truncated: false,
        }),
        ContentKind::Plain | ContentKind::Json | ContentKind::Xml => Ok(ReadText {
            text: decoded.text,
            representation: "text".into(),
            title: None,
            limitations,
            source_truncated: false,
        }),
        ContentKind::Unsupported => Err(extract::unsupported(content_type)),
    }
}

type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

trait HttpBackend: Sync {
    fn resolve_proxy(&self, _url: &Url) -> Result<resource::FetchProxyTarget, FetchError> {
        Ok(resource::FetchProxyTarget::Direct)
    }

    fn resolve<'a>(&'a self, url: &'a Url) -> BackendFuture<'a, Result<Vec<IpAddr>, FetchError>>;

    fn get<'a>(
        &'a self,
        url: &'a Url,
        proxy: &'a resource::FetchProxyTarget,
        addresses: &'a [IpAddr],
    ) -> BackendFuture<'a, Result<HttpResponse, FetchError>>;
}

struct HttpResponse {
    status: u16,
    content_type: Option<String>,
    location: Option<String>,
    headers_waf_challenge: bool,
    body: Vec<u8>,
}

async fn get_redirects(
    mut url: Url,
    http: &impl HttpBackend,
    redirect_limit: usize,
) -> Result<(Url, HttpResponse, u32), FetchError> {
    for redirect_count in 0..=redirect_limit {
        policy::validate_parsed_url(&url)?;
        let proxy_target = http.resolve_proxy(&url)?;
        let addresses = match &proxy_target {
            resource::FetchProxyTarget::Direct => resolve_public_addresses(&url, http).await?,
            resource::FetchProxyTarget::Proxy { .. } => Vec::new(),
        };
        let response = http.get(&url, &proxy_target, &addresses).await?;
        let attempts = (redirect_count + 1) as u32;
        if !(300..400).contains(&response.status) {
            return Ok((url, response, attempts));
        }
        if redirect_count == redirect_limit {
            return Err(FetchError::unavailable("HTTP redirect limit exceeded"));
        }
        let location = response
            .location
            .as_deref()
            .ok_or_else(|| FetchError::unavailable("HTTP redirect omitted Location"))?;
        url = url
            .join(location)
            .map_err(|_| FetchError::invalid_url(location))?;
        policy::validate_parsed_url(&url)?;
    }
    unreachable!("redirect loop returns within its bound")
}

async fn resolve_public_addresses(
    url: &Url,
    http: &impl HttpBackend,
) -> Result<Vec<IpAddr>, FetchError> {
    let addresses = http.resolve(url).await?;
    if addresses.is_empty() {
        return Err(FetchError::unavailable(format!(
            "URL hostname had no DNS answers: {}",
            url.host_str().unwrap_or_default()
        )));
    }
    if addresses.iter().any(|address| !is_public_ip(*address)) {
        return Err(FetchError::invalid_url(url.as_str()));
    }
    Ok(addresses)
}

pub(super) async fn resolve_url_ips(url: &Url) -> Result<Vec<IpAddr>, FetchError> {
    match url.host() {
        Some(Host::Ipv4(address)) => return Ok(vec![IpAddr::V4(address)]),
        Some(Host::Ipv6(address)) => return Ok(vec![IpAddr::V6(address)]),
        _ => {}
    }
    let host = url
        .host_str()
        .ok_or_else(|| FetchError::invalid_url(url.as_str()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| FetchError::invalid_url(url.as_str()))?;
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| {
            FetchError::unavailable(format!(
                "URL hostname could not be resolved: {host}: {error}"
            ))
        })?
        .map(|address| address.ip())
        .collect::<Vec<_>>();
    Ok(addresses)
}

pub(super) fn build_pinned_direct_client(
    url: &Url,
    addresses: &[IpAddr],
    timeout: Duration,
    label: &str,
) -> Result<reqwest::Client, FetchError> {
    let host = url
        .host_str()
        .ok_or_else(|| FetchError::invalid_url(url.as_str()))?
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| FetchError::invalid_url(url.as_str()))?;
    let pinned = addresses
        .iter()
        .map(|address| std::net::SocketAddr::new(*address, port))
        .collect::<Vec<_>>();
    // 固定已验证的全部地址，禁用代理与自动重定向；重定向跳转交回父级算法逐跳复验。
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .resolve_to_addrs(&host, &pinned)
        .build()
        .map_err(|error| FetchError::unavailable(format!("{label} client failed: {error}")))
}

pub(super) fn build_proxied_client(
    proxy_url: &Url,
    force_http1: bool,
    timeout: Duration,
    label: &str,
) -> Result<reqwest::Client, FetchError> {
    let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|error| {
        FetchError::with_transport(
            FetchErrorCode::Unavailable,
            FetchTransportFailure::ProxyUnavailable,
            format!("{label} proxy configuration is invalid: {error}"),
        )
    })?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    if force_http1 {
        builder = builder.http1_only();
    }
    builder.build().map_err(|error| {
        FetchError::with_transport(
            FetchErrorCode::Unavailable,
            FetchTransportFailure::ProxyUnavailable,
            format!("{label} client failed: {error}"),
        )
    })
}

pub(super) async fn send_verified_get(
    client: &reqwest::Client,
    url: &Url,
    pinned_addresses: &[IpAddr],
    label: &str,
) -> Result<(reqwest::Response, Option<crate::wire::Exchange>), FetchError> {
    let (response, exchange) = crate::wire::send(
        client.get(url.as_str()),
        stravia_runtime_contract::wire_debug::current(),
        "http",
    )
    .await
    .map_err(|error| map_reqwest_send_error(&error, false, label))?;
    let connected = response.remote_addr().ok_or_else(|| {
        FetchError::unavailable(format!("{label} connection omitted its remote address"))
    })?;
    if !is_public_ip(connected.ip())
        || !pinned_addresses
            .iter()
            .any(|address| *address == connected.ip())
    {
        return Err(FetchError::invalid_url(url.as_str()));
    }
    Ok((response, exchange))
}

pub(super) async fn send_proxied_get(
    client: &reqwest::Client,
    url: &Url,
    label: &str,
) -> Result<(reqwest::Response, Option<crate::wire::Exchange>), FetchError> {
    crate::wire::send(
        client.get(url.as_str()),
        stravia_runtime_contract::wire_debug::current(),
        "http",
    )
    .await
    .map_err(|error| map_reqwest_send_error(&error, true, label))
}

fn error_chain_indicates_tls(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(node) = current {
        let lower = node.to_string().to_ascii_lowercase();
        if lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("certificate")
            || lower.contains("handshake")
            || lower.contains("rustls")
        {
            return true;
        }
        current = node.source();
    }
    false
}

fn map_reqwest_send_error(error: &reqwest::Error, via_proxy: bool, label: &str) -> FetchError {
    let failure = if error.is_timeout() {
        FetchTransportFailure::Timeout
    } else if error_chain_indicates_tls(error) {
        FetchTransportFailure::Tls
    } else if via_proxy {
        FetchTransportFailure::ProxyConnect
    } else if error.is_connect() {
        FetchTransportFailure::Connect
    } else {
        FetchTransportFailure::Connect
    };
    FetchError::with_transport(
        FetchErrorCode::Unavailable,
        failure,
        format!("{label} request failed: {error}"),
    )
}

/// Evaluates whether a builtin Stage-1 HTTP response qualifies for T1 Stage-2 escalation.
///
/// Escalates ONLY on:
/// - Anti-bot/block HTTP statuses (`401`, `403`, `429`, `503`) or typical WAF/JS challenge signals
/// - `2xx` HTML where extracted readable text is empty, or `< 200` chars with SPA script/JS challenge hints
///
/// NEVER escalates on `404`, `410`, normal static `2xx` HTML, or non-HTML `2xx` payloads.
#[must_use]
pub fn classify_stage1_http_escalation(
    status: u16,
    content_type: &str,
    headers_waf_challenge: bool,
    body: &[u8],
    extracted_text: Option<&str>,
) -> Option<Stage1EscalationReason> {
    if status == 404 || status == 410 {
        return None;
    }
    match status {
        401 => return Some(Stage1EscalationReason::Http401),
        403 => return Some(Stage1EscalationReason::Http403),
        429 => return Some(Stage1EscalationReason::Http429),
        503 => return Some(Stage1EscalationReason::Http503),
        _ => {}
    }
    if !(200..300).contains(&status) {
        if headers_waf_challenge {
            return Some(Stage1EscalationReason::WafChallenge);
        }
        let decoded = extract::decode_lossy(body, content_type).text;
        if body_has_waf_or_js_challenge(&decoded) {
            return Some(Stage1EscalationReason::WafChallenge);
        }
        return None;
    }
    if headers_waf_challenge {
        return Some(Stage1EscalationReason::WafChallenge);
    }
    let decoded = extract::decode_lossy(body, content_type).text;
    let is_html = resource::is_html_content(content_type)
        || matches!(extract::classify(content_type, &decoded), ContentKind::Html);
    if !is_html {
        return None;
    }
    let text = extracted_text.unwrap_or_default().trim();
    let char_count = text.chars().count();
    if char_count < 200 && body_has_waf_or_js_challenge(&decoded) {
        return Some(Stage1EscalationReason::WafChallenge);
    }
    if char_count == 0 {
        return Some(Stage1EscalationReason::SpaEmpty);
    }
    if char_count < 200 && body_has_spa_shell_hints(&decoded) {
        return Some(Stage1EscalationReason::SpaShort);
    }
    None
}

fn body_has_waf_or_js_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    [
        "cf-browser-verification",
        "/cdn-cgi/challenge-platform/",
        "_cf_chl_opt",
        "attention required! | cloudflare",
        "just a moment...",
        "checking your browser before accessing",
        "enable javascript and cookies to continue",
        "please enable javascript",
        "please turn on javascript",
        "ddos-guard",
        "sucuri website firewall",
        "incapsula incident",
        "_pxcaptcha",
        "cf-turnstile",
        "x-amzn-waf",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn body_has_spa_shell_hints(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    if !lower.contains("<script") {
        return false;
    }
    [
        "id=\"root\"",
        "id='root'",
        "id=\"app\"",
        "id='app'",
        "id=\"__next\"",
        "id='__next'",
        "id=\"__nuxt\"",
        "id='__nuxt'",
        "data-reactroot",
        "ng-version",
        "__next_data__",
        "__nuxt__",
        "window.__",
        "type=\"module\"",
        "type='module'",
        "<noscript",
        "<script src=",
        "bundle.js",
        "main.js",
        "app.js",
        "location.replace",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        net::{IpAddr, Ipv4Addr},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use parking_lot::Mutex;

    use super::*;

    pub(super) struct StubBackend {
        pub(super) responses: Mutex<VecDeque<HttpResponse>>,
        pub(crate) requests: AtomicUsize,
        pub(crate) requested_urls: Mutex<Vec<String>>,
    }

    impl StubBackend {
        pub(crate) fn response(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from([HttpResponse {
                    status: 200,
                    content_type: Some(content_type.into()),
                    location: None,
                    headers_waf_challenge: false,
                    body: body.into(),
                }])),
                requests: AtomicUsize::new(0),
                requested_urls: Mutex::new(Vec::new()),
            }
        }
    }

    impl Default for StubBackend {
        fn default() -> Self {
            Self::response("text/plain", "unused")
        }
    }

    impl HttpBackend for StubBackend {
        fn resolve<'a>(
            &'a self,
            _url: &'a Url,
        ) -> BackendFuture<'a, Result<Vec<IpAddr>, FetchError>> {
            Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]) })
        }

        fn get<'a>(
            &'a self,
            url: &'a Url,
            _proxy: &'a resource::FetchProxyTarget,
            _addresses: &'a [IpAddr],
        ) -> BackendFuture<'a, Result<HttpResponse, FetchError>> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            self.requested_urls.lock().push(url.as_str().to_string());
            Box::pin(async move {
                self.responses
                    .lock()
                    .pop_front()
                    .ok_or_else(|| FetchError::unavailable("stub response exhausted"))
            })
        }
    }

    #[test]
    fn reads_declared_charsets_without_a_bom() {
        for charset in ["iso-8859-1", "latin1", "latin-1"] {
            let content_type = format!("text/plain; charset={charset}");
            let raw = convert_read_bytes(b"Caf\xe9", &content_type, None, true)
                .unwrap_or_else(|error| panic!("{charset}: {error}"));
            assert_eq!(raw.text, "Café", "{charset}");
        }

        let raw = convert_read_bytes(
            b"\x80 and \x93quotes\x94",
            "text/plain; charset=windows-1252",
            None,
            true,
        )
        .expect("windows-1252 strict decode");
        assert!(raw.text.starts_with('€'));
        assert!(raw.text.contains('“'));

        let readable = convert_read_bytes(b"\x80", "text/plain; charset=cp1252", None, false)
            .expect("cp1252 alias decodes");
        assert_eq!(readable.text, "€");
    }

    #[test]
    fn converts_html_to_markdown_with_meta_charset_and_absolute_links() {
        let mut html = b"<html><head><meta charset=\"windows-1252\"><title>Caf\xe9 menu</title></head><body><nav>Nav</nav><article><h1>Caf\xe9 menu</h1>".to_vec();
        for index in 0..6 {
            html.extend_from_slice(b"<p>Caf");
            html.push(0xE9);
            html.extend_from_slice(
                format!(
                    " paragraph {index} keeps enough prose for the extractor to keep this article content.</p>"
                )
                .as_bytes(),
            );
        }
        html.extend_from_slice(b"<a href='/order'>Order</a></article></body></html>");
        let base = Url::parse("https://example.com/cafe").expect("base URL parses");

        let readable = convert_read_bytes(&html, "text/html", Some(&base), false)
            .expect("windows-1252 HTML converts");
        assert_eq!(readable.title.as_deref(), Some("Café menu"));
        assert_eq!(readable.representation, "markdown");
        assert!(readable.text.contains("Café paragraph"));
        assert!(readable.text.contains("https://example.com/order"));
        assert!(readable.limitations.is_empty());
    }

    #[test]
    fn raw_and_lossy_modes_preserve_read_semantics() {
        let html = "<html><head><title>Raw doc</title></head><body><article><p>Body</p></article></body></html>\n";
        let raw = convert_read_bytes(html.as_bytes(), "text/html; charset=utf-8", None, true)
            .expect("raw HTML strict decode");
        assert_eq!(raw.text, html);
        assert_eq!(raw.representation, "raw");
        assert_eq!(raw.title, None);

        let bytes = b"valid start then \xc3\x28 invalid tail";
        let error = convert_read_bytes(bytes, "text/plain", None, true)
            .expect_err("raw must reject invalid utf-8");
        assert_eq!(error.code(), FetchErrorCode::UnsupportedMediaType);
        let readable = convert_read_bytes(bytes, "text/plain", None, false)
            .expect("default mode degrades lossily");
        assert!(!readable.limitations.is_empty());

        for content_type in ["image/png", "image/jpeg", "application/pdf"] {
            for raw in [false, true] {
                let error = convert_read_bytes(b"pretend bytes", content_type, None, raw)
                    .expect_err("binary must be rejected");
                assert_eq!(error.code(), FetchErrorCode::UnsupportedMediaType);
            }
        }
    }
}
