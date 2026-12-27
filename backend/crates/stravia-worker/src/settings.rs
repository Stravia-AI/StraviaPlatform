use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use anyhow::Context;
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use stravia_worker_contract::{HubKind, MirrorPreference, RedactedSecret};
use tokio::sync::Mutex;

use stravia_runtime_contract::SettingsStore;

/// Persistent unique instance UUID stored in `settings.instance_id` (strictly
/// independent from `client_installation_id`).
pub const INSTANCE_ID_KEY: &str = "instance_id";

/// Persisted global worker model download preferences stored in `settings`.
pub const WORKER_DOWNLOAD_SETTINGS_KEY: &str = "worker_download_settings";

/// Persisted AES-256-GCM encrypted envelope for `huggingface` / `modelscope` tokens.
pub const WORKER_HUB_CREDENTIALS_KEY: &str = "worker_hub_credentials";

/// Reserved internal AES-256-GCM master key for `worker_hub_credentials`.
pub const WORKER_HUB_CREDENTIALS_KEY_SETTING: &str = "worker_hub_credentials_key";

static HUB_CREDENTIALS_WRITE_LOCK: Mutex<()> = Mutex::const_new(());

/// Load or atomically initialize the persistent `settings.instance_id` UUIDv4,
/// validating canonical formatting and ensuring strict separation from `client_installation_id`.
pub async fn load_instance_id(
    settings: &dyn SettingsStore,
    client_installation_id: &str,
) -> anyhow::Result<Arc<str>> {
    let stored = match settings
        .get(INSTANCE_ID_KEY)
        .await
        .context("failed to load instance identity")?
    {
        Some(stored) => stored,
        None => {
            let mut candidate = uuid::Uuid::new_v4().to_string();
            while candidate == client_installation_id {
                candidate = uuid::Uuid::new_v4().to_string();
            }
            settings
                .get_or_insert(INSTANCE_ID_KEY, &candidate)
                .await
                .context("failed to create instance identity")?
        }
    };
    let parsed = uuid::Uuid::parse_str(&stored).context("invalid instance identity")?;
    anyhow::ensure!(
        parsed.to_string() == stored && !parsed.is_nil(),
        "invalid instance identity"
    );
    anyhow::ensure!(
        stored != client_installation_id,
        "instance_id must be distinct from client_installation_id"
    );
    Ok(Arc::from(stored))
}

fn default_hf_mirrors() -> Vec<String> {
    vec!["https://hf-mirror.com".to_owned()]
}

fn default_modelscope_repo_mappings() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("audio-cpp/*".to_owned(), "audio-cpp/*".to_owned()),
        (
            "audio-cpp/audio.cpp-gguf".to_owned(),
            "audio-cpp/audio.cpp-gguf".to_owned(),
        ),
    ])
}

fn default_shard_concurrency() -> Option<u32> {
    Some(4)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerDownloadSettings {
    #[serde(default)]
    pub mirror_preference: MirrorPreference,
    #[serde(default = "default_hf_mirrors")]
    pub hf_mirrors: Vec<String>,
    #[serde(default = "default_modelscope_repo_mappings")]
    pub modelscope_repo_mappings: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(
        default = "default_shard_concurrency",
        skip_serializing_if = "Option::is_none"
    )]
    pub shard_concurrency: Option<u32>,
}

impl Default for WorkerDownloadSettings {
    fn default() -> Self {
        Self {
            mirror_preference: MirrorPreference::Auto,
            hf_mirrors: default_hf_mirrors(),
            modelscope_repo_mappings: default_modelscope_repo_mappings(),
            max_download_bytes_per_sec: None,
            shard_concurrency: default_shard_concurrency(),
        }
    }
}

