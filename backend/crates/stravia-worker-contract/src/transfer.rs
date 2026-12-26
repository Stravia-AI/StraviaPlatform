use std::fmt;

use serde::{Deserialize, Serialize};

use crate::constants::{WORKER_STREAMS_PATH_PREFIX, WORKER_TRANSFERS_PATH_PREFIX};
use crate::ids::UploadReceipt;
use crate::secret::REDACTED_PLACEHOLDER;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TransferMethod {
    Get,
    Put,
}

impl TransferMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
        }
    }
}

impl fmt::Display for TransferMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferAuthMode {
    WorkerBearer,
    PresignedUrl,
}

impl TransferAuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkerBearer => "worker_bearer",
            Self::PresignedUrl => "presigned_url",
        }
    }
}

impl fmt::Display for TransferAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Short-lived, task-scoped transfer grant issued by Platform for a Worker
/// to download source objects or upload task artifacts.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferGrant {
    pub url: String,
    pub method: TransferMethod,
    pub auth_mode: TransferAuthMode,
    #[serde(default)]
    pub expires_in_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_mime_prefixes: Vec<String>,
}

impl TransferGrant {
    pub fn resolve_url(
        &self,
        platform_base_url: &str,
    ) -> Result<ResolvedWorkerUrl, UrlResolutionError> {
        resolve_transfer_url(platform_base_url, self)
    }
}

impl fmt::Debug for TransferGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferGrant")
            .field("url", &redact_url(&self.url))
            .field("method", &self.method)
            .field("auth_mode", &self.auth_mode)
            .field("expires_in_ms", &self.expires_in_ms)
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .field("expected_sha256", &self.expected_sha256)
            .field("max_bytes", &self.max_bytes)
            .field("allowed_mime_prefixes", &self.allowed_mime_prefixes)
            .finish()
    }
}

impl fmt::Display for TransferGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} ({})",
            self.method,
            redact_url(&self.url),
            self.auth_mode
        )
    }
}

/// Response returned by Platform after validating and committing a Worker transfer upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferUploadResponse {
    pub upload_receipt: UploadReceipt,
    pub artifact_sha256: String,
    pub size_bytes: u64,
    pub mime_type: String,
}

/// Resolved Worker endpoint URL carrying an explicit flag indicating whether
/// `Authorization: Bearer <worker_credential>` must be attached.
///
/// The raw URL is kept private so `Debug` and `Display` always redact tokens,
/// query strings, and userinfo.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedWorkerUrl {
    url: String,
    attach_worker_bearer: bool,
}

impl ResolvedWorkerUrl {
    pub fn expose_url(&self) -> &str {
        &self.url
    }

    pub fn attach_worker_bearer(&self) -> bool {
        self.attach_worker_bearer
    }

    pub fn redacted(&self) -> String {
        redact_url(&self.url)
    }
}

/// Zero-allocation `Debug` adapter that redacts every URL in a slice via [`redact_url`].
pub(crate) struct RedactedUrlListDebug<'a>(pub(crate) &'a [String]);

impl fmt::Debug for RedactedUrlListDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        for url in self.0 {
            list.entry(&redact_url(url));
        }
        list.finish()
    }
}

impl fmt::Debug for ResolvedWorkerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedWorkerUrl")
            .field("url", &self.redacted())
            .field("attach_worker_bearer", &self.attach_worker_bearer)
            .finish()
    }
}

impl fmt::Display for ResolvedWorkerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlResolutionError {
    #[error("platform base URL must not be empty")]
    EmptyBaseUrl,
    #[error("invalid platform base URL: {0}")]
    InvalidBaseUrl(String),
    #[error("target URL or path must not be empty")]
    EmptyTargetUrl,
    #[error("invalid relative path: {0}")]
    InvalidRelativePath(String),
    #[error("unsupported URL scheme: {0}")]
    UnsupportedScheme(String),
    #[error("presigned transfer grant URL must be an absolute http:// or https:// URL")]
    PresignedUrlMustBeAbsolute,
    #[error("worker_bearer grant URL must be a relative path starting with '/'")]
    BearerGrantMustBeRelative,
}

#[derive(Clone, Copy)]
enum TargetTransport {
    Http,
    WebSocket,
}

