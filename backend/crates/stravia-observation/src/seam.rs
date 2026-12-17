//! Minimal host seams decouple observation & history recall from `stravia-core` internals.

use std::any::Any;
use std::borrow::Cow;
use std::sync::LazyLock;

use async_trait::async_trait;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::AiItem;

pub const PAGE_BYTES: usize = 32 * 1024;
pub const PAGE_LINES: usize = 200;

pub const UPLOAD_PLACEHOLDER: &str = "<stravia-upload-key>";
const UPLOAD_KEY_PREFIX: &str = "stravia_upload_";

/// Scrubs short-lived Artifact upload bearer credentials from arbitrary text.
pub fn scrub_upload_grants(input: &str) -> Cow<'_, str> {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"stravia_upload_[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")
            .expect("upload credential syntax")
    });
    if !input.contains(UPLOAD_KEY_PREFIX) {
        return Cow::Borrowed(input);
    }
    // 保留的凭据语法在过期、重启和关闭注入后仍受保护，不依赖有效 token 集合。
    PATTERN.replace_all(input, UPLOAD_PLACEHOLDER)
}

/// Recursively scrubs short-lived Artifact upload credentials from JSON values and object keys.
pub fn scrub_upload_grant_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            if let Cow::Owned(clean) = scrub_upload_grants(text) {
                *text = clean;
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                scrub_upload_grant_value(value);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                scrub_upload_grant_value(value);
            }
            let renamed: Vec<_> = values
                .keys()
                .filter_map(|key| match scrub_upload_grants(key) {
                    Cow::Owned(clean) => Some((key.clone(), clean)),
                    Cow::Borrowed(_) => None,
                })
                .collect();
            for (key, clean) in renamed {
                if let Some(value) = values.remove(&key) {
                    values.insert(clean, value);
                }
            }
        }
        _ => {}
    }
}

/// Opaque handle to a pending Generation Chain commit fence held by a `RunObserver`.
pub trait GenerationCommitFenceHandle: Send {
    fn resolve(self: Box<Self>);
}

/// Opaque per-batch workspace reused across repeated ancestor visits during attribution.
pub type AncestorVisitWorkspace = Box<dyn Any + Send>;

/// Host seam implemented by `GenerationChain` so observation attribution can
/// inspect ancestor client items without coupling to the turn-chain schema.
#[async_trait]
pub trait AncestorHistorySource: Send + Sync {
    async fn visit_ancestor_client_items(
        &self,
        principal: &Principal,
        node: &str,
        workspace: &mut Option<AncestorVisitWorkspace>,
        visit: &mut (dyn for<'a> FnMut(&'a str, &'a [Cow<'a, AiItem>], usize) + Send),
    ) -> anyhow::Result<bool>;
}

/// No-op ancestor source used in tests that do not attach a Generation Chain.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopAncestorHistorySource;

#[async_trait]
impl AncestorHistorySource for NoopAncestorHistorySource {
    async fn visit_ancestor_client_items(
        &self,
        _principal: &Principal,
        _node: &str,
        _workspace: &mut Option<AncestorVisitWorkspace>,
        _visit: &mut (dyn for<'a> FnMut(&'a str, &'a [Cow<'a, AiItem>], usize) + Send),
    ) -> anyhow::Result<bool> {
        Ok(false)
    }
}

#[async_trait]
impl AncestorHistorySource for std::sync::Arc<dyn AncestorHistorySource> {
    async fn visit_ancestor_client_items(
        &self,
        principal: &Principal,
        node: &str,
        workspace: &mut Option<AncestorVisitWorkspace>,
        visit: &mut (dyn for<'a> FnMut(&'a str, &'a [Cow<'a, AiItem>], usize) + Send),
    ) -> anyhow::Result<bool> {
        (**self)
            .visit_ancestor_client_items(principal, node, workspace, visit)
            .await
    }
}