impl WorkerDownloadSettings {
    /// Resolve ordered ModelScope mirror repo IDs for a Hugging Face `owner/repo` ID.
    ///
    /// Precedence:
    /// 1. Exact key match in `modelscope_repo_mappings`
    /// 2. Organization wildcard match (`owner/*` -> `target_owner/*`)
    /// 3. Built-in secondary fallback `HereIsMark/audio.cpp-gguf` for `audio-cpp/audio.cpp-gguf`
    pub fn resolve_modelscope_repos(&self, repo_id: &str) -> Vec<String> {
        let trimmed = repo_id.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut push_unique = |candidate: String| {
            if !candidate.is_empty() && !out.iter().any(|existing: &String| existing == &candidate)
            {
                out.push(candidate);
            }
        };

        if let Some(exact) = self.modelscope_repo_mappings.get(trimmed) {
            push_unique(exact.clone());
        }

        if let Some((owner, name)) = trimmed.split_once('/') {
            let wildcard_key = format!("{owner}/*");
            if let Some(target_pattern) = self.modelscope_repo_mappings.get(&wildcard_key) {
                if let Some(target_owner) = target_pattern.strip_suffix("/*") {
                    push_unique(format!("{target_owner}/{name}"));
                } else {
                    push_unique(target_pattern.clone());
                }
            }
        }

        if trimmed.eq_ignore_ascii_case("audio-cpp/audio.cpp-gguf") {
            push_unique("HereIsMark/audio.cpp-gguf".to_owned());
        }
        out
    }

    pub fn normalize(&mut self) {
        self.hf_mirrors = self
            .hf_mirrors
            .iter()
            .map(|url| url.trim().trim_end_matches('/').to_owned())
            .filter(|url| !url.is_empty())
            .collect();
        let mut normalized_mappings = BTreeMap::new();
        for (k, v) in &self.modelscope_repo_mappings {
            let k_trim = k.trim();
            let v_trim = v.trim();
            if !k_trim.is_empty() && !v_trim.is_empty() {
                normalized_mappings.insert(k_trim.to_owned(), v_trim.to_owned());
            }
        }
        self.modelscope_repo_mappings = normalized_mappings;
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for mirror in &self.hf_mirrors {
            let parsed = url::Url::parse(mirror)
                .with_context(|| format!("invalid hf_mirror URL: {mirror}"))?;
            anyhow::ensure!(
                matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
                "hf_mirror URL must use http or https with a valid host: {mirror}"
            );
        }
        if let Some(limit) = self.max_download_bytes_per_sec {
            anyhow::ensure!(limit > 0, "max_download_bytes_per_sec must be > 0");
        }
        if let Some(concurrency) = self.shard_concurrency {
            anyhow::ensure!(
                (1..=16).contains(&concurrency),
                "shard_concurrency must be between 1 and 16"
            );
        }
        Ok(())
    }