fn contains_ascii_control_or_whitespace(input: &str) -> bool {
    input.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn validate_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }

    let hostport = match authority.rfind('@') {
        Some(at_idx) => &authority[at_idx + 1..],
        None => authority,
    };
    if hostport.is_empty() {
        return false;
    }

    if let Some(after_open) = hostport.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return false;
        };
        let ipv6_host = &after_open[..close_idx];
        if ipv6_host.is_empty() {
            return false;
        }
        let rest = &after_open[close_idx + 1..];
        if rest.is_empty() {
            return true;
        }
        let Some(port) = rest.strip_prefix(':') else {
            return false;
        };
        !port.is_empty() && port.parse::<u16>().is_ok()
    } else {
        let (host, port) = match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        };
        if host.is_empty() || host.contains('[') || host.contains(']') {
            return false;
        }
        match port {
            Some(p) => !p.is_empty() && p.parse::<u16>().is_ok(),
            None => true,
        }
    }
}

fn is_dot_dot_segment(segment: &str) -> bool {
    let mut bytes = segment.as_bytes();
    let mut dot_count = 0u8;
    while !bytes.is_empty() {
        if bytes[0] == b'.' {
            bytes = &bytes[1..];
        } else if bytes.len() >= 3
            && bytes[0] == b'%'
            && bytes[1] == b'2'
            && matches!(bytes[2], b'e' | b'E')
        {
            bytes = &bytes[3..];
        } else {
            return false;
        }
        dot_count += 1;
        if dot_count > 2 {
            return false;
        }
    }
    dot_count == 2
}

fn validate_relative_path(path: &str) -> Result<(), UrlResolutionError> {
    if path.trim().is_empty() {
        return Err(UrlResolutionError::EmptyTargetUrl);
    }
    if !path.starts_with('/') {
        return Err(UrlResolutionError::InvalidRelativePath(
            "relative path must start with '/'".to_owned(),
        ));
    }
    if path.starts_with("//") {
        return Err(UrlResolutionError::InvalidRelativePath(
            "relative path must not start with '//'".to_owned(),
        ));
    }
    if contains_ascii_control_or_whitespace(path) || path.contains('\\') {
        return Err(UrlResolutionError::InvalidRelativePath(redact_url(path)));
    }

    let path_without_fragment = path.split_once('#').map_or(path, |(head, _)| head);
    let path_only = path_without_fragment
        .split_once('?')
        .map_or(path_without_fragment, |(head, _)| head);
    if path_only.contains("//") {
        return Err(UrlResolutionError::InvalidRelativePath(redact_url(path)));
    }
    for segment in path_only.split('/') {
        if is_dot_dot_segment(segment) {
            return Err(UrlResolutionError::InvalidRelativePath(redact_url(path)));
        }
    }

    Ok(())
}

fn parse_platform_base_url(
    base_url: &str,
    transport: TargetTransport,
) -> Result<(&'static str, &str, &str), UrlResolutionError> {
    if base_url.trim().is_empty() {
        return Err(UrlResolutionError::EmptyBaseUrl);
    }
    if contains_ascii_control_or_whitespace(base_url) || base_url.contains('\\') {
        return Err(UrlResolutionError::InvalidBaseUrl(redact_url(base_url)));
    }

    let Some(scheme_end) = base_url.find("://") else {
        return Err(UrlResolutionError::InvalidBaseUrl(redact_url(base_url)));
    };
    let raw_scheme = &base_url[..scheme_end];
    if !is_valid_scheme(raw_scheme) {
        return Err(UrlResolutionError::InvalidBaseUrl(redact_url(base_url)));
    }

    let normalized_scheme = if raw_scheme.eq_ignore_ascii_case("http")
        || raw_scheme.eq_ignore_ascii_case("ws")
    {
        match transport {
            TargetTransport::Http => "http",
            TargetTransport::WebSocket => "ws",
        }
    } else if raw_scheme.eq_ignore_ascii_case("https") || raw_scheme.eq_ignore_ascii_case("wss") {
        match transport {
            TargetTransport::Http => "https",
            TargetTransport::WebSocket => "wss",
        }
    } else {
        return Err(UrlResolutionError::UnsupportedScheme(
            raw_scheme.to_ascii_lowercase(),
        ));
    };

    let rest = &base_url[scheme_end + 3..];
    if rest.contains('?') || rest.contains('#') {
        return Err(UrlResolutionError::InvalidBaseUrl(redact_url(base_url)));
    }

    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !validate_authority(authority) {
        return Err(UrlResolutionError::InvalidBaseUrl(redact_url(base_url)));
    }

    Ok((
        normalized_scheme,
        authority,
        base_path.trim_end_matches('/'),
    ))
}

