use std::fmt;
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use parking_lot::RwLock;
use rand::random;
use stravia_worker_contract::{RedactedSecret, SIDECAR_BOOTSTRAP_PREFIX};

use crate::worker::crypto::{constant_time_eq, sha256_hex};

#[derive(Clone)]
struct ActiveBootstrapEntry {
    worker_id: String,
    token_hash: String,
}

fn is_valid_bootstrap_format(raw_token: &str) -> bool {
    let Some(suffix) = raw_token.strip_prefix(SIDECAR_BOOTSTRAP_PREFIX) else {
        return false;
    };
    !suffix.is_empty()
        && !suffix
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

/// In-memory manager mapping the current process's ephemeral `swb_<bootstrap>` token
/// to the singleton `managed_sidecar` `worker_id` using constant-time SHA-256 verification.
#[derive(Clone, Default)]
pub struct SidecarBootstrapManager {
    active: Arc<RwLock<Option<ActiveBootstrapEntry>>>,
}

impl fmt::Debug for SidecarBootstrapManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.active.read();
        f.debug_struct("SidecarBootstrapManager")
            .field(
                "bound_worker_id",
                &guard.as_ref().map(|entry| entry.worker_id.as_str()),
            )
            .finish()
    }
}

impl SidecarBootstrapManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generate and bind a new ephemeral per-process `swb_<bootstrap>` token
    /// for the persisted `managed_sidecar` worker ID, replacing any prior token.
    pub fn issue_for_worker(&self, worker_id: impl Into<String>) -> anyhow::Result<RedactedSecret> {
        let worker_id = worker_id.into();
        let trimmed = worker_id.trim();
        anyhow::ensure!(!trimmed.is_empty(), "sidecar worker_id must not be empty");

        let raw_bytes = random::<[u8; 32]>();
        let raw_token = format!(
            "{SIDECAR_BOOTSTRAP_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(raw_bytes)
        );
        let token_hash = sha256_hex(raw_token.as_bytes());
        *self.active.write() = Some(ActiveBootstrapEntry {
            worker_id: trimmed.to_owned(),
            token_hash,
        });
        Ok(RedactedSecret::new(raw_token))
    }

    /// Bind an externally generated `swb_<bootstrap>` token to the specified `worker_id`.
    pub fn register_token(
        &self,
        worker_id: impl Into<String>,
        raw_token: &str,
    ) -> anyhow::Result<()> {
        let worker_id = worker_id.into();
        let trimmed = worker_id.trim();
        anyhow::ensure!(!trimmed.is_empty(), "sidecar worker_id must not be empty");
        anyhow::ensure!(
            is_valid_bootstrap_format(raw_token),
            "sidecar bootstrap token must start with {SIDECAR_BOOTSTRAP_PREFIX} and contain no whitespace"
        );
        let token_hash = sha256_hex(raw_token.as_bytes());
        *self.active.write() = Some(ActiveBootstrapEntry {
            worker_id: trimmed.to_owned(),
            token_hash,
        });
        Ok(())
    }

    /// Rotate the active bootstrap token for the given `worker_id`.
    pub fn rotate_for_worker(
        &self,
        worker_id: impl Into<String>,
    ) -> anyhow::Result<RedactedSecret> {
        self.issue_for_worker(worker_id)
    }

    /// Clear any active bootstrap token.
    pub fn clear(&self) {
        *self.active.write() = None;
    }

    /// Clear the active bootstrap token only if it is bound to `worker_id`.
    pub fn clear_for_worker(&self, worker_id: &str) -> bool {
        let mut guard = self.active.write();
        if guard
            .as_ref()
            .is_some_and(|entry| entry.worker_id == worker_id)
        {
            *guard = None;
            true
        } else {
            false
        }
    }

    /// Return the currently bound `worker_id`, if any.
    pub fn active_worker_id(&self) -> Option<String> {
        self.active
            .read()
            .as_ref()
            .map(|entry| entry.worker_id.clone())
    }

    /// Constant-time verify a presented `swb_<bootstrap>` token, returning the bound `worker_id`.
    pub fn verify(&self, raw_token: &str) -> Option<String> {
        if !is_valid_bootstrap_format(raw_token) {
            return None;
        }
        let candidate_hash = sha256_hex(raw_token.as_bytes());
        let guard = self.active.read();
        let entry = guard.as_ref()?;
        if constant_time_eq(candidate_hash.as_bytes(), entry.token_hash.as_bytes()) {
            Some(entry.worker_id.clone())
        } else {
            None
        }
    }
}
