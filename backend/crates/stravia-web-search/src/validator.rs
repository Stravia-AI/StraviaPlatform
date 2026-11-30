use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use serde_json::Value;

use super::{SearchReport, SearchTurnId, WebSearchError};

const MAX_ANSWER_BYTES: usize = 64 * 1024;
pub const MAX_SEARCH_REPORT_SOURCES: usize = 20;
const MAX_LIMITATIONS: usize = 20;
const MAX_LIMITATION_BYTES: usize = 2 * 1024;
pub const MAX_SEARCH_SOURCE_URL_BYTES: usize = 8 * 1024;
const MAX_SOURCE_TITLE_BYTES: usize = 2 * 1024;
const MAX_REPORT_BYTES: usize = 256 * 1024;

pub fn search_report_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "description": "A sourced Search Report whose encoded JSON must not exceed 256 KiB.",
        "properties": {
            "answer": {
                "type": "string",
                "minLength": 1,
                "description": "Markdown answer whose UTF-8 encoding must not exceed 64 KiB."
            },
            "sources": {
                "type": "array",
                "minItems": 1,
                "maxItems": 20,
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 128,
                            "description": "Current Turn path plus /sources/ and a canonical decimal ordinal; cite the complete path in square brackets."
                        },
                        "url": {
                            "type": "string",
                            "description": "Normalized public HTTP(S) URL of at most 8 KiB."
                        },
                        "title": {
                            "type": "string",
                            "description": "Optional source title of at most 2 KiB in UTF-8."
                        }
                    },
                    "required": ["path", "url"],
                    "additionalProperties": false
                }
            },
            "limitations": {
                "type": "array",
                "maxItems": 20,
                "items": {
                    "type": "string",
                    "description": "Limitation whose UTF-8 encoding must not exceed 2 KiB."
                }
            }
        },
        "required": ["answer", "sources", "limitations"],
        "additionalProperties": false
    })
}

#[derive(Debug, Clone, Default)]
pub struct SearchReportValidator;

impl SearchReportValidator {
    /// 校验报告结构、来源地址及域名策略。
    pub async fn validate(
        &self,
        turn_id: &SearchTurnId,
        mut report: SearchReport,
        allowed_domains: &[String],
    ) -> Result<SearchReport, WebSearchError> {
        let answer_bytes = report.answer.len();
        if !(1..=MAX_ANSWER_BYTES).contains(&answer_bytes) {
            return Err(WebSearchError::new(
                "invalid_report",
                "Search Report answer must contain between 1 byte and 64 KiB",
            ));
        }
        if !(1..=MAX_SEARCH_REPORT_SOURCES).contains(&report.sources.len()) {
            return Err(WebSearchError::new(
                "invalid_report",
                "Search Report must contain between 1 and 20 sources",
            ));
        }
        if report.limitations.len() > MAX_LIMITATIONS
            || report
                .limitations
                .iter()
                .any(|item| item.len() > MAX_LIMITATION_BYTES)
        {
            return Err(WebSearchError::new(
                "invalid_report",
                "Search Report limitations exceed the configured bounds",
            ));
        }
        let expected_prefix = format!("{}/sources/", turn_id.reference());
        let mut sources = HashMap::with_capacity(report.sources.len());
        for source in &mut report.sources {
            let ordinal = source
                .path
                .strip_prefix(&expected_prefix)
                .unwrap_or_default();
            if ordinal.is_empty()
                || ordinal.as_bytes()[0] == b'0'
                || !ordinal.bytes().all(|byte| byte.is_ascii_digit())
                || ordinal.parse::<u32>().is_err()
            {
                return Err(WebSearchError::new(
                    "invalid_marker",
                    "Search Source path is not scoped to the current Turn",
                ));
            }
            if source.url.len() > MAX_SEARCH_SOURCE_URL_BYTES
                || source
                    .title
                    .as_ref()
                    .is_some_and(|title| title.len() > MAX_SOURCE_TITLE_BYTES)
            {
                return Err(WebSearchError::new(
                    "invalid_report",
                    "Search Source URL or title exceeds the configured bounds",
                ));
            }
            let normalized = normalize_public_url(&source.url)?;
            validate_public_dns(&normalized).await?;
            if !stravia_web_access_contract::url_matches_allowed_domains(
                &normalized,
                allowed_domains,
            ) {
                return Err(WebSearchError::new(
                    "source_outside_allowed_domains",
                    "Search Source is outside the allowed domains",
                ));
            }
            source.url = normalized;
            if sources
                .insert(source.path.clone(), source.url.clone())
                .is_some()
            {
                return Err(WebSearchError::new(
                    "invalid_marker",
                    "Search Source paths must be unique",
                ));
            }
        }

        if serde_json::to_vec(&report)
            .map_err(|_| WebSearchError::new("invalid_report", "Search Report is invalid"))?
            .len()
            > MAX_REPORT_BYTES
        {
            return Err(WebSearchError::new(
                "invalid_report",
                "Search Report exceeds the 256 KiB encoded size limit",
            ));
        }

        let markers = answer_markers(&report.answer)?;
        if markers.is_empty() {
            return Err(WebSearchError::new(
                "invalid_marker",
                "Search Report answer must cite at least one source",
            ));
        }
        let mut cited = HashSet::new();
        for marker in markers {
            if !marker.starts_with(&expected_prefix) || !sources.contains_key(marker) {
                return Err(WebSearchError::new(
                    "invalid_marker",
                    "Search Report contains a dangling or foreign source marker",
                ));
            }
            cited.insert(marker.to_owned());
        }
        if cited.len() != sources.len() {
            return Err(WebSearchError::new(
                "unused_source",
                "Every Search Source must be cited by the answer",
            ));
        }
        Ok(report)
    }
}