fn join_base_and_relative(
    platform_base_url: &str,
    relative_path: &str,
    transport: TargetTransport,
) -> Result<ResolvedWorkerUrl, UrlResolutionError> {
    let (scheme, authority, trimmed_base_path) =
        parse_platform_base_url(platform_base_url, transport)?;
    let mut url = String::with_capacity(
        scheme.len() + 3 + authority.len() + trimmed_base_path.len() + relative_path.len(),
    );
    url.push_str(scheme);
    url.push_str("://");
    url.push_str(authority);
    url.push_str(trimmed_base_path);
    url.push_str(relative_path);

    Ok(ResolvedWorkerUrl {
        url,
        attach_worker_bearer: true,
    })
}

/// Resolves a [`TransferGrant`] target URL against `platform_base_url`.
///
/// - [`TransferAuthMode::PresignedUrl`]: requires an absolute `http://` or `https://`
///   URL, returns it verbatim, and sets `attach_worker_bearer = false`.
/// - [`TransferAuthMode::WorkerBearer`]: requires a safe relative path starting with
///   `'/'` (rejecting schemes, `'//'`, and `'..'` segments), normalizes `ws://`/`wss://`
///   base URLs to `http://`/`https://`, and sets `attach_worker_bearer = true`.
pub fn resolve_transfer_url(
    platform_base_url: &str,
    grant: &TransferGrant,
) -> Result<ResolvedWorkerUrl, UrlResolutionError> {
    if grant.url.trim().is_empty() {
        return Err(UrlResolutionError::EmptyTargetUrl);
    }

    match grant.auth_mode {
        TransferAuthMode::PresignedUrl => {
            if contains_ascii_control_or_whitespace(&grant.url) || grant.url.contains('\\') {
                return Err(UrlResolutionError::PresignedUrlMustBeAbsolute);
            }
            let Some(scheme_end) = find_scheme_separator(&grant.url) else {
                return Err(UrlResolutionError::PresignedUrlMustBeAbsolute);
            };
            let scheme = &grant.url[..scheme_end];
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err(UrlResolutionError::UnsupportedScheme(
                    scheme.to_ascii_lowercase(),
                ));
            }
            let after_scheme = &grant.url[scheme_end + 3..];
            let authority_end = after_scheme
                .find(['/', '?', '#'])
                .unwrap_or(after_scheme.len());
            if !validate_authority(&after_scheme[..authority_end]) {
                return Err(UrlResolutionError::PresignedUrlMustBeAbsolute);
            }
            Ok(ResolvedWorkerUrl {
                url: grant.url.clone(),
                attach_worker_bearer: false,
            })
        }
        TransferAuthMode::WorkerBearer => {
            if find_scheme_separator(&grant.url).is_some() {
                return Err(UrlResolutionError::BearerGrantMustBeRelative);
            }
            validate_relative_path(&grant.url)?;
            join_base_and_relative(platform_base_url, &grant.url, TargetTransport::Http)
        }
    }
}

/// Resolves a relative on-demand stream path (e.g. `"/worker/v1/streams/{token}"`)
/// against `platform_base_url`, normalizing `http://`→`ws://` and `https://`→`wss://`
/// and setting `attach_worker_bearer = true`.
pub fn resolve_stream_url(
    platform_base_url: &str,
    stream_path: &str,
) -> Result<ResolvedWorkerUrl, UrlResolutionError> {
    validate_relative_path(stream_path)?;
    join_base_and_relative(platform_base_url, stream_path, TargetTransport::WebSocket)
}

