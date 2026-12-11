//! Host-native URL resolution helpers for vendor endpoints and model discovery.

use stravia_vendor_sdk::{ErrorKind, PluginError};

pub fn endpoint_url(base_url: &str, path: &str) -> Result<String, PluginError> {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(PluginError {
            kind: ErrorKind::Invalid,
            message: "provider base URL is empty".into(),
            upstream_status: None,
        });
    }
    let path = if base_ends_with_version_segment(base) {
        strip_leading_version(path).unwrap_or(path)
    } else {
        path
    };
    Ok(format!("{base}/{}", path.trim_start_matches('/')))
}

pub fn model_discovery_url(base_url: &str) -> Result<String, PluginError> {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(PluginError {
            kind: ErrorKind::Invalid,
            message: "provider base URL is empty".into(),
            upstream_status: None,
        });
    }
    let authority_and_path = base.split_once("://").map_or(base, |(_, rest)| rest);
    let has_api_path = authority_and_path
        .split_once('/')
        .is_some_and(|(_, path)| !path.is_empty());
    Ok(format!(
        "{base}/{}",
        if has_api_path { "models" } else { "v1/models" }
    ))
}

fn strip_leading_version(path: &str) -> Option<&str> {
    let path = path.strip_prefix('/')?;
    let (first, rest) = path.split_once('/')?;
    is_version_segment(first).then_some(rest)
}

fn base_ends_with_version_segment(base: &str) -> bool {
    let without_query = base.split(['?', '#']).next().unwrap_or(base);
    without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .is_some_and(is_version_segment)
}

fn is_version_segment(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('v') else {
        return false;
    };
    let digit_count = rest.bytes().take_while(u8::is_ascii_digit).count();
    digit_count > 0
        && rest[digit_count..]
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_join_does_not_duplicate_saved_version_segment() {
        assert_eq!(
            endpoint_url("https://upstream.test/v1/", "/v1/chat/completions").unwrap(),
            "https://upstream.test/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url("https://upstream.test/custom", "/v1/chat/completions").unwrap(),
            "https://upstream.test/custom/v1/chat/completions"
        );
        assert_eq!(
            endpoint_url("https://api.minimax.cn/anthropic/v1", "/v1/messages").unwrap(),
            "https://api.minimax.cn/anthropic/v1/messages"
        );
        assert_eq!(
            endpoint_url("https://api.minimax.cn/anthropic", "/v1/messages").unwrap(),
            "https://api.minimax.cn/anthropic/v1/messages"
        );
        assert_eq!(
            endpoint_url("https://api.minimax.cn/anthropic/v1", "/v1/models").unwrap(),
            "https://api.minimax.cn/anthropic/v1/models"
        );
    }

    #[test]
    fn model_discovery_uses_v1_only_for_root_origins() {
        assert_eq!(
            model_discovery_url("https://upstream.test").unwrap(),
            "https://upstream.test/v1/models"
        );
        assert_eq!(
            model_discovery_url("https://upstream.test/v1/").unwrap(),
            "https://upstream.test/v1/models"
        );
        assert_eq!(
            model_discovery_url("https://upstream.test/openai").unwrap(),
            "https://upstream.test/openai/models"
        );
    }
}