fn answer_markers(answer: &str) -> Result<Vec<&str>, WebSearchError> {
    const PREFIX: &str = "[stravia://turns/";
    if answer.contains("[sc:") {
        return Err(WebSearchError::new(
            "invalid_marker",
            "Search Report contains a legacy source marker",
        ));
    }
    let mut markers = Vec::new();
    let mut rest = answer;
    while let Some(start) = rest.find(PREFIX) {
        let tail = &rest[start + 1..];
        let Some(end) = tail.find(']') else {
            return Err(WebSearchError::new(
                "invalid_marker",
                "Search Report contains an unterminated source marker",
            ));
        };
        let marker = &tail[..end];
        if marker.chars().any(char::is_whitespace) {
            return Err(WebSearchError::new(
                "invalid_marker",
                "Search Source markers cannot contain whitespace",
            ));
        }
        markers.push(marker);
        rest = &tail[end + 1..];
    }
    Ok(markers)
}

pub fn normalize_public_url(value: &str) -> Result<String, WebSearchError> {
    let mut url = reqwest::Url::parse(value.trim()).map_err(|_| {
        WebSearchError::new(
            "invalid_source_url",
            "Search Source URL must be a valid public HTTP(S) URL",
        )
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(WebSearchError::new(
            "invalid_source_url",
            "Search Source URL must be a valid public HTTP(S) URL",
        ));
    }
    let host = url
        .host_str()
        .expect("host checked above")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host == "home.arpa"
        || host.ends_with(".home.arpa")
        || (!host.contains('.') && host.parse::<IpAddr>().is_err())
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| !stravia_web_access::address_policy::is_public_ip(address))
    {
        return Err(WebSearchError::new(
            "invalid_source_url",
            "Search Source URL must be a valid public HTTP(S) URL",
        ));
    }
    url.set_fragment(None);
    Ok(url.to_string())
}

async fn validate_public_dns(value: &str) -> Result<(), WebSearchError> {
    let url = reqwest::Url::parse(value).map_err(|_| {
        WebSearchError::new(
            "invalid_source_url",
            "Search Source URL must be a valid public HTTP(S) URL",
        )
    })?;
    let host = url
        .host_str()
        .expect("normalized URL has a host")
        .trim_end_matches('.');
    if host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses = tokio::net::lookup_host((host, port)).await.map_err(|_| {
        WebSearchError::new(
            "invalid_source_url",
            "Search Source host could not be resolved",
        )
    })?;
    let mut resolved = false;
    for address in addresses {
        resolved = true;
        if !stravia_web_access::address_policy::is_public_ip(address.ip()) {
            return Err(WebSearchError::new(
                "invalid_source_url",
                "Search Source resolves to a non-public address",
            ));
        }
    }
    if !resolved {
        return Err(WebSearchError::new(
            "invalid_source_url",
            "Search Source host resolved to no addresses",
        ));
    }
    Ok(())
}