fn is_valid_scheme(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && rest
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn find_scheme_separator(input: &str) -> Option<usize> {
    let pos = input.find("://")?;
    is_valid_scheme(&input[..pos]).then_some(pos)
}

fn push_redacted_authority(authority: &str, out: &mut String) {
    if let Some(at_idx) = authority.rfind('@') {
        out.push_str(REDACTED_PLACEHOLDER);
        out.push_str(&authority[at_idx..]);
    } else {
        out.push_str(authority);
    }
}

fn push_redacted_worker_path(path: &str, out: &mut String) {
    const PREFIXES: [&str; 2] = [WORKER_TRANSFERS_PATH_PREFIX, WORKER_STREAMS_PATH_PREFIX];
    let mut cursor = 0;

    while cursor < path.len() {
        let rest = &path[cursor..];
        // 每个斜杠只检查一次，避免为缺席的另一种前缀反复搜索整个剩余路径。
        let next_match = rest.match_indices('/').find_map(|(offset, _)| {
            PREFIXES
                .into_iter()
                .find(|&prefix| rest[offset..].starts_with(prefix))
                .map(|prefix| (offset, prefix))
        });

        let Some((offset, prefix)) = next_match else {
            out.push_str(rest);
            break;
        };

        let token_start = cursor + offset + prefix.len();
        out.push_str(&path[cursor..token_start]);

        let after_prefix = &path[token_start..];
        let extra_slashes = after_prefix.bytes().take_while(|&b| b == b'/').count();
        if extra_slashes > 0 {
            out.push_str(&after_prefix[..extra_slashes]);
        }

        let token_pos = token_start + extra_slashes;
        let after_slashes = &path[token_pos..];
        let token_len = after_slashes.find('/').unwrap_or(after_slashes.len());
        if token_len > 0 {
            out.push_str(REDACTED_PLACEHOLDER);
            cursor = token_pos + token_len;
        } else {
            cursor = token_pos;
        }
    }
}

/// Redacts sensitive parts of a URL or path before logging or formatting:
/// 1. Strips `#fragment` and replaces any `?query` with `?[REDACTED]`.
/// 2. Masks `userinfo@` in the authority with `[REDACTED]@`.
/// 3. Masks the token path segment immediately following `/worker/v1/transfers/`
///    or `/worker/v1/streams/` with `[REDACTED]`.
pub fn redact_url(raw: &str) -> String {
    let without_fragment = raw.split_once('#').map_or(raw, |(head, _)| head);
    let (base, has_query) = match without_fragment.split_once('?') {
        Some((head, _)) => (head, true),
        None => (without_fragment, false),
    };

    let mut out = String::with_capacity(
        base.len()
            + if has_query {
                1 + REDACTED_PLACEHOLDER.len()
            } else {
                0
            },
    );

    let path = if let Some(scheme_end) = find_scheme_separator(base) {
        let authority_start = scheme_end + 3;
        let after_scheme = &base[authority_start..];
        let authority_len = after_scheme.find('/').unwrap_or(after_scheme.len());
        out.push_str(&base[..authority_start]);
        push_redacted_authority(&after_scheme[..authority_len], &mut out);
        &after_scheme[authority_len..]
    } else if let Some(after_slashes) = base.strip_prefix("//") {
        let authority_len = after_slashes.find('/').unwrap_or(after_slashes.len());
        out.push_str("//");
        push_redacted_authority(&after_slashes[..authority_len], &mut out);
        &after_slashes[authority_len..]
    } else {
        base
    };

    push_redacted_worker_path(path, &mut out);

    if has_query {
        out.push('?');
        out.push_str(REDACTED_PLACEHOLDER);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_url_masks_tokens_queries_fragments_and_userinfo() {
        assert_eq!(
            redact_url("/worker/v1/transfers/tr_secret_tok_123"),
            "/worker/v1/transfers/[REDACTED]"
        );
        assert_eq!(
            redact_url("/worker/v1/streams/st_secret_tok_456"),
            "/worker/v1/streams/[REDACTED]"
        );
        assert_eq!(
            redact_url(
                "https://platform.example.com/sub/worker/v1/transfers/tok_abc/extra?sig=1#top"
            ),
            "https://platform.example.com/sub/worker/v1/transfers/[REDACTED]/extra?[REDACTED]"
        );
        assert_eq!(
            redact_url(
                "https://s3.us-east-1.amazonaws.com/bucket/key@v1?X-Amz-Signature=deadbeef#frag"
            ),
            "https://s3.us-east-1.amazonaws.com/bucket/key@v1?[REDACTED]"
        );
        assert_eq!(
            redact_url(
                "https://alice:s3cr3t@platform.example.com:8443/worker/v1/streams/st_xyz?foo=bar"
            ),
            "https://[REDACTED]@platform.example.com:8443/worker/v1/streams/[REDACTED]?[REDACTED]"
        );
        assert_eq!(
            redact_url("https://platform.example.com/plain/path#onlyfrag"),
            "https://platform.example.com/plain/path"
        );
        assert_eq!(redact_url("/worker/v1/transfers/"), "/worker/v1/transfers/");
        assert_eq!(
            redact_url("//user:pw@host.example.com/worker/v1/transfers/tok_999?a=1"),
            "//[REDACTED]@host.example.com/worker/v1/transfers/[REDACTED]?[REDACTED]"
        );
    }

    #[test]
    fn redact_url_masks_repeated_single_prefix_and_trailing_other_kind() {
        for (prefix, last) in [
            (WORKER_TRANSFERS_PATH_PREFIX, WORKER_STREAMS_PATH_PREFIX),
            (WORKER_STREAMS_PATH_PREFIX, WORKER_TRANSFERS_PATH_PREFIX),
        ] {
            let mut path = format!("{prefix}private").repeat(20_000);
            path.push_str(last);
            path.push_str("/private/end");
            assert_eq!(
                redact_url(&path),
                path.replace("private", REDACTED_PLACEHOLDER)
            );
        }
    }
    #[test]
    fn transfer_grant_json_roundtrip_and_forward_compat() {
        let grant = TransferGrant {
            url: "/worker/v1/transfers/tr_tok_001".to_owned(),
            method: TransferMethod::Put,
            auth_mode: TransferAuthMode::WorkerBearer,
            expires_in_ms: 900_000,
            expires_at_unix_ms: Some(1_764_547_200_000),
            expected_sha256: Some("abc123".to_owned()),
            max_bytes: Some(26_214_400),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
        };

        let json = serde_json::to_string(&grant).unwrap();
        assert!(json.contains(r#""method":"PUT""#));
        assert!(json.contains(r#""auth_mode":"worker_bearer""#));
        let roundtrip: TransferGrant = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, grant);

        // Minimal payload with optional fields omitted + unknown forward-compat field.
        let minimal: TransferGrant = serde_json::from_str(
            r#"{
                "url": "https://s3.example.com/obj?X-Amz-Signature=sig123",
                "method": "GET",
                "auth_mode": "presigned_url",
                "future_hint": true
            }"#,
        )
        .unwrap();
        assert_eq!(minimal.method, TransferMethod::Get);
        assert_eq!(minimal.auth_mode, TransferAuthMode::PresignedUrl);
        assert_eq!(minimal.expires_in_ms, 0);
        assert!(minimal.allowed_mime_prefixes.is_empty());
    }

    #[test]
    fn transfer_upload_response_json_roundtrip_and_forward_compat() {
        let resp = TransferUploadResponse {
            upload_receipt: UploadReceipt::new("01960000-0000-7000-8000-000000000042"),
            artifact_sha256: "e3b0c44298fc1c149afbf4c8996fb924".to_owned(),
            size_bytes: 12_345,
            mime_type: "audio/mpeg".to_owned(),
        };

        let json = serde_json::to_string(&resp).unwrap();
        let parsed: TransferUploadResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, resp);

        let forward: TransferUploadResponse = serde_json::from_str(
            r#"{
                "upload_receipt": "01960000-0000-7000-8000-000000000042",
                "artifact_sha256": "deadbeef",
                "size_bytes": 99,
                "mime_type": "audio/wav",
                "duration_ms": 1234
            }"#,
        )
        .unwrap();
        assert_eq!(forward.size_bytes, 99);
    }

    #[test]
    fn resolve_transfer_url_worker_bearer_normalizes_schemes_and_slashes() {
        let grant = TransferGrant {
            url: "/worker/v1/transfers/tr_tok_secret_777".to_owned(),
            method: TransferMethod::Get,
            auth_mode: TransferAuthMode::WorkerBearer,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: None,
            max_bytes: None,
            allowed_mime_prefixes: Vec::new(),
        };

        let cases = [
            (
                "https://platform.example.com",
                "https://platform.example.com/worker/v1/transfers/tr_tok_secret_777",
            ),
            (
                "https://platform.example.com/",
                "https://platform.example.com/worker/v1/transfers/tr_tok_secret_777",
            ),
            (
                "http://127.0.0.1:8080///",
                "http://127.0.0.1:8080/worker/v1/transfers/tr_tok_secret_777",
            ),
            (
                "wss://platform.example.com:8443/subpath/",
                "https://platform.example.com:8443/subpath/worker/v1/transfers/tr_tok_secret_777",
            ),
            (
                "ws://127.0.0.1:9000/api",
                "http://127.0.0.1:9000/api/worker/v1/transfers/tr_tok_secret_777",
            ),
            (
                "HTTPS://[::1]:8443/",
                "https://[::1]:8443/worker/v1/transfers/tr_tok_secret_777",
            ),
        ];

        for (base, expected) in cases {
            let resolved = grant.resolve_url(base).unwrap();
            assert_eq!(resolved.expose_url(), expected);
            assert!(resolved.attach_worker_bearer());
        }
    }

    #[test]
    fn resolve_transfer_url_presigned_preserves_verbatim_without_bearer() {
        let presigned = "https://bucket.s3.us-east-1.amazonaws.com/artifacts/a.wav?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=secret_sig_987";
        let grant = TransferGrant {
            url: presigned.to_owned(),
            method: TransferMethod::Get,
            auth_mode: TransferAuthMode::PresignedUrl,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: None,
            max_bytes: None,
            allowed_mime_prefixes: Vec::new(),
        };

        let resolved = grant.resolve_url("https://platform.example.com").unwrap();
        assert_eq!(resolved.expose_url(), presigned);
        assert!(!resolved.attach_worker_bearer());

        // Presigned URL with http:// also accepted.
        let mut http_grant = grant;
        http_grant.url = "http://minio.local:9000/bucket/obj?X-Amz-Signature=sig".to_owned();
        let resolved_http =
            resolve_transfer_url("https://platform.example.com", &http_grant).unwrap();
        assert_eq!(resolved_http.expose_url(), http_grant.url);
        assert!(!resolved_http.attach_worker_bearer());
    }

    #[test]
    fn resolve_stream_url_normalizes_http_to_ws_and_attaches_bearer() {
        let path = "/worker/v1/streams/st_tok_secret_555";
        let cases = [
            (
                "http://127.0.0.1:8080",
                "ws://127.0.0.1:8080/worker/v1/streams/st_tok_secret_555",
            ),
            (
                "https://platform.example.com/",
                "wss://platform.example.com/worker/v1/streams/st_tok_secret_555",
            ),
            (
                "ws://127.0.0.1:8080/sub/",
                "ws://127.0.0.1:8080/sub/worker/v1/streams/st_tok_secret_555",
            ),
            (
                "wss://platform.example.com:9443/sub",
                "wss://platform.example.com:9443/sub/worker/v1/streams/st_tok_secret_555",
            ),
        ];

        for (base, expected) in cases {
            let resolved = resolve_stream_url(base, path).unwrap();
            assert_eq!(resolved.expose_url(), expected);
            assert!(resolved.attach_worker_bearer());
        }
    }

    #[test]
    fn url_resolution_rejects_invalid_and_unsafe_inputs() {
        let make_grant = |url: &str, auth_mode: TransferAuthMode| TransferGrant {
            url: url.to_owned(),
            method: TransferMethod::Get,
            auth_mode,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: None,
            max_bytes: None,
            allowed_mime_prefixes: Vec::new(),
        };

        // Empty base URL
        let valid_bearer = make_grant("/worker/v1/transfers/tok1", TransferAuthMode::WorkerBearer);
        assert_eq!(
            resolve_transfer_url("", &valid_bearer),
            Err(UrlResolutionError::EmptyBaseUrl)
        );
        assert_eq!(
            resolve_stream_url("   ", "/worker/v1/streams/tok1"),
            Err(UrlResolutionError::EmptyBaseUrl)
        );

        // Invalid base URLs
        assert!(matches!(
            resolve_transfer_url("platform.example.com", &valid_bearer),
            Err(UrlResolutionError::InvalidBaseUrl(_))
        ));
        assert!(matches!(
            resolve_transfer_url("https://", &valid_bearer),
            Err(UrlResolutionError::InvalidBaseUrl(_))
        ));
        assert!(matches!(
            resolve_transfer_url("https://platform.example.com?q=1", &valid_bearer),
            Err(UrlResolutionError::InvalidBaseUrl(_))
        ));
        assert!(matches!(
            resolve_transfer_url("https://platform.example.com#frag", &valid_bearer),
            Err(UrlResolutionError::InvalidBaseUrl(_))
        ));
        assert_eq!(
            resolve_transfer_url("ftp://platform.example.com", &valid_bearer),
            Err(UrlResolutionError::UnsupportedScheme("ftp".to_owned()))
        );

        // Empty target URL
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant("", TransferAuthMode::WorkerBearer)
            ),
            Err(UrlResolutionError::EmptyTargetUrl)
        );
        assert_eq!(
            resolve_stream_url("https://platform.example.com", "  "),
            Err(UrlResolutionError::EmptyTargetUrl)
        );

        // Bearer grant MUST be relative (reject absolute URLs)
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant(
                    "https://evil.example.com/worker/v1/transfers/tok1",
                    TransferAuthMode::WorkerBearer
                )
            ),
            Err(UrlResolutionError::BearerGrantMustBeRelative)
        );

        // Presigned grant MUST be absolute http/https (reject relative & non-http schemes)
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant("/worker/v1/transfers/tok1", TransferAuthMode::PresignedUrl)
            ),
            Err(UrlResolutionError::PresignedUrlMustBeAbsolute)
        );
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant("//s3.example.com/obj", TransferAuthMode::PresignedUrl)
            ),
            Err(UrlResolutionError::PresignedUrlMustBeAbsolute)
        );
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant("ftp://s3.example.com/obj", TransferAuthMode::PresignedUrl)
            ),
            Err(UrlResolutionError::UnsupportedScheme("ftp".to_owned()))
        );
        assert_eq!(
            resolve_transfer_url(
                "https://platform.example.com",
                &make_grant("wss://s3.example.com/obj", TransferAuthMode::PresignedUrl)
            ),
            Err(UrlResolutionError::UnsupportedScheme("wss".to_owned()))
        );

        // Reject protocol-relative `//`, missing leading `/`, `..` traversal, percent-encoded `..`, backslash
        for bad_path in [
            "//evil.example.com/worker/v1/transfers/tok1",
            "worker/v1/transfers/tok1",
            "/worker/v1/transfers/../admin",
            "/worker/v1/transfers/..",
            "/../etc/passwd",
            "/worker/v1/%2e%2e/admin",
            "/worker/v1/.%2E/admin",
            "/worker/v1/transfers\\evil",
            "/worker/v1/transfers/tok\r\nX-Inject: 1",
        ] {
            let err = resolve_transfer_url(
                "https://platform.example.com",
                &make_grant(bad_path, TransferAuthMode::WorkerBearer),
            )
            .unwrap_err();
            assert!(
                matches!(err, UrlResolutionError::InvalidRelativePath(_)),
                "expected InvalidRelativePath for {bad_path:?}, got {err:?}"
            );

            let stream_err =
                resolve_stream_url("https://platform.example.com", bad_path).unwrap_err();
            assert!(
                matches!(stream_err, UrlResolutionError::InvalidRelativePath(_)),
                "expected InvalidRelativePath for stream {bad_path:?}, got {stream_err:?}"
            );
        }

        // Absolute URL rejected for stream path
        assert!(matches!(
            resolve_stream_url(
                "https://platform.example.com",
                "wss://evil.example.com/worker/v1/streams/tok1"
            ),
            Err(UrlResolutionError::InvalidRelativePath(_))
        ));

        // Benign double-dots inside a token segment must still be allowed.
        let dotted = resolve_transfer_url(
            "https://platform.example.com",
            &make_grant(
                "/worker/v1/transfers/tok..v1",
                TransferAuthMode::WorkerBearer,
            ),
        )
        .unwrap();
        assert_eq!(
            dotted.expose_url(),
            "https://platform.example.com/worker/v1/transfers/tok..v1"
        );
    }

    #[test]
    fn debug_and_display_never_leak_tokens_queries_or_userinfo() {
        let transfer_token = "tr_ultra_secret_token_999";
        let bearer_grant = TransferGrant {
            url: format!("/worker/v1/transfers/{transfer_token}"),
            method: TransferMethod::Put,
            auth_mode: TransferAuthMode::WorkerBearer,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: None,
            max_bytes: Some(1024),
            allowed_mime_prefixes: vec!["audio/".to_owned()],
        };

        let dbg_bearer = format!("{bearer_grant:?}");
        let disp_bearer = format!("{bearer_grant}");
        assert!(!dbg_bearer.contains(transfer_token));
        assert!(!disp_bearer.contains(transfer_token));
        assert!(dbg_bearer.contains("/worker/v1/transfers/[REDACTED]"));
        assert!(disp_bearer.contains("/worker/v1/transfers/[REDACTED]"));

        let resolved_bearer = bearer_grant
            .resolve_url("https://ops:superpw@platform.example.com")
            .unwrap();
        let dbg_resolved = format!("{resolved_bearer:?}");
        let disp_resolved = format!("{resolved_bearer}");
        for rendered in [&dbg_resolved, &disp_resolved] {
            assert!(!rendered.contains(transfer_token));
            assert!(!rendered.contains("superpw"));
            assert!(!rendered.contains("ops:"));
            assert!(rendered.contains(
                "https://[REDACTED]@platform.example.com/worker/v1/transfers/[REDACTED]"
            ));
        }

        let sig = "aws_sig_top_secret_abcdef";
        let presigned_grant = TransferGrant {
            url: format!(
                "https://s3.example.com/bucket/clip.mp3?X-Amz-Signature={sig}&X-Amz-Credential=AKIASECRET"
            ),
            method: TransferMethod::Get,
            auth_mode: TransferAuthMode::PresignedUrl,
            expires_in_ms: 900_000,
            expires_at_unix_ms: None,
            expected_sha256: None,
            max_bytes: None,
            allowed_mime_prefixes: Vec::new(),
        };

        for rendered in [format!("{presigned_grant:?}"), format!("{presigned_grant}")] {
            assert!(!rendered.contains(sig));
            assert!(!rendered.contains("AKIASECRET"));
            assert!(rendered.contains("https://s3.example.com/bucket/clip.mp3?[REDACTED]"));
        }

        let resolved_presigned = presigned_grant
            .resolve_url("https://platform.example.com")
            .unwrap();
        for rendered in [
            format!("{resolved_presigned:?}"),
            format!("{resolved_presigned}"),
            resolved_presigned.redacted(),
        ] {
            assert!(!rendered.contains(sig));
            assert!(!rendered.contains("AKIASECRET"));
            assert!(rendered.contains("https://s3.example.com/bucket/clip.mp3?[REDACTED]"));
        }

        // Error messages for invalid paths also must not leak embedded transfer tokens.
        let bad_secret_path = format!("/worker/v1/transfers/{transfer_token}/../admin");
        let err = resolve_transfer_url(
            "https://platform.example.com",
            &TransferGrant {
                url: bad_secret_path,
                method: TransferMethod::Get,
                auth_mode: TransferAuthMode::WorkerBearer,
                expires_in_ms: 900_000,
                expires_at_unix_ms: None,
                expected_sha256: None,
                max_bytes: None,
                allowed_mime_prefixes: Vec::new(),
            },
        )
        .unwrap_err();
        assert!(!format!("{err}").contains(transfer_token));
        assert!(!format!("{err:?}").contains(transfer_token));
    }

    #[test]
    fn duplicate_slashes_are_redacted_and_rejected_by_resolution() {
        let transfer_token = "secret-token-dup-1";
        let stream_token = "secret-token-dup-2";

        let transfer_dup = format!("/worker/v1/transfers//{transfer_token}");
        let transfer_triple = format!("/worker/v1/transfers///{transfer_token}/extra?sig=abc");
        let stream_dup = format!("/worker/v1/streams//{stream_token}");
        let stream_triple =
            format!("https://platform.example.com/worker/v1/streams///{stream_token}?a=1");

        for (raw, secret) in [
            (&transfer_dup, transfer_token),
            (&transfer_triple, transfer_token),
            (&stream_dup, stream_token),
            (&stream_triple, stream_token),
        ] {
            let redacted = redact_url(raw);
            assert!(
                !redacted.contains(secret),
                "redact_url leaked token for {raw:?}: {redacted}"
            );
            assert!(
                redacted.contains(REDACTED_PLACEHOLDER),
                "redact_url missing placeholder for {raw:?}: {redacted}"
            );
        }

        assert_eq!(
            redact_url("/worker/v1/transfers//"),
            "/worker/v1/transfers//"
        );
        assert_eq!(
            redact_url(&transfer_dup),
            "/worker/v1/transfers//[REDACTED]"
        );
        assert_eq!(
            redact_url(&stream_triple),
            "https://platform.example.com/worker/v1/streams///[REDACTED]?[REDACTED]"
        );

        for bad_transfer in [
            format!("/worker/v1/transfers//{transfer_token}"),
            format!("/worker/v1/transfers///{transfer_token}"),
            "/worker/v1/transfers//".to_owned(),
            "/a//b".to_owned(),
        ] {
            let err = resolve_transfer_url(
                "https://platform.example.com",
                &TransferGrant {
                    url: bad_transfer.clone(),
                    method: TransferMethod::Get,
                    auth_mode: TransferAuthMode::WorkerBearer,
                    expires_in_ms: 900_000,
                    expires_at_unix_ms: None,
                    expected_sha256: None,
                    max_bytes: None,
                    allowed_mime_prefixes: Vec::new(),
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, UrlResolutionError::InvalidRelativePath(_)),
                "expected InvalidRelativePath for {bad_transfer:?}, got {err:?}"
            );
            assert!(!format!("{err}").contains(transfer_token));
            assert!(!format!("{err:?}").contains(transfer_token));
        }

        for bad_stream in [
            format!("/worker/v1/streams//{stream_token}"),
            format!("/worker/v1/streams///{stream_token}"),
        ] {
            let err = resolve_stream_url("https://platform.example.com", &bad_stream).unwrap_err();
            assert!(
                matches!(err, UrlResolutionError::InvalidRelativePath(_)),
                "expected InvalidRelativePath for stream {bad_stream:?}, got {err:?}"
            );
            assert!(!format!("{err}").contains(stream_token));
            assert!(!format!("{err:?}").contains(stream_token));
        }
    }
}
