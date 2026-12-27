use std::sync::Arc;

use anyhow::{Context, Result, bail};

/// 只保存规范化的 HTTP(S) 来源。外部协议与主机的可信性由宿主判定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestOrigin(String);

impl RequestOrigin {
    pub fn parse(raw: &str) -> Result<Self> {
        // URL 解析器可能修复反斜杠、空白、空端口和路径，先拒绝有歧义的输入。
        if raw.chars().any(|c| c.is_whitespace() || c.is_control())
            || raw.contains(['\\', ',', '%', '*'])
        {
            bail!("management origin must be an HTTP(S) scheme, host and optional port");
        }
        let (_, authority) = raw
            .split_once("://")
            .context("management origin requires a scheme")?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.is_empty()
            || authority.contains(['/', '?', '#', '@'])
            || authority.ends_with(':')
        {
            bail!("management origin must contain no credentials, path, query or fragment");
        }
        let url = url::Url::parse(raw).context("invalid management origin")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none_or(|host| host.ends_with('.'))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("invalid management origin");
        }
        Ok(Self(url.origin().ascii_serialization()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_secure(&self) -> bool {
        self.0.starts_with("https://")
    }

    /// 请求头必须已经是序列化来源，不接受配置解析允许的等价写法。
    pub fn matches_header(&self, raw_origin: &str) -> bool {
        self.as_str() == raw_origin
    }
}

/// 仅由宿主根据直接 TCP 对端及转发头判定，不代表身份或权限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestSource {
    Direct,
    /// 非受信或未知对端带有转发声明，全部忽略；不能视为无代理直连。
    UntrustedForwarding,
    TrustedProxy {
        /// 是否采用了受信代理提供的协议与主机对，而非回源 HTTP Host。
        forwarded_origin: bool,
        /// 仅接受代理重写的单个 IP；缺失、无效或多跳时未知。
        client_ip: Option<std::net::IpAddr>,
    },
}

/// Server 管理入口恢复的请求事实。Desktop 只注入 `AdminOriginContext`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestProvenance {
    pub origin: RequestOrigin,
    pub peer_ip: Option<std::net::IpAddr>,
    pub source: RequestSource,
}

impl RequestProvenance {
    /// 不以代理自身地址替代未知客户端，也不从非受信声明推断客户端。
    pub fn client_ip(&self) -> Option<std::net::IpAddr> {
        match self.source {
            RequestSource::TrustedProxy { client_ip, .. } => client_ip,
            RequestSource::Direct | RequestSource::UntrustedForwarding => self.peer_ip,
        }
    }
}

#[derive(Clone, Debug)]
pub enum AdminOriginContext {
    Server(RequestOrigin),
    Desktop { allowed_origins: Arc<[String]> },
}

impl AdminOriginContext {
    /// 调用方必须将重复或无法解码的头视为缺失。
    pub fn allows_origin_header(&self, raw_origin: Option<&str>) -> bool {
        let Some(raw) = raw_origin else { return false };
        match self {
            Self::Server(origin) => origin.matches_header(raw),
            Self::Desktop { allowed_origins } => {
                allowed_origins.iter().any(|value| value == raw)
                    && (raw == "tauri://localhost"
                        || RequestOrigin::parse(raw).is_ok_and(|origin| origin.matches_header(raw)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_is_normalized_but_headers_must_be_canonical() {
        let origin = RequestOrigin::parse("HTTPS://Example.org:443/").unwrap();
        assert!(origin.is_secure());
        assert!(origin.matches_header("https://example.org"));
        for raw in [
            "https://example.org:443",
            "https://example.org/",
            "http://example.org",
            "https://example.org.",
            "https://a@example.org",
            "*",
            "https://example.org,https://example.org",
        ] {
            assert!(!origin.matches_header(raw), "{raw}");
        }
        let ipv6 = RequestOrigin::parse("http://[0:0:0:0:0:0:0:1]:8080").unwrap();
        assert!(ipv6.matches_header("http://[::1]:8080"));
        assert!(!ipv6.matches_header("http://[0:0:0:0:0:0:0:1]:8080"));
        for raw in [
            "null",
            "ws://a",
            "https://",
            "http://a:",
            "http://a.",
            "http://a\\",
            "http://a/..",
            "http://a?",
            "http://a#",
            "http://@a",
            "http://a:b@c",
            "http://*",
            "http://a,b",
            "http://a\n",
        ] {
            assert!(RequestOrigin::parse(raw).is_err(), "{raw}");
        }
    }
}
