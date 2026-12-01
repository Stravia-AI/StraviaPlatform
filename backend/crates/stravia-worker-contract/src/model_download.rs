//! Remote hub resolution proxy and long-lived resumable model download
//! control/event message DTOs decoupled from short-lived inference tasks.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::TaskError;
use crate::ids::{JobId, RequestId, WorkerEngineId, WorkerModelId};
use crate::secret::RedactedSecret;
use crate::snapshot::{ModelSourceMetadata, WorkerModelSnapshot};
use crate::transfer::{RedactedUrlListDebug, redact_url};

const fn default_true() -> bool {
    true
}

/// Remote model hub kind supported for delegated resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubKind {
    #[serde(rename = "huggingface")]
    HuggingFace,
    #[serde(rename = "modelscope")]
    ModelScope,
    Custom,
}

impl HubKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HuggingFace => "huggingface",
            Self::ModelScope => "modelscope",
            Self::Custom => "custom",
        }
    }
}

impl fmt::Display for HubKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Ephemeral gated/private hub credential scoped to exact official hostnames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubGatedCredential {
    pub token: RedactedSecret,
    /// Exact official hostnames permitted to receive `Authorization: Bearer`
    /// (e.g. `["huggingface.co"]`, `["modelscope.cn"]`). NEVER mirrors.
    #[serde(default)]
    pub allowed_official_hosts: Vec<String>,
}

fn is_valid_host_token(host: &str) -> bool {
    !host.is_empty()
        && !host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        && !host.contains('/')
        && !host.contains('@')
}

impl HubGatedCredential {
    /// Returns `true` iff `host` matches one of `allowed_official_hosts` by exact
    /// ASCII case-insensitive equality, rejecting subdomains, mirrors, and whitespace.
    pub fn allows_host(&self, host: &str) -> bool {
        if !is_valid_host_token(host) {
            return false;
        }
        self.allowed_official_hosts
            .iter()
            .any(|allowed| is_valid_host_token(allowed) && allowed.eq_ignore_ascii_case(host))
    }
}

impl fmt::Display for HubGatedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HubGatedCredential(token={}, allowed_official_hosts={:?})",
            self.token, self.allowed_official_hosts
        )
    }
}

/// Query payload for delegated remote hub resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum HubResolveQuery {
    Search {
        query: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    InspectRepo {
        repo_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
        #[serde(default)]
        include_readme: bool,
    },
}

/// Platform-to-Worker delegated remote hub metadata/tree resolution request.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubResolveRequest {
    pub request_id: RequestId,
    pub hub: HubKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_base_url: Option<String>,
    pub query: HubResolveQuery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated_credential: Option<HubGatedCredential>,
    pub timeout_ms: u64,
}

impl fmt::Debug for HubResolveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_endpoint = self.endpoint_base_url.as_deref().map(redact_url);
        f.debug_struct("HubResolveRequest")
            .field("request_id", &self.request_id)
            .field("hub", &self.hub)
            .field("endpoint_base_url", &redacted_endpoint)
            .field("query", &self.query)
            .field("gated_credential", &self.gated_credential)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl fmt::Display for HubResolveRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HubResolveRequest(request_id={}, hub={}, timeout_ms={}",
            self.request_id, self.hub, self.timeout_ms
        )?;
        if let Some(endpoint) = &self.endpoint_base_url {
            write!(f, ", endpoint_base_url={}", redact_url(endpoint))?;
        }
        if let Some(cred) = &self.gated_credential {
            write!(f, ", gated_credential={cred}")?;
        }
        f.write_str(")")
    }
}

/// Tiered file integrity checksum covering LFS/ModelScope SHA-256 and HF non-LFS Git blob SHA-1.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileChecksum {
    Sha256 { sha256: String },
    GitBlobSha1 { oid: String, size: u64 },
}

/// Single file entry returned from remote hub repository inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFileEntry {
    pub path: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<FileChecksum>,
    #[serde(default)]
    pub lfs: bool,
}

/// Summary metadata and optional file tree for a remote hub repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubRepoSummary {
    pub repo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
    #[serde(default)]
    pub gated: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloads: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub likes: Option<u64>,
    #[serde(default)]
    pub files: Vec<HubFileEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readme_markdown: Option<String>,
}

