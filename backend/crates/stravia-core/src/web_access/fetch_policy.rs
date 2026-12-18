use std::collections::BTreeMap;

/// Input passed to [`PublicReadFetchPolicyHook`] before Stage 1 built-in HTTP runs
/// for a standard public webpage read (`!options.raw && !options.download`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicReadFetchPolicyRequest<'a> {
    pub url: &'a str,
    pub api_key_id: &'a str,
    pub project_id: &'a str,
}

/// Neutral routing decision returned by [`PublicReadFetchPolicyHook`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicReadFetchPolicyDecision {
    /// Bypass Stage 1 built-in HTTP and route directly to a Stage 2 web provider.
    ///
    /// When `fail_closed` is `true`, if Stage 2 is unavailable or fails, the read fails
    /// explicitly without silently downgrading to Stage 1 built-in HTTP.
    DirectStage2 {
        provider_kind_or_id: Option<String>,
        fail_closed: bool,
        fallback_reason: String,
        metadata: BTreeMap<String, String>,
    },
    /// Run Stage 1 built-in HTTP first and escalate to Stage 2 on standard Stage 1 triggers.
    DefaultAutoEscalate {
        provider_kind_or_id: Option<String>,
        metadata: BTreeMap<String, String>,
    },
    /// Run Stage 1 built-in HTTP only; forbid Stage 2 escalation even on Stage 1 triggers.
    Stage1Only { metadata: BTreeMap<String, String> },
    /// Hard fail before any Stage 1 or Stage 2 network call with a safe public message.
    FailClosed {
        public_message: String,
        fallback_reason: Option<String>,
        metadata: BTreeMap<String, String>,
    },
}

impl Default for PublicReadFetchPolicyDecision {
    fn default() -> Self {
        Self::DefaultAutoEscalate {
            provider_kind_or_id: None,
            metadata: BTreeMap::new(),
        }
    }
}

/// Optional host-provided pre-Stage-1 routing hook consulted by `ReadTool::read_public_url`
/// only when `!options.raw && !options.download`.
#[async_trait::async_trait]
pub trait PublicReadFetchPolicyHook: Send + Sync {
    /// CLI 没有 Key 或可借用的登录 Profile。旧宿主未定义用户策略时禁止抓取。
    async fn evaluate_cli(
        &self,
        _url: &str,
        _user_id: &str,
        _project_id: &str,
    ) -> PublicReadFetchPolicyDecision {
        PublicReadFetchPolicyDecision::FailClosed {
            public_message: "CLI web access is unavailable".into(),
            fallback_reason: None,
            metadata: BTreeMap::new(),
        }
    }

    async fn evaluate(
        &self,
        request: &PublicReadFetchPolicyRequest<'_>,
    ) -> PublicReadFetchPolicyDecision;
}