    pub fn from_setting(raw: Option<&str>) -> anyhow::Result<Self> {
        let mut config = match raw {
            Some(text) if !text.trim().is_empty() => serde_json::from_str::<Self>(text)
                .context("invalid worker_download_settings JSON")?,
            _ => Self::default(),
        };
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    pub async fn load(settings: &dyn SettingsStore) -> anyhow::Result<Self> {
        let raw = settings.get(WORKER_DOWNLOAD_SETTINGS_KEY).await?;
        Self::from_setting(raw.as_deref())
    }

    pub async fn save(settings: &dyn SettingsStore, config: &Self) -> anyhow::Result<Self> {
        let mut normalized = config.clone();
        normalized.normalize();
        normalized.validate().context(InvalidWorkerSettings)?;
        let serialized = serde_json::to_string(&normalized)?;
        settings
            .set(WORKER_DOWNLOAD_SETTINGS_KEY, &serialized)
            .await?;
        Ok(normalized)
    }
}

/// Non-secret status summary exposed by management APIs (`configured` + `updated_at`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHubCredentialSummary {
    pub hub: HubKind,
    pub configured: bool,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHubCredentialsSummary {
    pub huggingface: WorkerHubCredentialSummary,
    pub modelscope: WorkerHubCredentialSummary,
}

const ENVELOPE_VERSION: u32 = 1;

fn default_envelope_version() -> u32 {
    ENVELOPE_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedHubCredentialsEnvelope {
    #[serde(default = "default_envelope_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, EncryptedHubCredentialEntry>,
}

impl Default for EncryptedHubCredentialsEnvelope {
    fn default() -> Self {
        Self {
            version: ENVELOPE_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct EncryptedHubCredentialEntry {
    nonce_b64: String,
    ciphertext_b64: String,
    updated_at: i64,
}

impl fmt::Debug for EncryptedHubCredentialEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptedHubCredentialEntry")
            .field("nonce_b64", &"[REDACTED]")
            .field("ciphertext_b64", &"[REDACTED]")
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

fn ensure_supported_hub(hub: HubKind) -> anyhow::Result<&'static str> {
    match hub {
        HubKind::HuggingFace => Ok("huggingface"),
        HubKind::ModelScope => Ok("modelscope"),
        HubKind::Custom => anyhow::bail!("hub credentials only support huggingface and modelscope"),
    }
}

fn hub_aad(hub_key: &str) -> Aad<[u8; 64]> {
    let mut bytes = [0u8; 64];
    let prefix = b"stravia-worker-hub-credential-v1:";
    let prefix_len = prefix.len();
    bytes[..prefix_len].copy_from_slice(prefix);
    let hub_bytes = hub_key.as_bytes();
    let copy_len = hub_bytes.len().min(bytes.len() - prefix_len);
    bytes[prefix_len..prefix_len + copy_len].copy_from_slice(&hub_bytes[..copy_len]);
    Aad::from(bytes)
}

async fn load_or_create_master_key(settings: &dyn SettingsStore) -> anyhow::Result<LessSafeKey> {
    let raw = match settings.get(WORKER_HUB_CREDENTIALS_KEY_SETTING).await? {
        Some(existing) => existing,
        None => {
            let candidate = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
            settings
                .get_or_insert(WORKER_HUB_CREDENTIALS_KEY_SETTING, &candidate)
                .await
                .context("failed to initialize worker hub credentials master key")?
        }
    };
    let key_bytes = URL_SAFE_NO_PAD
        .decode(raw.trim())
        .map_err(|_| anyhow::anyhow!("invalid worker hub credentials master key encoding"))?;
    anyhow::ensure!(
        key_bytes.len() == 32,
        "invalid worker hub credentials master key length"
    );
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| anyhow::anyhow!("failed to initialize AES-256-GCM key"))?;
    Ok(LessSafeKey::new(unbound))
}

async fn load_master_key(settings: &dyn SettingsStore) -> anyhow::Result<Option<LessSafeKey>> {
    let Some(raw) = settings.get(WORKER_HUB_CREDENTIALS_KEY_SETTING).await? else {
        return Ok(None);
    };
    let key_bytes = URL_SAFE_NO_PAD
        .decode(raw.trim())
        .map_err(|_| anyhow::anyhow!("invalid worker hub credentials master key encoding"))?;
    anyhow::ensure!(
        key_bytes.len() == 32,
        "invalid worker hub credentials master key length"
    );
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| anyhow::anyhow!("failed to initialize AES-256-GCM key"))?;
    Ok(Some(LessSafeKey::new(unbound)))
}

async fn load_envelope(
    settings: &dyn SettingsStore,
) -> anyhow::Result<EncryptedHubCredentialsEnvelope> {
    let Some(raw) = settings.get(WORKER_HUB_CREDENTIALS_KEY).await? else {
        return Ok(EncryptedHubCredentialsEnvelope::default());
    };
    if raw.trim().is_empty() {
        return Ok(EncryptedHubCredentialsEnvelope::default());
    }
    let envelope: EncryptedHubCredentialsEnvelope = serde_json::from_str(&raw)
        .map_err(|_| anyhow::anyhow!("corrupt worker hub credentials envelope"))?;
    anyhow::ensure!(
        envelope.version == ENVELOPE_VERSION,
        "unsupported worker hub credentials envelope version: {}",
        envelope.version
    );
    Ok(envelope)
}

#[derive(Debug, thiserror::Error)]
#[error("Invalid worker settings")]
pub struct InvalidWorkerSettings;

/// Read under the same lock as clear/replace, without decrypting or rewriting the token.
pub async fn preserve_hub_credential(
    settings: &dyn SettingsStore,
    hub: HubKind,
) -> anyhow::Result<WorkerHubCredentialSummary> {
    let hub_key = ensure_supported_hub(hub)?;
    let _guard = HUB_CREDENTIALS_WRITE_LOCK.lock().await;
    let envelope = load_envelope(settings).await?;
    let updated_at = envelope.entries.get(hub_key).map(|entry| entry.updated_at);
    Ok(WorkerHubCredentialSummary {
        hub,
        configured: updated_at.is_some(),
        updated_at,
    })
}

/// Encrypt and store a gated/private hub token (`huggingface` or `modelscope`).
/// Never writes plaintext to storage and never includes secrets in errors/logs.
pub async fn set_hub_credential(
    settings: &dyn SettingsStore,
    hub: HubKind,
    token: &str,
    now_ms: i64,
) -> anyhow::Result<WorkerHubCredentialSummary> {
    let hub_key = ensure_supported_hub(hub)?;
    let trimmed = token.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || trimmed == stravia_worker_contract::REDACTED_PLACEHOLDER
    {
        return Err(InvalidWorkerSettings.into());
    }

    let _guard = HUB_CREDENTIALS_WRITE_LOCK.lock().await;
    let key = load_or_create_master_key(settings).await?;
    let mut envelope = load_envelope(settings).await?;

    let nonce_bytes = rand::random::<[u8; 12]>();
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = trimmed.as_bytes().to_vec();
    key.seal_in_place_append_tag(nonce, hub_aad(hub_key), &mut in_out)
        .map_err(|_| anyhow::anyhow!("failed to encrypt worker hub credential"))?;

    envelope.entries.insert(
        hub_key.to_owned(),
        EncryptedHubCredentialEntry {
            nonce_b64: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext_b64: URL_SAFE_NO_PAD.encode(&in_out),
            updated_at: now_ms,
        },
    );
    let serialized = serde_json::to_string(&envelope)?;
    settings
        .set(WORKER_HUB_CREDENTIALS_KEY, &serialized)
        .await?;

    Ok(WorkerHubCredentialSummary {
        hub,
        configured: true,
        updated_at: Some(now_ms),
    })
}

/// Return configuration status and last update timestamps without decrypting or returning secrets.
pub async fn get_hub_credential_summaries(
    settings: &dyn SettingsStore,
) -> anyhow::Result<WorkerHubCredentialsSummary> {
    let envelope = load_envelope(settings).await?;
    let summarize = |hub: HubKind, key: &str| match envelope.entries.get(key) {
        Some(entry) => WorkerHubCredentialSummary {
            hub,
            configured: true,
            updated_at: Some(entry.updated_at),
        },
        None => WorkerHubCredentialSummary {
            hub,
            configured: false,
            updated_at: None,
        },
    };
    Ok(WorkerHubCredentialsSummary {
        huggingface: summarize(HubKind::HuggingFace, "huggingface"),
        modelscope: summarize(HubKind::ModelScope, "modelscope"),
    })
}

/// Decrypt a stored hub credential for immediate ephemeral worker dispatch,
/// wrapped in [`RedactedSecret`] so `Debug` and `Display` always redact.
pub async fn get_hub_credential_secret(
    settings: &dyn SettingsStore,
    hub: HubKind,
) -> anyhow::Result<Option<RedactedSecret>> {
    let hub_key = ensure_supported_hub(hub)?;
    let envelope = load_envelope(settings).await?;
    let Some(entry) = envelope.entries.get(hub_key) else {
        return Ok(None);
    };
    let Some(key) = load_master_key(settings).await? else {
        anyhow::bail!("missing master key for stored worker hub credential");
    };
    let nonce_bytes = URL_SAFE_NO_PAD
        .decode(entry.nonce_b64.trim())
        .map_err(|_| anyhow::anyhow!("failed to decode worker hub credential nonce"))?;
    let nonce_arr: [u8; 12] = nonce_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid worker hub credential nonce length"))?;
    let mut ciphertext = URL_SAFE_NO_PAD
        .decode(entry.ciphertext_b64.trim())
        .map_err(|_| anyhow::anyhow!("failed to decode worker hub credential ciphertext"))?;
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_arr),
            hub_aad(hub_key),
            &mut ciphertext,
        )
        .map_err(|_| anyhow::anyhow!("failed to decrypt worker hub credential"))?;
    let token = std::str::from_utf8(plaintext)
        .map_err(|_| anyhow::anyhow!("stored worker hub credential is not valid UTF-8"))?;
    Ok(Some(RedactedSecret::new(token)))
}

/// Remove a stored hub credential (`huggingface` or `modelscope`), preserving any other hub entry.
pub async fn delete_hub_credential(
    settings: &dyn SettingsStore,
    hub: HubKind,
) -> anyhow::Result<bool> {
    let hub_key = ensure_supported_hub(hub)?;
    let _guard = HUB_CREDENTIALS_WRITE_LOCK.lock().await;
    let mut envelope = load_envelope(settings).await?;
    let removed = envelope.entries.remove(hub_key).is_some();
    if removed {
        let serialized = serde_json::to_string(&envelope)?;
        settings
            .set(WORKER_HUB_CREDENTIALS_KEY, &serialized)
            .await?;
    }
    Ok(removed)
}