/// Result payload of a delegated remote hub resolution request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HubResolveOutcome {
    Ok {
        #[serde(default)]
        repos: Vec<HubRepoSummary>,
    },
    Err {
        error: TaskError,
    },
}

/// Worker-to-Platform response for [`HubResolveRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubResolveResponse {
    pub request_id: RequestId,
    pub outcome: HubResolveOutcome,
}

/// Mirror routing preference for worker-side model downloads.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MirrorPreference {
    #[default]
    Auto,
    PreferCn,
    PreferGlobal,
}

/// Candidate download mirror endpoint considered during mirror probing and failover.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorCandidate {
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub official: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapped_repo_id: Option<String>,
}

impl fmt::Debug for MirrorCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MirrorCandidate")
            .field("name", &self.name)
            .field("base_url", &redact_url(&self.base_url))
            .field("official", &self.official)
            .field("mapped_repo_id", &self.mapped_repo_id)
            .finish()
    }
}

/// Single component file specification inside a [`ModelDownloadStart`] job.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadFile {
    pub file_key: String,
    pub size_bytes: u64,
    pub checksum: FileChecksum,
    #[serde(default)]
    pub candidate_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_path: Option<String>,
}

impl fmt::Debug for ModelDownloadFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelDownloadFile")
            .field("file_key", &self.file_key)
            .field("size_bytes", &self.size_bytes)
            .field("checksum", &self.checksum)
            .field(
                "candidate_urls",
                &RedactedUrlListDebug(&self.candidate_urls),
            )
            .field("hub_path", &self.hub_path)
            .finish()
    }
}

/// Platform-to-Worker command to start a long-lived resumable model download job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadStart {
    pub job_id: JobId,
    pub engine_id: WorkerEngineId,
    pub worker_model_id: WorkerModelId,
    #[serde(default)]
    pub files: Vec<ModelDownloadFile>,
    #[serde(default)]
    pub mirror_preference: MirrorPreference,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_mirrors: Vec<MirrorCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated_credential: Option<HubGatedCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_metadata: Option<ModelSourceMetadata>,
}

impl fmt::Display for ModelDownloadStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ModelDownloadStart(job_id={}, engine_id={}, worker_model_id={}, files={}",
            self.job_id,
            self.engine_id,
            self.worker_model_id,
            self.files.len()
        )?;
        if let Some(cred) = &self.gated_credential {
            write!(f, ", gated_credential={cred}")?;
        }
        f.write_str(")")
    }
}

/// Platform-to-Worker command to pause a running model download while retaining staging data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadPause {
    pub job_id: JobId,
}

/// Platform-to-Worker command to resume a paused model download from retained staging checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadResume {
    pub job_id: JobId,
}

/// Platform-to-Worker command to cancel a model download job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadCancel {
    pub job_id: JobId,
    #[serde(default = "default_true")]
    pub cleanup_staging: bool,
}

/// Execution stage reported by [`ModelDownloadProgress`] and [`ActiveDownloadJobSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelDownloadStage {
    Preflight,
    ProbingMirrors,
    Downloading,
    Verifying,
    Committing,
    #[serde(other)]
    Unknown,
}

/// Throttled Worker-to-Platform progress event for an active model download job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadProgress {
    pub job_id: JobId,
    pub stage: ModelDownloadStage,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_mirror: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_files: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_files: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_file: Option<String>,
}

/// Terminal outcome of a long-lived model download job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ModelDownloadOutcome {
    Completed {
        model: Box<WorkerModelSnapshot>,
    },
    Failed {
        error: TaskError,
        #[serde(default)]
        staging_retained: bool,
    },
    Cancelled,
}

/// Worker-to-Platform terminal completion event for a model download job.
///
/// Worker retains the terminal record during the reconnect grace window until
/// Platform confirms receipt with [`ModelDownloadAck`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadFinished {
    pub job_id: JobId,
    pub outcome: ModelDownloadOutcome,
}

/// Platform-to-Worker acknowledgment releasing Worker's retained terminal download job record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDownloadAck {
    pub job_id: JobId,
}

/// Lifecycle state of an active or unacknowledged download job reported on reconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadJobState {
    Running,
    Paused,
    CompletedUnacked,
    FailedUnacked,
    #[serde(other)]
    Unknown,
}

/// Compact reconnect reconciliation summary carried in `Hello.active_download_jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveDownloadJobSnapshot {
    pub job_id: JobId,
    pub engine_id: WorkerEngineId,
    pub worker_model_id: WorkerModelId,
    pub state: DownloadJobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<ModelDownloadStage>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_mirror: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TaskErrorCode;
    use crate::secret::REDACTED_PLACEHOLDER;

    #[test]
    fn hub_kind_wire_strings_roundtrip() {
        let cases = [
            (HubKind::HuggingFace, "huggingface"),
            (HubKind::ModelScope, "modelscope"),
            (HubKind::Custom, "custom"),
        ];
        for (kind, expected) in cases {
            assert_eq!(kind.as_str(), expected);
            assert_eq!(kind.to_string(), expected);
            let encoded = serde_json::to_value(kind).unwrap();
            assert_eq!(encoded, serde_json::json!(expected));
            let decoded: HubKind = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, kind);
        }
    }

    #[test]
    fn hub_gated_credential_allows_exact_official_hosts_only() {
        let cred = HubGatedCredential {
            token: RedactedSecret::new("hf_super_secret_token_9911"),
            allowed_official_hosts: vec![
                "huggingface.co".to_owned(),
                "ModelScope.CN".to_owned(),
                "kelvin.hub.example".to_owned(),
                " bad.example.com ".to_owned(),
                "".to_owned(),
            ],
        };

        // Exact ASCII case-insensitive matches succeed.
        assert!(cred.allows_host("huggingface.co"));
        assert!(cred.allows_host("HUGGINGFACE.CO"));
        assert!(cred.allows_host("HuggingFace.Co"));
        assert!(cred.allows_host("modelscope.cn"));
        assert!(cred.allows_host("MODELSCOPE.CN"));
        assert!(cred.allows_host("KELVIN.HUB.EXAMPLE"));

        // Subdomains, mirrors, spoofed names, ports, schemes, trailing dots, and whitespace are rejected.
        for rejected in [
            "",
            " ",
            " huggingface.co",
            "huggingface.co ",
            "\thuggingface.co",
            "huggingface.co\n",
            "hugging face.co",
            " bad.example.com ",
            "bad.example.com",
            "cdn.huggingface.co",
            "cdn-lfs.huggingface.co",
            "hf-mirror.com",
            "www.modelscope.cn",
            "huggingface.co.evil.com",
            "evil-huggingface.co",
            "huggingface.co:443",
            "https://huggingface.co",
            "huggingface.co.",
            "huggingface.co/repo",
            "user@huggingface.co",
            "huggingface.co\0",
            "huggingface.co\u{00a0}",
            "\u{212a}elvin.hub.example",
        ] {
            assert!(
                !cred.allows_host(rejected),
                "expected allows_host({rejected:?}) to be false"
            );
        }
    }

    #[test]
    fn hub_gated_credential_and_resolve_request_redact_token_in_debug_and_display() {
        let secret = "hf_live_secret_token_do_not_log_8472";
        let cred = HubGatedCredential {
            token: RedactedSecret::new(secret),
            allowed_official_hosts: vec!["huggingface.co".to_owned()],
        };

        let cred_debug = format!("{cred:?}");
        let cred_display = format!("{cred}");
        assert!(
            !cred_debug.contains(secret),
            "Debug leaked token: {cred_debug}"
        );
        assert!(
            !cred_display.contains(secret),
            "Display leaked token: {cred_display}"
        );
        assert!(cred_debug.contains(REDACTED_PLACEHOLDER));
        assert!(cred_display.contains(REDACTED_PLACEHOLDER));

        let req = HubResolveRequest {
            request_id: RequestId::new("req-resolve-01"),
            hub: HubKind::HuggingFace,
            endpoint_base_url: Some("https://huggingface.co".to_owned()),
            query: HubResolveQuery::InspectRepo {
                repo_id: "audio-cpp/audio.cpp-gguf".to_owned(),
                revision: Some("main".to_owned()),
                include_readme: true,
            },
            gated_credential: Some(cred),
            timeout_ms: 15_000,
        };

        let req_debug = format!("{req:?}");
        let req_display = format!("{req}");
        assert!(
            !req_debug.contains(secret),
            "Debug leaked token: {req_debug}"
        );
        assert!(
            !req_display.contains(secret),
            "Display leaked token: {req_display}"
        );
        assert!(req_debug.contains(REDACTED_PLACEHOLDER));
        assert!(req_display.contains(REDACTED_PLACEHOLDER));
    }

    #[test]
    fn model_download_types_redact_url_credentials_and_queries_in_debug_and_display() {
        let ep_user = "ep_user_secret";
        let ep_pass = "ep_pass_secret";
        let ep_sig = "ep_sig_secret";
        let ep_tok = "ep_tok_secret";
        let req = HubResolveRequest {
            request_id: RequestId::new("req-url-redact"),
            hub: HubKind::Custom,
            endpoint_base_url: Some(format!(
                "https://{ep_user}:{ep_pass}@hub.internal:8443/v1?sig={ep_sig}&token={ep_tok}"
            )),
            query: HubResolveQuery::Search {
                query: "kokoro".to_owned(),
                tags: vec![],
                limit: None,
            },
            gated_credential: None,
            timeout_ms: 5_000,
        };
        let req_dbg = format!("{req:?}");
        let req_disp = format!("{req}");
        for secret in [ep_user, ep_pass, ep_sig, ep_tok] {
            assert!(
                !req_dbg.contains(secret),
                "HubResolveRequest Debug leaked {secret}: {req_dbg}"
            );
            assert!(
                !req_disp.contains(secret),
                "HubResolveRequest Display leaked {secret}: {req_disp}"
            );
        }
        assert!(req_dbg.contains(REDACTED_PLACEHOLDER));

        let m_user = "mirror_user_secret";
        let m_pass = "mirror_pass_secret";
        let m_sig = "mirror_sig_secret";
        let mirror = MirrorCandidate {
            name: "private-mirror".to_owned(),
            base_url: format!(
                "https://{m_user}:{m_pass}@mirror.internal/hf?sig={m_sig}&token=mtok"
            ),
            official: false,
            mapped_repo_id: None,
        };
        let mirror_dbg = format!("{mirror:?}");
        for secret in [m_user, m_pass, m_sig, "mtok"] {
            assert!(
                !mirror_dbg.contains(secret),
                "MirrorCandidate Debug leaked {secret}: {mirror_dbg}"
            );
        }
        assert!(mirror_dbg.contains(REDACTED_PLACEHOLDER));

        let f_user = "file_user_secret";
        let f_pass = "file_pass_secret";
        let f_sig = "file_sig_secret";
        let file = ModelDownloadFile {
            file_key: "weights".to_owned(),
            size_bytes: 1024,
            checksum: FileChecksum::Sha256 {
                sha256: "a".repeat(64),
            },
            candidate_urls: vec![format!(
                "https://{f_user}:{f_pass}@cdn.internal/model.gguf?sig={f_sig}&token=ftok"
            )],
            hub_path: Some("model.gguf".to_owned()),
        };
        let file_dbg = format!("{file:?}");
        for secret in [f_user, f_pass, f_sig, "ftok"] {
            assert!(
                !file_dbg.contains(secret),
                "ModelDownloadFile Debug leaked {secret}: {file_dbg}"
            );
        }
        assert!(file_dbg.contains(REDACTED_PLACEHOLDER));
    }

    #[test]
    fn file_checksum_and_hub_resolve_roundtrip_and_forward_compat() {
        let sha = FileChecksum::Sha256 {
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
        };
        let sha_json = serde_json::to_value(&sha).unwrap();
        assert_eq!(sha_json["kind"], "sha256");
        assert_eq!(
            serde_json::from_value::<FileChecksum>(sha_json).unwrap(),
            sha
        );

        let git_blob = FileChecksum::GitBlobSha1 {
            oid: "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".to_owned(),
            size: 1_024,
        };
        let git_json = serde_json::to_value(&git_blob).unwrap();
        assert_eq!(git_json["kind"], "git_blob_sha1");
        assert_eq!(git_json["size"], 1_024);
        assert_eq!(
            serde_json::from_value::<FileChecksum>(git_json).unwrap(),
            git_blob
        );

        let search_req = HubResolveRequest {
            request_id: RequestId::new("req-search-1"),
            hub: HubKind::ModelScope,
            endpoint_base_url: None,
            query: HubResolveQuery::Search {
                query: "kokoro".to_owned(),
                tags: vec!["tts".to_owned(), "gguf".to_owned()],
                limit: Some(20),
            },
            gated_credential: None,
            timeout_ms: 10_000,
        };
        let search_json = serde_json::to_value(&search_req).unwrap();
        assert_eq!(search_json["hub"], "modelscope");
        assert_eq!(search_json["query"]["mode"], "search");
        assert!(search_json.get("endpoint_base_url").is_none());
        assert!(search_json.get("gated_credential").is_none());
        assert_eq!(
            serde_json::from_value::<HubResolveRequest>(search_json).unwrap(),
            search_req
        );

        // Forward-compat: unknown fields and omitted defaults deserialize cleanly.
        let minimal_search_req: HubResolveRequest = serde_json::from_value(serde_json::json!({
            "request_id": "req-search-min",
            "hub": "huggingface",
            "query": {
                "mode": "search",
                "query": "whisper",
                "future_filter": true
            },
            "timeout_ms": 5000,
            "future_top_level": "ignored"
        }))
        .unwrap();
        assert_eq!(
            minimal_search_req.query,
            HubResolveQuery::Search {
                query: "whisper".to_owned(),
                tags: vec![],
                limit: None,
            }
        );

        let inspect_req = HubResolveRequest {
            request_id: RequestId::new("req-inspect-full"),
            hub: HubKind::HuggingFace,
            endpoint_base_url: Some("https://huggingface.co".to_owned()),
            query: HubResolveQuery::InspectRepo {
                repo_id: "audio-cpp/audio.cpp-gguf".to_owned(),
                revision: Some("main".to_owned()),
                include_readme: true,
            },
            gated_credential: None,
            timeout_ms: 15_000,
        };
        let inspect_json = serde_json::to_value(&inspect_req).unwrap();
        assert_eq!(inspect_json["query"]["mode"], "inspect_repo");
        assert_eq!(inspect_json["query"]["include_readme"], true);
        assert_eq!(
            serde_json::from_value::<HubResolveRequest>(inspect_json).unwrap(),
            inspect_req
        );

        let minimal_inspect: HubResolveQuery = serde_json::from_value(serde_json::json!({
            "mode": "inspect_repo",
            "repo_id": "owner/repo",
            "future_depth": 2
        }))
        .unwrap();
        assert_eq!(
            minimal_inspect,
            HubResolveQuery::InspectRepo {
                repo_id: "owner/repo".to_owned(),
                revision: None,
                include_readme: false,
            }
        );

        let minimal_repo: HubRepoSummary = serde_json::from_value(serde_json::json!({
            "repo_id": "owner/repo",
            "files": [
                {
                    "path": "README.md",
                    "size_bytes": 42,
                    "future_mime": "text/markdown"
                }
            ],
            "future_card_meta": {}
        }))
        .unwrap();
        assert!(!minimal_repo.gated);
        assert!(minimal_repo.tags.is_empty());
        assert_eq!(minimal_repo.files.len(), 1);
        assert!(!minimal_repo.files[0].lfs);
        assert!(minimal_repo.files[0].checksum.is_none());

        let ok_resp = HubResolveResponse {
            request_id: RequestId::new("req-inspect-1"),
            outcome: HubResolveOutcome::Ok {
                repos: vec![HubRepoSummary {
                    repo_id: "audio-cpp/audio.cpp-gguf".to_owned(),
                    revision: Some("main".to_owned()),
                    license_id: Some("Apache-2.0".to_owned()),
                    gated: false,
                    tags: vec!["audio".to_owned()],
                    downloads: Some(12_345),
                    likes: Some(678),
                    files: vec![
                        HubFileEntry {
                            path: "kokoro-q8_0.gguf".to_owned(),
                            size_bytes: 98_765_432,
                            checksum: Some(sha),
                            lfs: true,
                        },
                        HubFileEntry {
                            path: "config.json".to_owned(),
                            size_bytes: 1_024,
                            checksum: Some(git_blob),
                            lfs: false,
                        },
                    ],
                    readme_markdown: Some("# Audio models".to_owned()),
                }],
            },
        };
        let ok_json = serde_json::to_value(&ok_resp).unwrap();
        assert_eq!(ok_json["outcome"]["status"], "ok");
        assert_eq!(
            serde_json::from_value::<HubResolveResponse>(ok_json).unwrap(),
            ok_resp
        );

        let err_resp = HubResolveResponse {
            request_id: RequestId::new("req-inspect-err"),
            outcome: HubResolveOutcome::Err {
                error: TaskError::new(TaskErrorCode::TransferFailed, "upstream 502"),
            },
        };
        let err_json = serde_json::to_value(&err_resp).unwrap();
        assert_eq!(err_json["outcome"]["status"], "err");
        assert_eq!(
            serde_json::from_value::<HubResolveResponse>(err_json).unwrap(),
            err_resp
        );
    }

    #[test]
    fn mirror_preference_stage_and_job_state_roundtrip_and_unknown_fallback() {
        assert_eq!(MirrorPreference::default(), MirrorPreference::Auto);
        for (pref, wire) in [
            (MirrorPreference::Auto, "auto"),
            (MirrorPreference::PreferCn, "prefer_cn"),
            (MirrorPreference::PreferGlobal, "prefer_global"),
        ] {
            let encoded = serde_json::to_value(pref).unwrap();
            assert_eq!(encoded, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<MirrorPreference>(encoded).unwrap(),
                pref
            );
        }

        for (stage, wire) in [
            (ModelDownloadStage::Preflight, "preflight"),
            (ModelDownloadStage::ProbingMirrors, "probing_mirrors"),
            (ModelDownloadStage::Downloading, "downloading"),
            (ModelDownloadStage::Verifying, "verifying"),
            (ModelDownloadStage::Committing, "committing"),
            (ModelDownloadStage::Unknown, "unknown"),
        ] {
            let encoded = serde_json::to_value(stage).unwrap();
            assert_eq!(encoded, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<ModelDownloadStage>(encoded).unwrap(),
                stage
            );
        }
        assert_eq!(
            serde_json::from_value::<ModelDownloadStage>(serde_json::json!("unpacking_future"))
                .unwrap(),
            ModelDownloadStage::Unknown
        );

        for (state, wire) in [
            (DownloadJobState::Running, "running"),
            (DownloadJobState::Paused, "paused"),
            (DownloadJobState::CompletedUnacked, "completed_unacked"),
            (DownloadJobState::FailedUnacked, "failed_unacked"),
            (DownloadJobState::Unknown, "unknown"),
        ] {
            let encoded = serde_json::to_value(state).unwrap();
            assert_eq!(encoded, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<DownloadJobState>(encoded).unwrap(),
                state
            );
        }
        assert_eq!(
            serde_json::from_value::<DownloadJobState>(serde_json::json!("queued_future")).unwrap(),
            DownloadJobState::Unknown
        );
    }

    #[test]
    fn model_download_start_control_and_redaction() {
        use crate::ids::{JobId, WorkerEngineId, WorkerModelId};
        use crate::snapshot::{ModelLicenseClass, ModelSourceKind, ModelSourceMetadata};

        let secret = "hf_download_secret_token_never_expose_5521";
        let start = ModelDownloadStart {
            job_id: JobId::new("job-dl-01"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            files: vec![
                ModelDownloadFile {
                    file_key: "weights".to_owned(),
                    size_bytes: 95_000_000,
                    checksum: FileChecksum::Sha256 {
                        sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                            .to_owned(),
                    },
                    candidate_urls: vec![
                        "https://huggingface.co/audio-cpp/audio.cpp-gguf/resolve/main/kokoro.gguf"
                            .to_owned(),
                    ],
                    hub_path: Some("kokoro.gguf".to_owned()),
                },
                ModelDownloadFile {
                    file_key: "config".to_owned(),
                    size_bytes: 512,
                    checksum: FileChecksum::GitBlobSha1 {
                        oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                        size: 512,
                    },
                    candidate_urls: vec![],
                    hub_path: Some("config.json".to_owned()),
                },
            ],
            mirror_preference: MirrorPreference::PreferCn,
            candidate_mirrors: vec![
                MirrorCandidate {
                    name: "hf-mirror".to_owned(),
                    base_url: "https://hf-mirror.com".to_owned(),
                    official: false,
                    mapped_repo_id: None,
                },
                MirrorCandidate {
                    name: "modelscope".to_owned(),
                    base_url: "https://modelscope.cn".to_owned(),
                    official: true,
                    mapped_repo_id: Some("HereIsMark/audio.cpp-gguf".to_owned()),
                },
            ],
            concurrency: Some(4),
            max_download_bytes_per_sec: Some(25_000_000),
            gated_credential: Some(HubGatedCredential {
                token: RedactedSecret::new(secret),
                allowed_official_hosts: vec!["huggingface.co".to_owned()],
            }),
            source_metadata: Some(ModelSourceMetadata {
                source_kind: ModelSourceKind::HuggingFace,
                source_repo: Some("audio-cpp/audio.cpp-gguf".to_owned()),
                source_revision: Some("main".to_owned()),
                license_id: Some("Apache-2.0".to_owned()),
                license_class: Some(ModelLicenseClass::CommercialAllowed),
                gated: true,
                manifest_digest: None,
            }),
        };

        let start_debug = format!("{start:?}");
        let start_display = format!("{start}");
        assert!(
            !start_debug.contains(secret),
            "ModelDownloadStart Debug leaked token: {start_debug}"
        );
        assert!(
            !start_display.contains(secret),
            "ModelDownloadStart Display leaked token: {start_display}"
        );
        assert!(start_debug.contains(REDACTED_PLACEHOLDER));
        assert!(start_display.contains(REDACTED_PLACEHOLDER));

        let start_json = serde_json::to_value(&start).unwrap();
        assert_eq!(start_json["mirror_preference"], "prefer_cn");
        assert_eq!(
            serde_json::from_value::<ModelDownloadStart>(start_json).unwrap(),
            start
        );

        // Minimal ModelDownloadStart defaults mirror_preference to Auto and ignores unknown fields.
        let minimal_start: ModelDownloadStart = serde_json::from_value(serde_json::json!({
            "job_id": "job-dl-min",
            "engine_id": "audio.cpp",
            "worker_model_id": "hf/org/repo@q4",
            "files": [],
            "future_download_hint": 42
        }))
        .unwrap();
        assert_eq!(minimal_start.mirror_preference, MirrorPreference::Auto);
        assert!(minimal_start.candidate_mirrors.is_empty());
        assert!(minimal_start.gated_credential.is_none());

        // Pause / Resume / Cancel (with cleanup_staging defaulting to true).
        let pause = ModelDownloadPause {
            job_id: JobId::new("job-dl-01"),
        };
        assert_eq!(
            serde_json::from_value::<ModelDownloadPause>(serde_json::to_value(&pause).unwrap())
                .unwrap(),
            pause
        );

        let resume = ModelDownloadResume {
            job_id: JobId::new("job-dl-01"),
        };
        assert_eq!(
            serde_json::from_value::<ModelDownloadResume>(serde_json::to_value(&resume).unwrap())
                .unwrap(),
            resume
        );

        let cancel_default: ModelDownloadCancel = serde_json::from_value(serde_json::json!({
            "job_id": "job-dl-01",
            "unknown_field": true
        }))
        .unwrap();
        assert!(cancel_default.cleanup_staging);

        let cancel_keep = ModelDownloadCancel {
            job_id: JobId::new("job-dl-01"),
            cleanup_staging: false,
        };
        let cancel_json = serde_json::to_value(&cancel_keep).unwrap();
        assert_eq!(cancel_json["cleanup_staging"], false);
        assert_eq!(
            serde_json::from_value::<ModelDownloadCancel>(cancel_json).unwrap(),
            cancel_keep
        );
    }

    #[test]
    fn model_download_progress_finished_and_active_snapshot_roundtrip() {
        use crate::ids::{JobId, WorkerEngineId, WorkerModelId};
        use crate::snapshot::{
            ModelCapabilityMetadata, ModelInstallState, ModelPurposeKind, WorkerModelSnapshot,
        };

        let progress = ModelDownloadProgress {
            job_id: JobId::new("job-dl-01"),
            stage: ModelDownloadStage::Downloading,
            downloaded_bytes: 40_000_000,
            total_bytes: 95_000_512,
            bytes_per_sec: Some(12_500_000),
            selected_mirror: Some("hf-mirror".to_owned()),
            completed_files: Some(1),
            total_files: Some(2),
            current_file: Some("kokoro.gguf".to_owned()),
        };
        let progress_json = serde_json::to_value(&progress).unwrap();
        assert_eq!(progress_json["stage"], "downloading");
        assert_eq!(
            serde_json::from_value::<ModelDownloadProgress>(progress_json).unwrap(),
            progress
        );

        let snapshot = WorkerModelSnapshot {
            engine_id: WorkerEngineId::new("audio.cpp"),
            model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            install_state: ModelInstallState::Ready,
            capabilities: ModelCapabilityMetadata {
                supported_purposes: vec![ModelPurposeKind::AudioSpeech],
                supports_streaming: true,
                ..ModelCapabilityMetadata::default()
            },
            disk_bytes: 95_000_512,
            shared_blob_bytes: Some(10_000_000),
            source: None,
        };

        let completed = ModelDownloadFinished {
            job_id: JobId::new("job-dl-01"),
            outcome: ModelDownloadOutcome::Completed {
                model: Box::new(snapshot),
            },
        };
        let completed_json = serde_json::to_value(&completed).unwrap();
        assert_eq!(completed_json["outcome"]["status"], "completed");
        assert_eq!(
            serde_json::from_value::<ModelDownloadFinished>(completed_json).unwrap(),
            completed
        );

        let failed = ModelDownloadFinished {
            job_id: JobId::new("job-dl-02"),
            outcome: ModelDownloadOutcome::Failed {
                error: TaskError::new(TaskErrorCode::TransferFailed, "checksum mismatch"),
                staging_retained: true,
            },
        };
        let failed_json = serde_json::to_value(&failed).unwrap();
        assert_eq!(failed_json["outcome"]["status"], "failed");
        assert_eq!(failed_json["outcome"]["staging_retained"], true);
        assert_eq!(
            serde_json::from_value::<ModelDownloadFinished>(failed_json).unwrap(),
            failed
        );

        let failed_default_staging: ModelDownloadFinished =
            serde_json::from_value(serde_json::json!({
                "job_id": "job-dl-02-min",
                "outcome": {
                    "status": "failed",
                    "error": {
                        "code": "execution_failed",
                        "message": "disk full"
                    },
                    "future_hint": 1
                }
            }))
            .unwrap();
        assert_eq!(
            failed_default_staging.outcome,
            ModelDownloadOutcome::Failed {
                error: TaskError {
                    code: TaskErrorCode::ExecutionFailed,
                    category: None,
                    message: "disk full".to_owned(),
                    details: None,
                    retry_after_ms: None,
                },
                staging_retained: false,
            }
        );

        let cancelled = ModelDownloadFinished {
            job_id: JobId::new("job-dl-03"),
            outcome: ModelDownloadOutcome::Cancelled,
        };
        let cancelled_json = serde_json::to_value(&cancelled).unwrap();
        assert_eq!(cancelled_json["outcome"]["status"], "cancelled");
        assert_eq!(
            serde_json::from_value::<ModelDownloadFinished>(cancelled_json).unwrap(),
            cancelled
        );

        let active = ActiveDownloadJobSnapshot {
            job_id: JobId::new("job-dl-01"),
            engine_id: WorkerEngineId::new("audio.cpp"),
            worker_model_id: WorkerModelId::new("audiocpp/kokoro_82m_q8_0"),
            state: DownloadJobState::Running,
            stage: Some(ModelDownloadStage::Verifying),
            downloaded_bytes: 95_000_512,
            total_bytes: 95_000_512,
            selected_mirror: Some("modelscope".to_owned()),
        };
        let active_json = serde_json::to_value(&active).unwrap();
        assert_eq!(active_json["state"], "running");
        assert_eq!(active_json["stage"], "verifying");
        assert_eq!(
            serde_json::from_value::<ActiveDownloadJobSnapshot>(active_json).unwrap(),
            active
        );

        // Forward-compat with unknown future stage/state & extra fields.
        let future_active: ActiveDownloadJobSnapshot = serde_json::from_value(serde_json::json!({
            "job_id": "job-dl-future",
            "engine_id": "audio.cpp",
            "worker_model_id": "hf/org/model@v2",
            "state": "post_processing_future",
            "stage": "repacking_future",
            "downloaded_bytes": 100,
            "total_bytes": 200,
            "extra_reconnect_meta": "ignored"
        }))
        .unwrap();
        assert_eq!(future_active.state, DownloadJobState::Unknown);
        assert_eq!(future_active.stage, Some(ModelDownloadStage::Unknown));
        assert!(future_active.selected_mirror.is_none());

        let ack = ModelDownloadAck {
            job_id: JobId::new("job-dl-01"),
        };
        let ack_json = serde_json::to_value(&ack).unwrap();
        assert_eq!(ack_json, serde_json::json!({ "job_id": "job-dl-01" }));
        assert_eq!(
            serde_json::from_value::<ModelDownloadAck>(ack_json).unwrap(),
            ack
        );
    }
}
