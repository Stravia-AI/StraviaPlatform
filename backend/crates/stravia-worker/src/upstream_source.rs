//! Neutral upstream engine release & remote model hub source seam.
//!
//! Community Edition connects directly to upstream GitHub (`audio.cpp`, `llama.cpp`)
//! and remote model hubs (Hugging Face / HF-Mirror / ModelScope) with short
//! in-memory TTL caching (15 minutes). Commercial editions can mount an
//! accelerated source implementation via [`crate::GatewayExtensions`] without
//! modifying CE code.

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use flate2::read::GzDecoder;
use futures::stream::{self, StreamExt as _, TryStreamExt as _};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stravia_worker_contract::llama_builds::{LLAMA_ASSETS, LLAMA_BUILD, LLAMA_RELEASE, LlamaAsset};
use stravia_worker_contract::{
    COMPONENT_ID_ENGINE_AUDIO, COMPONENT_ID_ENGINE_LLAMA, ENGINE_ID_AUDIO_CPP, ENGINE_ID_LLAMA_CPP,
    FileChecksum, HubFileEntry, HubKind, HubRepoSummary, HubResolveQuery,
};

use crate::EngineSpecSourceKind;

pub const DEFAULT_UPSTREAM_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_UPSTREAM_CACHE_ENTRIES: usize = 256;
const DEFAULT_UPDATER_BASE_URL: &str = "https://updater.stravia.cn";
const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const DEFAULT_GITHUB_RAW_BASE: &str = "https://raw.githubusercontent.com";
const AUDIO_CPP_GITHUB_REPO: &str = "0xShug0/audio.cpp";
const LLAMA_RELEASES_URL: &str = "https://github.com/ggml-org/llama.cpp/releases";
const DEFAULT_HF_BASE: &str = "https://huggingface.co";
const DEFAULT_MODELSCOPE_BASE: &str = "https://modelscope.cn";
const SPEC_FETCH_CONCURRENCY: usize = 16;
const HUB_ENRICH_CONCURRENCY: usize = 8;
const MAX_FALLBACK_ENRICH_REPOS: usize = 16;

/// Single release asset parsed from an upstream engine release (e.g. `audio-<tag>-lib-...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamReleaseAsset {
    pub name: String,
    pub download_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default)]
    pub is_companion: bool,
}

impl UpstreamReleaseAsset {
    /// Resolve the certified llama.cpp archive identity, including its platform and digest.
    /// An alternative upstream transport may change the URL, never the artifact metadata.
    pub fn certified_llama_asset(&self) -> Option<&'static LlamaAsset> {
        LLAMA_ASSETS.iter().find(|asset| {
            self.name == asset.name
                && self.sha256.as_deref() == Some(asset.sha256)
                && self.size_bytes == Some(asset.size_bytes)
                && self.os.as_deref() == Some(asset.os)
                && self.arch.as_deref() == Some(asset.arch)
                && self.variant.as_deref() == Some(asset.variant)
                && self.is_companion == asset.companion
                && !self.download_url.is_empty()
        })
    }

    /// CUDA toolkit version from the certified build or audio archive name, if any.
    pub fn cuda_version(&self) -> Option<String> {
        parse_audio_cpp_asset_name(&self.name)
            .and_then(|p| p.cuda_version)
            .or_else(|| self.certified_llama_asset()?.cuda.map(str::to_owned))
    }

    /// Whether this asset is marked `-portable` (e.g. runtime CPU dispatch across x86_64 levels).
    pub fn is_portable(&self) -> bool {
        parse_audio_cpp_asset_name(&self.name).is_some_and(|p| p.portable)
    }
}

/// Upstream engine release metadata returned by [`WorkerEngineUpstreamSource::fetch_release`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamEngineRelease {
    pub engine_id: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    pub source_kind: EngineSpecSourceKind,
    #[serde(default)]
    pub assets: Vec<UpstreamReleaseAsset>,
}

impl UpstreamEngineRelease {
    /// Resolve the tested stable release to its binary build without a network lookup.
    /// Only the certified release and build tags are valid explicit version selectors.
    pub fn llama_cpp(version: Option<&str>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            matches!(version, None | Some(LLAMA_RELEASE | LLAMA_BUILD)),
            "unsupported llama.cpp build; select {LLAMA_RELEASE} ({LLAMA_BUILD})"
        );
        Ok(Self {
            engine_id: ENGINE_ID_LLAMA_CPP.to_owned(),
            tag: LLAMA_BUILD.to_owned(),
            published_at: None,
            html_url: Some(format!("{LLAMA_RELEASES_URL}/tag/{LLAMA_RELEASE}")),
            source_kind: EngineSpecSourceKind::GithubUpstream,
            assets: LLAMA_ASSETS
                .iter()
                .map(|asset| UpstreamReleaseAsset {
                    name: asset.name.to_owned(),
                    download_url: format!(
                        "{LLAMA_RELEASES_URL}/download/{LLAMA_BUILD}/{}",
                        asset.name
                    ),
                    sha256: Some(asset.sha256.to_owned()),
                    size_bytes: Some(asset.size_bytes),
                    os: Some(asset.os.to_owned()),
                    arch: Some(asset.arch.to_owned()),
                    variant: Some(asset.variant.to_owned()),
                    is_companion: asset.companion,
                })
                .collect(),
        })
    }
}

/// Aggregated `model_specs/*.json` and `docs/model_licenses.md` bundle for an engine tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamEngineSpecsBundle {
    pub engine_id: String,
    pub engine_tag: String,
    pub specs_json: serde_json::Value,
    pub licenses_json: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    pub source_kind: EngineSpecSourceKind,
}

/// CE-neutral extension seam providing upstream engine releases, `model_specs` bundles,
/// edition component whitelists, and remote hub metadata resolution.
#[async_trait]
pub trait WorkerEngineUpstreamSource: Send + Sync {
    /// Component IDs exposed in the current edition.
    /// CE exposes upstream engines only, not signed application components.
    fn allowed_component_ids(&self) -> Vec<String> {
        vec![
            COMPONENT_ID_ENGINE_AUDIO.to_owned(),
            COMPONENT_ID_ENGINE_LLAMA.to_owned(),
        ]
    }

    /// Provenance source kind reported in metadata views.
    fn source_kind(&self) -> EngineSpecSourceKind {
        EngineSpecSourceKind::GithubUpstream
    }

    /// Fetch the latest (or specific `version` tag) upstream release metadata for an engine.
    async fn fetch_release(
        &self,
        engine_id: &str,
        version: Option<&str>,
    ) -> anyhow::Result<UpstreamEngineRelease>;

    /// Resolve the latest published catalog tag for an engine (lightweight index lookup,
    /// falling back to `fetch_release(engine_id, None)`).
    async fn fetch_latest_catalog_tag(&self, engine_id: &str) -> anyhow::Result<Option<String>> {
        if engine_id == ENGINE_ID_LLAMA_CPP {
            return Ok(None);
        }
        let release = self.fetch_release(engine_id, None).await?;
        Ok(Some(release.tag))
    }

    /// Fetch `model_specs/*.json` and `docs/model_licenses.md` for `(engine_id, engine_tag)`.
    /// Returns `Ok(None)` when `if_none_match` matches upstream (HTTP 304).
    async fn fetch_engine_specs(
        &self,
        engine_id: &str,
        engine_tag: &str,
        if_none_match: Option<&str>,
    ) -> anyhow::Result<Option<UpstreamEngineSpecsBundle>>;

    /// Resolve a remote model hub search or repository inspection request directly from Platform.
    async fn resolve_hub(
        &self,
        hub: HubKind,
        endpoint_base_url: Option<&str>,
        query: &HubResolveQuery,
        gated_token: Option<&str>,
    ) -> anyhow::Result<Vec<HubRepoSummary>>;
}

#[derive(Debug, Clone)]
struct TimedCacheEntry<T> {
    value: T,
    expires_at: Instant,
}

fn insert_bounded_cache<T>(
    cache: &mut HashMap<String, TimedCacheEntry<T>>,
    key: String,
    value: T,
    ttl: Duration,
) {
    let now = Instant::now();
    if cache.len() >= MAX_UPSTREAM_CACHE_ENTRIES && !cache.contains_key(&key) {
        cache.retain(|_, entry| entry.expires_at > now);
        while cache.len() >= MAX_UPSTREAM_CACHE_ENTRIES {
            let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.remove(&oldest_key);
        }
    }
    cache.insert(
        key,
        TimedCacheEntry {
            value,
            expires_at: now + ttl,
        },
    );
}

fn hub_token_fingerprint(gated_token: Option<&str>) -> String {
    match gated_token {
        None => "anon".to_owned(),
        Some(token) => {
            let digest = Sha256::digest(token.as_bytes());
            let mut hex = String::with_capacity(digest.len() * 2);
            for byte in digest {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{byte:02x}");
            }
            hex
        }
    }
}

/// Default upstream source: prefers the public enriched updater catalog snapshot
/// (`/api/v1/worker-catalog/...`, zero-license, gzip + ETag) and seamlessly falls back
/// to concurrent direct GitHub (`0xShug0/audio.cpp`) + remote model hub resolution.
pub struct GitHubAudioCppSource {
    http_client: reqwest::Client,
    updater_base_url: Option<String>,
    github_api_base: String,
    github_raw_base: String,
    hf_base_url: String,
    modelscope_base_url: String,
    cache_ttl: Duration,
    release_cache: Arc<Mutex<HashMap<String, TimedCacheEntry<UpstreamEngineRelease>>>>,
    hub_cache: Arc<Mutex<HashMap<String, TimedCacheEntry<Vec<HubRepoSummary>>>>>,
}

impl GitHubAudioCppSource {
    pub fn new(http_client: reqwest::Client) -> Self {
        Self::with_updater_base_url(http_client, None)
    }

    /// Construct using an optional custom updater base URL (`None` defaults to the
    /// public `https://updater.stravia.cn` catalog service; an empty string disables it).
    pub fn with_updater_base_url(
        http_client: reqwest::Client,
        updater_base_url: Option<String>,
    ) -> Self {
        let resolved_updater = match updater_base_url {
            None => Some(DEFAULT_UPDATER_BASE_URL.to_owned()),
            Some(raw) => {
                let trimmed = raw.trim().trim_end_matches('/');
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };
        Self {
            http_client,
            updater_base_url: resolved_updater,
            github_api_base: DEFAULT_GITHUB_API_BASE.to_owned(),
            github_raw_base: DEFAULT_GITHUB_RAW_BASE.to_owned(),
            hf_base_url: DEFAULT_HF_BASE.to_owned(),
            modelscope_base_url: DEFAULT_MODELSCOPE_BASE.to_owned(),
            cache_ttl: DEFAULT_UPSTREAM_CACHE_TTL,
            release_cache: Arc::new(Mutex::new(HashMap::new())),
            hub_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Test-only constructor allowing mock local HTTP servers for GitHub / HF / ModelScope.
    pub fn with_base_urls(
        http_client: reqwest::Client,
        github_api_base: impl Into<String>,
        github_raw_base: impl Into<String>,
        hf_base_url: impl Into<String>,
        modelscope_base_url: impl Into<String>,
    ) -> Self {
        Self {
            http_client,
            updater_base_url: None,
            github_api_base: github_api_base.into().trim_end_matches('/').to_owned(),
            github_raw_base: github_raw_base.into().trim_end_matches('/').to_owned(),
            hf_base_url: hf_base_url.into().trim_end_matches('/').to_owned(),
            modelscope_base_url: modelscope_base_url.into().trim_end_matches('/').to_owned(),
            cache_ttl: DEFAULT_UPSTREAM_CACHE_TTL,
            release_cache: Arc::new(Mutex::new(HashMap::new())),
            hub_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Attach or override the public updater catalog base URL (useful for fixture tests).
    pub fn with_updater_url(mut self, updater_base_url: impl Into<String>) -> Self {
        let trimmed = updater_base_url
            .into()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        self.updater_base_url = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        self
    }

    async fn try_fetch_updater_catalog_tag(&self, engine_id: &str) -> Option<String> {
        let base = self.updater_base_url.as_deref()?;
        let url = format!("{base}/api/v1/worker-catalog/index.json");
        let resp = self
            .http_client
            .get(&url)
            .header(reqwest::header::USER_AGENT, "StraviaPlatform/1.0")
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: serde_json::Value = resp.json().await.ok()?;
        body.get("engines")?
            .as_array()?
            .iter()
            .find(|e| e.get("engine_id").and_then(|v| v.as_str()) == Some(engine_id))
            .and_then(|e| e.get("latest_tag"))
            .and_then(|v| v.as_str())
            .filter(|tag| !tag.trim().is_empty())
            .map(ToOwned::to_owned)
    }

    async fn try_fetch_updater_catalog(
        &self,
        engine_id: &str,
        engine_tag: &str,
        if_none_match: Option<&str>,
    ) -> anyhow::Result<Option<UpstreamEngineSpecsBundle>> {
        let Some(base) = self.updater_base_url.as_deref() else {
            anyhow::bail!("updater base url disabled");
        };
        let safe_tag = engine_tag.trim();
        let url = format!("{base}/api/v1/worker-catalog/audio-cpp/{safe_tag}.json");
        let mut req = self
            .http_client
            .get(&url)
            .header(reqwest::header::USER_AGENT, "StraviaPlatform/1.0")
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .timeout(Duration::from_secs(12));
        if let Some(etag) = if_none_match {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = req.send().await?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let is_gzip = resp
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
        let raw_bytes = resp.bytes().await?;
        let plain_bytes = if is_gzip {
            let mut decoder = GzDecoder::new(&raw_bytes[..]);
            let mut out = Vec::new();
            decoder.read_to_end(&mut out)?;
            out
        } else {
            raw_bytes.to_vec()
        };
        let payload: serde_json::Value = serde_json::from_slice(&plain_bytes)?;

        let resolved_tag = payload
            .get("tag")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(engine_tag)
            .to_owned();
        let published_at = payload
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let mut specs = Vec::new();
        if let Some(map) = payload.get("model_specs").and_then(|v| v.as_object()) {
            for (filename, spec) in map {
                let mut spec_val = spec.clone();
                if let Some(obj) = spec_val.as_object_mut()
                    && !obj.contains_key("family")
                {
                    let stem = filename
                        .trim_start_matches("model_specs/")
                        .trim_end_matches(".json");
                    obj.insert(
                        "family".to_owned(),
                        serde_json::Value::String(stem.to_owned()),
                    );
                }
                specs.push(spec_val);
            }
        } else if let Some(arr) = payload.get("model_specs").and_then(|v| v.as_array()) {
            specs.extend(arr.iter().cloned());
        }
        anyhow::ensure!(
            !specs.is_empty(),
            "updater worker catalog returned empty model_specs"
        );

        let licenses_json = payload
            .get("model_licenses_md")
            .and_then(|v| v.as_str())
            .map(parse_model_licenses_markdown)
            .unwrap_or_else(|| serde_json::json!({}));
        let hub_repos = payload
            .get("hub_repos")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        let specs_json = serde_json::json!({
            "specs": specs,
            "hub_repos": hub_repos,
            "published_at": published_at,
        });

        Ok(Some(UpstreamEngineSpecsBundle {
            engine_id: engine_id.to_owned(),
            engine_tag: resolved_tag,
            specs_json,
            licenses_json,
            etag,
            source_kind: EngineSpecSourceKind::StraviaUpdater,
        }))
    }

    async fn enrich_hub_repos_direct(
        &self,
        specs: &[serde_json::Value],
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut repo_revisions: BTreeMap<String, String> = BTreeMap::new();
        for spec in specs {
            if let Some(dl) = spec
                .get("package_defaults")
                .and_then(|d| d.get("download"))
                .and_then(|v| v.as_object())
            {
                let kind = dl.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if kind != "unsupported"
                    && let Some(repo) = dl.get("repo").and_then(|v| v.as_str())
                {
                    let rev = dl
                        .get("revision")
                        .and_then(|v| v.as_str())
                        .unwrap_or("main")
                        .to_owned();
                    repo_revisions.entry(repo.to_owned()).or_insert(rev);
                }
            }
            if let Some(pkgs) = spec.get("packages").and_then(|v| v.as_array()) {
                for pkg in pkgs {
                    if let Some(dl) = pkg.get("download").and_then(|v| v.as_object()) {
                        let kind = dl.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if kind != "unsupported"
                            && let Some(repo) = dl.get("repo").and_then(|v| v.as_str())
                        {
                            let rev = dl
                                .get("revision")
                                .and_then(|v| v.as_str())
                                .unwrap_or("main")
                                .to_owned();
                            repo_revisions.entry(repo.to_owned()).or_insert(rev);
                        }
                    }
                }
            }
            if let Some(repo) = spec.get("source_repo").and_then(|v| v.as_str())
                && !repo.trim().is_empty()
            {
                repo_revisions
                    .entry(repo.trim().to_owned())
                    .or_insert_with(|| "main".to_owned());
            }
        }

        // Prioritize the shared audio-cpp mono-repo first, then cap total direct enrichment repos.
        let mut targets: Vec<(String, String)> = Vec::new();
        if let Some(rev) = repo_revisions.remove("audio-cpp/audio.cpp-gguf") {
            targets.push(("audio-cpp/audio.cpp-gguf".to_owned(), rev));
        }
        for (repo, rev) in repo_revisions {
            if targets.len() >= MAX_FALLBACK_ENRICH_REPOS {
                break;
            }
            targets.push((repo, rev));
        }

        let results: Vec<(String, serde_json::Value)> = stream::iter(targets)
            .map(|(repo, rev)| async move {
                let entry = self.fetch_direct_hub_repo_metadata(&repo, &rev).await;
                entry.map(|val| (repo, val))
            })
            .buffer_unordered(HUB_ENRICH_CONCURRENCY)
            .filter_map(|opt| async move { opt })
            .collect()
            .await;

        let mut map = serde_json::Map::new();
        for (repo, val) in results {
            map.insert(repo, val);
        }
        map
    }

    async fn fetch_direct_hub_repo_metadata(
        &self,
        repo: &str,
        revision: &str,
    ) -> Option<serde_json::Value> {
        let mut files_map = serde_json::Map::new();
        let mut modelscope_repo: Option<String> = None;
        let mut created_at: Option<String> = None;
        let mut last_modified: Option<String> = None;
        let mut gated = false;
        let mut license: Option<String> = None;

        // 1. Try ModelScope (`audio-cpp/*` -> same-name mirror, plus HereIsMark fallback for gguf).
        let ms_candidates: Vec<String> = if repo.eq_ignore_ascii_case("audio-cpp/audio.cpp-gguf") {
            vec![
                "audio-cpp/audio.cpp-gguf".to_owned(),
                "HereIsMark/audio.cpp-gguf".to_owned(),
            ]
        } else if repo.starts_with("audio-cpp/") {
            vec![repo.to_owned()]
        } else {
            Vec::new()
        };

        for candidate in ms_candidates {
            if let Ok(summaries) = self
                .resolve_modelscope(
                    &self.modelscope_base_url,
                    &HubResolveQuery::InspectRepo {
                        repo_id: candidate.clone(),
                        revision: None,
                        include_readme: false,
                    },
                    None,
                )
                .await
                && let Some(summary) = summaries.into_iter().next()
                && !summary.files.is_empty()
            {
                modelscope_repo = Some(candidate);
                if license.is_none() {
                    license = summary.license_id;
                }
                for f in summary.files {
                    let (sha256, git_blob_sha1) = match f.checksum {
                        Some(FileChecksum::Sha256 { sha256 }) => (Some(sha256), None),
                        Some(FileChecksum::GitBlobSha1 { oid, .. }) => (None, Some(oid)),
                        None => (None, None),
                    };
                    files_map.insert(
                        f.path,
                        serde_json::json!({
                            "size_bytes": f.size_bytes,
                            "sha256": sha256,
                            "git_blob_sha1": git_blob_sha1,
                            "lfs": f.lfs,
                            "hubs": ["modelscope"],
                        }),
                    );
                }
                break;
            }
        }

        // 2. Try Hugging Face (fast bounded call) to fill missing files and release timestamps.
        if let Ok(summaries) = self
            .resolve_huggingface(
                &self.hf_base_url,
                &HubResolveQuery::InspectRepo {
                    repo_id: repo.to_owned(),
                    revision: Some(revision.to_owned()),
                    include_readme: false,
                },
                None,
            )
            .await
            && let Some(summary) = summaries.into_iter().next()
        {
            gated = summary.gated;
            if license.is_none() {
                license = summary.license_id;
            }
            for f in summary.files {
                let (sha256, git_blob_sha1) = match f.checksum {
                    Some(FileChecksum::Sha256 { sha256 }) => (Some(sha256), None),
                    Some(FileChecksum::GitBlobSha1 { oid, .. }) => (None, Some(oid)),
                    None => (None, None),
                };
                if let Some(existing) = files_map.get_mut(&f.path).and_then(|v| v.as_object_mut()) {
                    if existing
                        .get("size_bytes")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0)
                        == 0
                        && f.size_bytes > 0
                    {
                        existing.insert("size_bytes".to_owned(), serde_json::json!(f.size_bytes));
                    }
                    if existing.get("sha256").is_none_or(|v| v.is_null())
                        && let Some(s) = sha256
                    {
                        existing.insert("sha256".to_owned(), serde_json::json!(s));
                    }
                    if existing.get("git_blob_sha1").is_none_or(|v| v.is_null())
                        && let Some(o) = git_blob_sha1
                    {
                        existing.insert("git_blob_sha1".to_owned(), serde_json::json!(o));
                    }
                    if let Some(hubs) = existing.get_mut("hubs").and_then(|v| v.as_array_mut())
                        && !hubs.iter().any(|h| h.as_str() == Some("huggingface"))
                    {
                        hubs.push(serde_json::json!("huggingface"));
                    }
                } else {
                    files_map.insert(
                        f.path,
                        serde_json::json!({
                            "size_bytes": f.size_bytes,
                            "sha256": sha256,
                            "git_blob_sha1": git_blob_sha1,
                            "lfs": f.lfs,
                            "hubs": ["huggingface"],
                        }),
                    );
                }
            }
        }

        // Also try HF model meta for `createdAt` / `lastModified` when available.
        let meta_url = format!("{}/api/models/{repo}", self.hf_base_url);
        if let Ok(resp) = self
            .http_client
            .get(&meta_url)
            .header(reqwest::header::USER_AGENT, "StraviaPlatform/1.0")
            .timeout(Duration::from_secs(6))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(meta) = resp.json::<serde_json::Value>().await
        {
            created_at = meta
                .get("createdAt")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            last_modified = meta
                .get("lastModified")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
        }

        if files_map.is_empty() && created_at.is_none() && last_modified.is_none() {
            return None;
        }

        Some(serde_json::json!({
            "repo": repo,
            "revision": revision,
            "modelscope_repo": modelscope_repo,
            "created_at": created_at,
            "last_modified": last_modified,
            "gated": gated,
            "license": license,
            "files": files_map,
        }))
    }

    fn github_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_static("StraviaPlatform/1.0"),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/vnd.github+json"),
        );
        headers
    }

    async fn resolve_huggingface(
        &self,
        base_url: &str,
        query: &HubResolveQuery,
        gated_token: Option<&str>,
    ) -> anyhow::Result<Vec<HubRepoSummary>> {
        let base = base_url.trim_end_matches('/');
        let is_official_hf = is_official_host(base, "huggingface.co");
        let auth_header = gated_token
            .filter(|t| !t.trim().is_empty() && is_official_hf)
            .map(|t| format!("Bearer {}", t.trim()));

        match query {
            HubResolveQuery::Search {
                query: search_term,
                tags,
                limit,
            } => {
                let mut url = reqwest::Url::parse(&format!("{base}/api/models"))?;
                {
                    let mut pairs = url.query_pairs_mut();
                    if !search_term.trim().is_empty() {
                        pairs.append_pair("search", search_term.trim());
                    }
                    if let Some(limit) = limit {
                        pairs.append_pair("limit", &limit.min(&50).to_string());
                    } else {
                        pairs.append_pair("limit", "20");
                    }
                    for tag in tags {
                        if !tag.trim().is_empty() {
                            pairs.append_pair("filter", tag.trim());
                        }
                    }
                }
                let mut req = self.http_client.get(url);
                if let Some(auth) = &auth_header {
                    req = req.header(reqwest::header::AUTHORIZATION, auth);
                }
                let resp = req.send().await?.error_for_status()?;
                let raw: Vec<serde_json::Value> = resp.json().await?;
                Ok(raw.into_iter().filter_map(parse_hf_repo_summary).collect())
            }
            HubResolveQuery::InspectRepo {
                repo_id,
                revision,
                include_readme,
            } => {
                let rev = revision.as_deref().unwrap_or("main");
                let info_url = format!("{base}/api/models/{repo_id}");
                let mut info_req = self.http_client.get(&info_url);
                if let Some(auth) = &auth_header {
                    info_req = info_req.header(reqwest::header::AUTHORIZATION, auth);
                }
                let info_resp = info_req.send().await?.error_for_status()?;
                let info_json: serde_json::Value = info_resp.json().await?;
                let mut summary = parse_hf_repo_summary(info_json).unwrap_or(HubRepoSummary {
                    repo_id: repo_id.clone(),
                    revision: Some(rev.to_owned()),
                    license_id: None,
                    gated: false,
                    tags: Vec::new(),
                    downloads: None,
                    likes: None,
                    files: Vec::new(),
                    readme_markdown: None,
                });

                // Fetch file tree
                let tree_url = format!("{base}/api/models/{repo_id}/tree/{rev}?recursive=true");
                let mut tree_req = self.http_client.get(&tree_url);
                if let Some(auth) = &auth_header {
                    tree_req = tree_req.header(reqwest::header::AUTHORIZATION, auth);
                }
                if let Ok(tree_resp) = tree_req.send().await
                    && tree_resp.status().is_success()
                    && let Ok(entries) = tree_resp.json::<Vec<serde_json::Value>>().await
                {
                    summary.files = entries
                        .into_iter()
                        .filter_map(parse_hf_tree_entry)
                        .collect();
                }

                if *include_readme {
                    let readme_url = format!("{base}/{repo_id}/raw/{rev}/README.md");
                    let mut readme_req = self.http_client.get(&readme_url);
                    if let Some(auth) = &auth_header {
                        readme_req = readme_req.header(reqwest::header::AUTHORIZATION, auth);
                    }
                    if let Ok(readme_resp) = readme_req.send().await
                        && readme_resp.status().is_success()
                        && let Ok(text) = readme_resp.text().await
                    {
                        summary.readme_markdown = Some(text);
                    }
                }

                Ok(vec![summary])
            }
        }
    }

    async fn resolve_modelscope(
        &self,
        base_url: &str,
        query: &HubResolveQuery,
        gated_token: Option<&str>,
    ) -> anyhow::Result<Vec<HubRepoSummary>> {
        let base = base_url.trim_end_matches('/');
        let is_official_ms = is_official_host(base, "modelscope.cn");
        let auth_header = gated_token
            .filter(|t| !t.trim().is_empty() && is_official_ms)
            .map(|t| format!("Bearer {}", t.trim()));

        match query {
            HubResolveQuery::Search {
                query: search_term,
                limit,
                ..
            } => {
                let mut url = reqwest::Url::parse(&format!("{base}/api/v1/models"))?;
                {
                    let mut pairs = url.query_pairs_mut();
                    if !search_term.trim().is_empty() {
                        pairs.append_pair("Search", search_term.trim());
                    }
                    pairs.append_pair("PageSize", &limit.unwrap_or(20).min(50).to_string());
                }
                let mut req = self.http_client.get(url);
                if let Some(auth) = &auth_header {
                    req = req.header(reqwest::header::AUTHORIZATION, auth);
                }
                let resp = req.send().await?.error_for_status()?;
                let raw: serde_json::Value = resp.json().await?;
                let items = raw
                    .pointer("/Data/Model/Models")
                    .or_else(|| raw.pointer("/Data/Models"))
                    .or_else(|| raw.get("models"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                Ok(items
                    .into_iter()
                    .filter_map(parse_modelscope_repo_summary)
                    .collect())
            }
            HubResolveQuery::InspectRepo {
                repo_id,
                revision,
                include_readme,
            } => {
                let rev = revision.as_deref().unwrap_or("master");
                let info_url = format!("{base}/api/v1/models/{repo_id}");
                let mut info_req = self.http_client.get(&info_url);
                if let Some(auth) = &auth_header {
                    info_req = info_req.header(reqwest::header::AUTHORIZATION, auth);
                }
                let info_resp = info_req.send().await?.error_for_status()?;
                let info_json: serde_json::Value = info_resp.json().await?;
                let data = info_json.get("Data").unwrap_or(&info_json).clone();
                let mut summary = parse_modelscope_repo_summary(data).unwrap_or(HubRepoSummary {
                    repo_id: repo_id.clone(),
                    revision: Some(rev.to_owned()),
                    license_id: None,
                    gated: false,
                    tags: Vec::new(),
                    downloads: None,
                    likes: None,
                    files: Vec::new(),
                    readme_markdown: None,
                });

                let files_url = format!(
                    "{base}/api/v1/models/{repo_id}/repo/files?Revision={rev}&Recursive=True"
                );
                let mut files_req = self.http_client.get(&files_url);
                if let Some(auth) = &auth_header {
                    files_req = files_req.header(reqwest::header::AUTHORIZATION, auth);
                }
                if let Ok(files_resp) = files_req.send().await
                    && files_resp.status().is_success()
                    && let Ok(files_json) = files_resp.json::<serde_json::Value>().await
                {
                    let entries = files_json
                        .pointer("/Data/Files")
                        .or_else(|| files_json.get("files"))
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    summary.files = entries
                        .into_iter()
                        .filter_map(parse_modelscope_file_entry)
                        .collect();
                }

                if *include_readme {
                    let readme_url = format!(
                        "{base}/api/v1/models/{repo_id}/repo?Revision={rev}&FilePath=README.md"
                    );
                    let mut readme_req = self.http_client.get(&readme_url);
                    if let Some(auth) = &auth_header {
                        readme_req = readme_req.header(reqwest::header::AUTHORIZATION, auth);
                    }
                    if let Ok(readme_resp) = readme_req.send().await
                        && readme_resp.status().is_success()
                        && let Ok(text) = readme_resp.text().await
                    {
                        summary.readme_markdown = Some(text);
                    }
                }

                Ok(vec![summary])
            }
        }
    }
}

#[async_trait]
impl WorkerEngineUpstreamSource for GitHubAudioCppSource {
    async fn fetch_release(
        &self,
        engine_id: &str,
        version: Option<&str>,
    ) -> anyhow::Result<UpstreamEngineRelease> {
        if engine_id == ENGINE_ID_LLAMA_CPP {
            return UpstreamEngineRelease::llama_cpp(version);
        }
        anyhow::ensure!(
            engine_id == ENGINE_ID_AUDIO_CPP,
            "unsupported engine_id `{engine_id}` for GitHubAudioCppSource"
        );
        let cache_key = format!("{engine_id}:{}", version.unwrap_or("latest"));
        if let Some(cached) = self.release_cache.lock().get(&cache_key)
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.value.clone());
        }

        let url = match version {
            Some(tag) if !tag.trim().is_empty() => format!(
                "{}/repos/{AUDIO_CPP_GITHUB_REPO}/releases/tags/{}",
                self.github_api_base,
                tag.trim()
            ),
            _ => format!(
                "{}/repos/{AUDIO_CPP_GITHUB_REPO}/releases/latest",
                self.github_api_base
            ),
        };
        let resp = self
            .http_client
            .get(&url)
            .headers(self.github_headers())
            .timeout(Duration::from_secs(15))
            .send()
            .await?
            .error_for_status()?;
        let body: serde_json::Value = resp.json().await?;
        let tag = body
            .get("tag_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("GitHub release response missing tag_name"))?
            .to_owned();
        let published_at = body
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let html_url = body
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let mut assets = Vec::new();
        if let Some(raw_assets) = body.get("assets").and_then(|v| v.as_array()) {
            for asset in raw_assets {
                let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(download_url) = asset.get("browser_download_url").and_then(|v| v.as_str())
                else {
                    continue;
                };
                let size_bytes = asset.get("size").and_then(|v| v.as_u64());
                let sha256 = asset
                    .get("digest")
                    .and_then(|v| v.as_str())
                    .and_then(|d| d.strip_prefix("sha256:"))
                    .map(ToOwned::to_owned);
                let parsed = parse_audio_cpp_asset_name(name);
                assets.push(UpstreamReleaseAsset {
                    name: name.to_owned(),
                    download_url: download_url.to_owned(),
                    sha256,
                    size_bytes,
                    os: parsed.as_ref().map(|p| p.os.clone()),
                    arch: parsed.as_ref().map(|p| p.arch.clone()),
                    variant: parsed.as_ref().and_then(|p| p.variant.clone()),
                    is_companion: parsed.as_ref().is_some_and(|p| p.is_companion),
                });
            }
        }

        let release = UpstreamEngineRelease {
            engine_id: engine_id.to_owned(),
            tag,
            published_at,
            html_url,
            source_kind: EngineSpecSourceKind::GithubUpstream,
            assets,
        };
        insert_bounded_cache(
            &mut self.release_cache.lock(),
            cache_key,
            release.clone(),
            self.cache_ttl,
        );
        Ok(release)
    }

    async fn fetch_latest_catalog_tag(&self, engine_id: &str) -> anyhow::Result<Option<String>> {
        if engine_id == ENGINE_ID_AUDIO_CPP
            && let Some(tag) = self.try_fetch_updater_catalog_tag(engine_id).await
        {
            return Ok(Some(tag));
        }
        if engine_id == ENGINE_ID_LLAMA_CPP {
            return Ok(None);
        }
        let release = self.fetch_release(engine_id, None).await?;
        Ok(Some(release.tag))
    }

    async fn fetch_engine_specs(
        &self,
        engine_id: &str,
        engine_tag: &str,
        if_none_match: Option<&str>,
    ) -> anyhow::Result<Option<UpstreamEngineSpecsBundle>> {
        anyhow::ensure!(
            engine_id == ENGINE_ID_AUDIO_CPP,
            "unsupported engine_id `{engine_id}` for GitHubAudioCppSource"
        );

        // Primary fast path: pre-joined public updater catalog snapshot (single gzipped request).
        if self.updater_base_url.is_some() {
            match self
                .try_fetch_updater_catalog(engine_id, engine_tag, if_none_match)
                .await
            {
                Ok(bundle_opt) => return Ok(bundle_opt),
                Err(_) => {
                    tracing::warn!(
                        "public updater worker catalog unavailable; falling back to concurrent GitHub + hub resolution"
                    );
                }
            }
        }

        let tree_url = format!(
            "{}/repos/{AUDIO_CPP_GITHUB_REPO}/git/trees/{engine_tag}?recursive=1",
            self.github_api_base
        );
        let mut req = self
            .http_client
            .get(&tree_url)
            .headers(self.github_headers())
            .timeout(Duration::from_secs(20));
        if let Some(etag) = if_none_match {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("GitHub tree request failed"))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        anyhow::ensure!(resp.status().is_success(), "GitHub tree request failed");
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let tree_json: serde_json::Value = resp
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid GitHub tree JSON"))?;
        anyhow::ensure!(
            tree_json.get("truncated").and_then(|v| v.as_bool()) == Some(false),
            "incomplete GitHub tree"
        );
        let entries = tree_json
            .get("tree")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("invalid GitHub tree"))?;

        let mut spec_paths = Vec::new();
        let mut has_licenses_md = false;
        for entry in entries {
            let path = entry
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|path| !path.is_empty())
                .ok_or_else(|| anyhow::anyhow!("invalid GitHub tree entry"))?;
            if path.starts_with("model_specs/") && path.ends_with(".json") {
                spec_paths.push(path.to_owned());
            } else if path == "docs/model_licenses.md" {
                has_licenses_md = true;
            }
        }

        // Only a complete set of specs can be cached under the tree ETag. Hub and license data are optional.
        let specs: Vec<serde_json::Value> = stream::iter(spec_paths)
            .map(|path| {
                let raw_url = format!(
                    "{}/{AUDIO_CPP_GITHUB_REPO}/{engine_tag}/{path}",
                    self.github_raw_base
                );
                let client = self.http_client.clone();
                async move {
                    let raw_resp = client
                        .get(&raw_url)
                        .timeout(Duration::from_secs(10))
                        .send()
                        .await
                        .map_err(|_| anyhow::anyhow!("model spec request failed"))?;
                    anyhow::ensure!(raw_resp.status().is_success(), "model spec request failed");
                    let mut spec = raw_resp
                        .json::<serde_json::Map<String, serde_json::Value>>()
                        .await
                        .map_err(|_| anyhow::anyhow!("invalid model spec JSON"))?;
                    let family = spec.entry("family").or_insert_with(|| {
                        path.trim_start_matches("model_specs/")
                            .trim_end_matches(".json")
                            .into()
                    });
                    anyhow::ensure!(
                        family.as_str().is_some_and(|name| !name.is_empty()),
                        "invalid model spec family"
                    );
                    Ok(serde_json::Value::Object(spec))
                }
            })
            .buffer_unordered(SPEC_FETCH_CONCURRENCY)
            .try_collect()
            .await?;

        let licenses_fut = async {
            if has_licenses_md {
                let raw_url = format!(
                    "{}/{AUDIO_CPP_GITHUB_REPO}/{engine_tag}/docs/model_licenses.md",
                    self.github_raw_base
                );
                match self
                    .http_client
                    .get(&raw_url)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        let md = resp.text().await.unwrap_or_default();
                        parse_model_licenses_markdown(&md)
                    }
                    _ => serde_json::json!({}),
                }
            } else {
                serde_json::json!({})
            }
        };

        let (licenses_json, hub_repos) =
            tokio::join!(licenses_fut, self.enrich_hub_repos_direct(&specs));

        let specs_json = if hub_repos.is_empty() {
            serde_json::Value::Array(specs)
        } else {
            serde_json::json!({
                "specs": specs,
                "hub_repos": hub_repos,
            })
        };

        Ok(Some(UpstreamEngineSpecsBundle {
            engine_id: engine_id.to_owned(),
            engine_tag: engine_tag.to_owned(),
            specs_json,
            licenses_json,
            etag,
            source_kind: EngineSpecSourceKind::GithubUpstream,
        }))
    }

    async fn resolve_hub(
        &self,
        hub: HubKind,
        endpoint_base_url: Option<&str>,
        query: &HubResolveQuery,
        gated_token: Option<&str>,
    ) -> anyhow::Result<Vec<HubRepoSummary>> {
        let base_url = match endpoint_base_url {
            Some(url) if !url.trim().is_empty() => url.trim(),
            _ => match hub {
                HubKind::HuggingFace => &self.hf_base_url,
                HubKind::ModelScope => &self.modelscope_base_url,
                HubKind::Custom => anyhow::bail!("custom hub requires endpoint_base_url"),
            },
        };
        let cache_key = format!(
            "{}:{}:{}:{}",
            hub.as_str(),
            base_url,
            serde_json::to_string(query).unwrap_or_default(),
            hub_token_fingerprint(gated_token)
        );
        if let Some(cached) = self.hub_cache.lock().get(&cache_key)
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.value.clone());
        }

        let repos = match hub {
            HubKind::HuggingFace | HubKind::Custom => {
                self.resolve_huggingface(base_url, query, gated_token)
                    .await?
            }
            HubKind::ModelScope => {
                self.resolve_modelscope(base_url, query, gated_token)
                    .await?
            }
        };

        insert_bounded_cache(
            &mut self.hub_cache.lock(),
            cache_key,
            repos.clone(),
            self.cache_ttl,
        );
        Ok(repos)
    }
}

/// Parsed fields from an upstream `audio.cpp` release archive filename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAudioCppAsset {
    pub os: String,
    pub arch: String,
    pub variant: Option<String>,
    pub cuda_version: Option<String>,
    pub portable: bool,
    pub is_companion: bool,
}

fn parse_cuda_qualifier(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let suffix = lower.strip_prefix("cuda")?;
    if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit() || c == '.') {
        Some(suffix.to_owned())
    } else {
        None
    }
}

/// Parse upstream `audio.cpp` release asset names such as:
/// - `audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz`
/// - `audio-v0.9.7-lib-ubuntu-x64-cpu-portable.tar.gz`
/// - `audio-v0.9.7-lib-macos-arm64-metal.tar.gz`
/// - `audio-v0.9.7-lib-windows-x64-cuda12.4.zip`
/// - `audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz`
/// - `audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz`
/// - `audio-v0.9.8-cudart-linux-x86_64.tar.gz`
pub fn parse_audio_cpp_asset_name(name: &str) -> Option<ParsedAudioCppAsset> {
    let trimmed = name
        .strip_suffix(".tar.gz")
        .or_else(|| name.strip_suffix(".tgz"))
        .or_else(|| name.strip_suffix(".zip"))?;
    let parts: Vec<&str> = trimmed.split('-').collect();
    if parts.len() < 5 || parts[0] != "audio" {
        return None;
    }
    // Find `-lib-` or `-cudart-` marker after version tag.
    if let Some(lib_idx) = parts.iter().position(|&p| p == "lib") {
        let os = normalize_os(parts.get(lib_idx + 1)?);
        let arch = normalize_arch(parts.get(lib_idx + 2)?);
        let raw_variant = parts.get(lib_idx + 3).map(|v| v.to_ascii_lowercase());
        let (variant, cuda_version) = match raw_variant.as_deref() {
            Some("cuda") => (Some("cuda".to_owned()), None),
            Some(v) => {
                if let Some(ver) = parse_cuda_qualifier(v) {
                    (Some("cuda".to_owned()), Some(ver))
                } else {
                    (Some(v.to_owned()), None)
                }
            }
            None => (None, None),
        };
        let portable = parts
            .get(lib_idx + 4..)
            .is_some_and(|tail| tail.iter().any(|p| p.eq_ignore_ascii_case("portable")));
        return Some(ParsedAudioCppAsset {
            os,
            arch,
            variant,
            cuda_version,
            portable,
            is_companion: false,
        });
    }
    if let Some(cudart_idx) = parts.iter().position(|&p| p == "cudart") {
        let os = normalize_os(parts.get(cudart_idx + 1)?);
        let arch = normalize_arch(parts.get(cudart_idx + 2)?);
        let cuda_version = parts
            .get(cudart_idx + 3)
            .and_then(|v| parse_cuda_qualifier(v));
        return Some(ParsedAudioCppAsset {
            os,
            arch,
            variant: Some("cuda".to_owned()),
            cuda_version,
            portable: false,
            is_companion: true,
        });
    }
    None
}

pub fn normalize_os(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "darwin" | "macos" | "osx" => "macos".to_owned(),
        "win" | "win32" | "win64" | "windows" => "windows".to_owned(),
        "linux" | "ubuntu" | "debian" | "manylinux" => "linux".to_owned(),
        other => other.to_owned(),
    }
}

pub fn normalize_arch(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x64" | "amd64" | "x86_64" => "x86_64".to_owned(),
        "arm64" | "aarch64" => "arm64".to_owned(),
        other => other.to_owned(),
    }
}

/// Parse `docs/model_licenses.md` Markdown tables into a JSON object keyed by normalized model/family key.
pub fn parse_model_licenses_markdown(markdown: &str) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') || !trimmed.ends_with('|') {
            continue;
        }
        let cols: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cols.len() < 3 {
            continue;
        }
        // Skip header and separator rows (`---`).
        if cols[0].is_empty()
            || cols[0].eq_ignore_ascii_case("model")
            || cols[0].eq_ignore_ascii_case("family")
            || cols[0].chars().all(|c| c == '-' || c == ':')
        {
            continue;
        }
        let model_key = cols[0].trim_matches('`').trim().to_ascii_lowercase();
        if model_key.is_empty() {
            continue;
        }
        let license_id = cols[1].trim_matches('`').trim().to_owned();
        let commercial = cols[2].trim().to_owned();
        let notes = cols.get(3).map(|s| s.trim().to_owned()).unwrap_or_default();
        let license_url = cols
            .get(4)
            .and_then(|s| extract_markdown_url(s))
            .or_else(|| extract_markdown_url(cols[1]));

        map.insert(
            model_key,
            serde_json::json!({
                "license_id": strip_markdown_link_text(&license_id),
                "commercial_use": commercial,
                "notes": notes,
                "license_url": license_url,
            }),
        );
    }
    serde_json::Value::Object(map)
}

fn extract_markdown_url(cell: &str) -> Option<String> {
    if let Some(start) = cell.find("](") {
        let rest = &cell[start + 2..];
        if let Some(end) = rest.find(')') {
            let url = rest[..end].trim();
            if url.starts_with("https://") || url.starts_with("http://") {
                return Some(url.to_owned());
            }
        }
    }
    let trimmed = cell.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn strip_markdown_link_text(cell: &str) -> String {
    if let Some(open) = cell.find('[')
        && let Some(mid) = cell[open + 1..].find("](")
    {
        return cell[open + 1..open + 1 + mid].trim().to_owned();
    }
    cell.trim().to_owned()
}

/// Parse a pasted Hugging Face / HF-Mirror / ModelScope URL or `owner/repo` string.
pub fn parse_hub_url_or_repo_id(
    raw: &str,
    default_hub: HubKind,
) -> Option<(HubKind, Option<String>, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        let host = url.host_str()?.to_ascii_lowercase();
        let segments: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|seg| !seg.is_empty()).collect())
            .unwrap_or_default();
        if host == "modelscope.cn" || host.ends_with(".modelscope.cn") {
            let repo_segments = if segments.first() == Some(&"models") {
                &segments[1..]
            } else {
                &segments[..]
            };
            if repo_segments.len() >= 2 {
                return Some((
                    HubKind::ModelScope,
                    None,
                    format!("{}/{}", repo_segments[0], repo_segments[1]),
                ));
            }
            return None;
        }
        if host == "huggingface.co" || host == "hf-mirror.com" || host.ends_with(".huggingface.co")
        {
            if segments.len() >= 2 {
                let endpoint = if host == "hf-mirror.com" {
                    Some(format!("{}://{}", url.scheme(), host))
                } else {
                    None
                };
                return Some((
                    HubKind::HuggingFace,
                    endpoint,
                    format!("{}/{}", segments[0], segments[1]),
                ));
            }
            return None;
        }
        return None;
    }

    // Bare `owner/repo` without spaces.
    if !trimmed.contains(char::is_whitespace) {
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            return Some((default_hub, None, trimmed.to_owned()));
        }
    }
    None
}

fn is_official_host(base_url: &str, expected_host: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(expected_host)))
        .unwrap_or(false)
}

fn parse_hf_repo_summary(val: serde_json::Value) -> Option<HubRepoSummary> {
    let repo_id = val
        .get("id")
        .or_else(|| val.get("modelId"))
        .and_then(|v| v.as_str())?
        .to_owned();
    let revision = val
        .get("sha")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let tags: Vec<String> = val
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let license_id = val
        .pointer("/cardData/license")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            tags.iter()
                .find_map(|t| t.strip_prefix("license:").map(ToOwned::to_owned))
        });
    let gated = match val.get("gated") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => !s.is_empty() && s != "false",
        _ => false,
    };
    let downloads = val.get("downloads").and_then(|v| v.as_u64());
    let likes = val.get("likes").and_then(|v| v.as_u64());
    Some(HubRepoSummary {
        repo_id,
        revision,
        license_id,
        gated,
        tags,
        downloads,
        likes,
        files: Vec::new(),
        readme_markdown: None,
    })
}

fn parse_hf_tree_entry(val: serde_json::Value) -> Option<HubFileEntry> {
    if val.get("type").and_then(|v| v.as_str()) == Some("directory") {
        return None;
    }
    let path = val.get("path").and_then(|v| v.as_str())?.to_owned();
    let lfs_obj = val.get("lfs");
    let size_bytes = lfs_obj
        .and_then(|l| l.get("size"))
        .and_then(|v| v.as_u64())
        .or_else(|| val.get("size").and_then(|v| v.as_u64()))
        .unwrap_or(0);
    let (lfs, checksum) =
        if let Some(sha) = lfs_obj.and_then(|l| l.get("oid")).and_then(|v| v.as_str()) {
            (
                true,
                Some(FileChecksum::Sha256 {
                    sha256: sha.to_owned(),
                }),
            )
        } else if let Some(oid) = val.get("oid").and_then(|v| v.as_str()) {
            (
                false,
                Some(FileChecksum::GitBlobSha1 {
                    oid: oid.to_owned(),
                    size: size_bytes,
                }),
            )
        } else {
            (false, None)
        };
    Some(HubFileEntry {
        path,
        size_bytes,
        checksum,
        lfs,
    })
}

fn parse_modelscope_repo_summary(val: serde_json::Value) -> Option<HubRepoSummary> {
    let repo_id = val
        .get("Path")
        .and_then(|p| p.as_str())
        .zip(val.get("Name").and_then(|n| n.as_str()))
        .map(|(p, n)| format!("{p}/{n}"))
        .or_else(|| {
            val.get("repo_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })?;
    let license_id = val
        .get("License")
        .or_else(|| val.get("license"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let downloads = val.get("Downloads").and_then(|v| v.as_u64());
    let likes = val.get("Stars").and_then(|v| v.as_u64());
    Some(HubRepoSummary {
        repo_id,
        revision: val
            .get("Revision")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        license_id,
        gated: val.get("Gated").and_then(|v| v.as_bool()).unwrap_or(false),
        tags: Vec::new(),
        downloads,
        likes,
        files: Vec::new(),
        readme_markdown: None,
    })
}

fn parse_modelscope_file_entry(val: serde_json::Value) -> Option<HubFileEntry> {
    if val.get("Type").and_then(|v| v.as_str()) == Some("tree") {
        return None;
    }
    let path = val
        .get("Path")
        .or_else(|| val.get("Name"))
        .and_then(|v| v.as_str())?
        .to_owned();
    let size_bytes = val.get("Size").and_then(|v| v.as_u64()).unwrap_or(0);
    let checksum = val
        .get("Sha256")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|sha| FileChecksum::Sha256 {
            sha256: sha.to_owned(),
        });
    let lfs = val
        .get("IsLFS")
        .and_then(|v| v.as_bool())
        .unwrap_or(checksum.is_some());
    Some(HubFileEntry {
        path,
        size_bytes,
        checksum,
        lfs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_audio_cpp_release_asset_names() {
        let lib = parse_audio_cpp_asset_name("audio-v0.9.8-lib-linux-x86_64-cuda.tar.gz").unwrap();
        assert_eq!(lib.os, "linux");
        assert_eq!(lib.arch, "x86_64");
        assert_eq!(lib.variant.as_deref(), Some("cuda"));
        assert_eq!(lib.cuda_version, None);
        assert!(!lib.portable);
        assert!(!lib.is_companion);

        let ubuntu_cuda =
            parse_audio_cpp_asset_name("audio-v0.9.7-lib-ubuntu-x64-cuda12.8.tar.gz").unwrap();
        assert_eq!(ubuntu_cuda.os, "linux");
        assert_eq!(ubuntu_cuda.arch, "x86_64");
        assert_eq!(ubuntu_cuda.variant.as_deref(), Some("cuda"));
        assert_eq!(ubuntu_cuda.cuda_version.as_deref(), Some("12.8"));
        assert!(!ubuntu_cuda.is_companion);

        let ubuntu_cudart =
            parse_audio_cpp_asset_name("audio-v0.9.7-cudart-ubuntu-x64-cuda12.8.tar.gz").unwrap();
        assert_eq!(ubuntu_cudart.os, "linux");
        assert_eq!(ubuntu_cudart.arch, "x86_64");
        assert_eq!(ubuntu_cudart.variant.as_deref(), Some("cuda"));
        assert_eq!(ubuntu_cudart.cuda_version.as_deref(), Some("12.8"));
        assert!(ubuntu_cudart.is_companion);

        let cpu_portable =
            parse_audio_cpp_asset_name("audio-v0.9.7-lib-ubuntu-x64-cpu-portable.tar.gz").unwrap();
        assert_eq!(cpu_portable.os, "linux");
        assert_eq!(cpu_portable.arch, "x86_64");
        assert_eq!(cpu_portable.variant.as_deref(), Some("cpu"));
        assert!(cpu_portable.portable);
        assert!(!cpu_portable.is_companion);

        let win_cuda =
            parse_audio_cpp_asset_name("audio-v0.9.7-lib-windows-x64-cuda12.4.zip").unwrap();
        assert_eq!(win_cuda.os, "windows");
        assert_eq!(win_cuda.arch, "x86_64");
        assert_eq!(win_cuda.variant.as_deref(), Some("cuda"));
        assert_eq!(win_cuda.cuda_version.as_deref(), Some("12.4"));
        assert!(!win_cuda.is_companion);

        let metal =
            parse_audio_cpp_asset_name("audio-v0.9.8-lib-macos-arm64-metal.tar.gz").unwrap();
        assert_eq!(metal.os, "macos");
        assert_eq!(metal.arch, "arm64");
        assert_eq!(metal.variant.as_deref(), Some("metal"));

        let cudart = parse_audio_cpp_asset_name("audio-v0.9.8-cudart-windows-x86_64.zip").unwrap();
        assert_eq!(cudart.os, "windows");
        assert_eq!(cudart.arch, "x86_64");
        assert_eq!(cudart.variant.as_deref(), Some("cuda"));
        assert_eq!(cudart.cuda_version, None);
        assert!(cudart.is_companion);

        // Executable bundles (-bin-) are ignored for libaudiocpp component installation.
        assert!(
            parse_audio_cpp_asset_name("audio-v0.9.7-bin-ubuntu-x64-cuda12.8-colab.tar.gz")
                .is_none()
        );
    }

    #[test]
    fn parses_model_licenses_markdown_table() {
        let md = r#"
| Model | License | Commercial Use | Notes | Link |
| --- | --- | --- | --- | --- |
| `kokoro` | Apache-2.0 | Yes | Open weights | [Apache](https://www.apache.org/licenses/LICENSE-2.0) |
| `cosyvoice` | CC-BY-NC-4.0 | No | Non-commercial only | https://creativecommons.org/licenses/by-nc/4.0/ |
"#;
        let parsed = parse_model_licenses_markdown(md);
        assert_eq!(parsed["kokoro"]["license_id"], "Apache-2.0");
        assert_eq!(parsed["kokoro"]["commercial_use"], "Yes");
        assert_eq!(
            parsed["kokoro"]["license_url"],
            "https://www.apache.org/licenses/LICENSE-2.0"
        );
        assert_eq!(parsed["cosyvoice"]["commercial_use"], "No");
    }

    #[test]
    fn parses_hub_urls_and_repo_ids() {
        assert_eq!(
            parse_hub_url_or_repo_id(
                "https://huggingface.co/audio-cpp/audio.cpp-gguf",
                HubKind::HuggingFace
            ),
            Some((
                HubKind::HuggingFace,
                None,
                "audio-cpp/audio.cpp-gguf".to_owned()
            ))
        );
        assert_eq!(
            parse_hub_url_or_repo_id(
                "https://hf-mirror.com/audio-cpp/audio.cpp-gguf/tree/main",
                HubKind::HuggingFace
            ),
            Some((
                HubKind::HuggingFace,
                Some("https://hf-mirror.com".to_owned()),
                "audio-cpp/audio.cpp-gguf".to_owned()
            ))
        );
        assert_eq!(
            parse_hub_url_or_repo_id(
                "https://modelscope.cn/models/HereIsMark/audio.cpp-gguf",
                HubKind::HuggingFace
            ),
            Some((
                HubKind::ModelScope,
                None,
                "HereIsMark/audio.cpp-gguf".to_owned()
            ))
        );
        assert_eq!(
            parse_hub_url_or_repo_id("audio-cpp/audio.cpp-gguf", HubKind::HuggingFace),
            Some((
                HubKind::HuggingFace,
                None,
                "audio-cpp/audio.cpp-gguf".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn github_requires_complete_tree_and_all_listed_specs() -> anyhow::Result<()> {
        use axum::{Json, Router, extract::Request, http::StatusCode, response::IntoResponse};
        use serde_json::json;

        let app = Router::new().fallback(|req: Request| async move {
            let path = req.uri().path();
            if path.starts_with("/repos/") {
                if req
                    .headers()
                    .get("if-none-match")
                    .is_some_and(|v| v == "\"current\"")
                {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let tree = match path.rsplit('/').next().unwrap() {
                    "missing" => json!({"truncated":false}),
                    "truncated" => json!({"truncated":true,"tree":[]}),
                    "malformed" => json!({"truncated":false,"tree":[{}]}),
                    "empty" => json!({"truncated":false,"tree":[]}),
                    _ => json!({"truncated":false,"tree":[
                        {"path":"model_specs/a.json","type":"blob"},
                        {"path":"model_specs/b.json","type":"blob"}
                    ]}),
                };
                return ([("etag", "\"current\"")], Json(tree)).into_response();
            }
            if path.ends_with("/partial/model_specs/b.json") {
                return (StatusCode::BAD_GATEWAY, "private detail").into_response();
            }
            if path.ends_with("/invalid/model_specs/b.json") {
                return "invalid JSON".into_response();
            }
            Json(json!({"packages":[]})).into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = GitHubAudioCppSource::with_base_urls(
            reqwest::Client::new(),
            &base,
            &base,
            &base,
            &base,
        );
        for tag in ["truncated", "missing", "malformed", "partial", "invalid"] {
            let error = source
                .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, tag, None)
                .await
                .expect_err("incomplete catalog must not be cached");
            let message = format!("{error:#}");
            assert!(
                message.len() < 128
                    && !message.contains(&base)
                    && !message.contains("private detail")
            );
        }
        let empty = source
            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "empty", None)
            .await?
            .unwrap();
        assert_eq!(empty.specs_json, json!([]));
        let full = source
            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "full", None)
            .await?
            .unwrap();
        assert_eq!(full.specs_json.as_array().unwrap().len(), 2);
        assert!(
            source
                .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "full", full.etag.as_deref())
                .await?
                .is_none()
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn fetches_gzipped_public_updater_catalog_and_respects_304() {
        use axum::{Router, body::Body, extract::Request, http::StatusCode, response::Response};
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;

        let catalog_json = serde_json::json!({
            "schema_version": 1,
            "engine_id": "audio.cpp",
            "tag": "v0.9.7",
            "published_at": "2026-11-30T20:07:48Z",
            "model_specs": {
                "qwen3_tts.json": {
                    "display_name": "Qwen3-TTS",
                    "tasks": ["tts"],
                    "packages": []
                }
            },
            "model_licenses_md": "| Model | License | Commercial Use | Notes | Link |\n| --- | --- | --- | --- | --- |\n| `qwen3_tts` | Apache-2.0 | Yes | ok | https://example.com |\n",
            "hub_repos": {
                "audio-cpp/audio.cpp-gguf": {
                    "modelscope_repo": "audio-cpp/audio.cpp-gguf",
                    "files": {
                        "Qwen3-TTS/model.gguf": {
                            "size_bytes": 123456,
                            "sha256": "abcd",
                            "hubs": ["modelscope", "huggingface"]
                        }
                    }
                }
            }
        });
        let plain = serde_json::to_vec(&catalog_json).unwrap();
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&plain).unwrap();
        let gz = Arc::new(enc.finish().unwrap());

        let app = Router::new().fallback(move |req: Request| {
            let gz = Arc::clone(&gz);
            async move {
                let path = req.uri().path().to_owned();
                if path == "/api/v1/worker-catalog/index.json" {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&serde_json::json!({
                                "schema_version": 1,
                                "engines": [{
                                    "engine_id": "audio.cpp",
                                    "latest_tag": "v0.9.7"
                                }]
                            }))
                            .unwrap(),
                        ))
                        .unwrap();
                }
                if path == "/api/v1/worker-catalog/audio-cpp/v0.9.7.json" {
                    if req
                        .headers()
                        .get("if-none-match")
                        .and_then(|v| v.to_str().ok())
                        == Some("\"etag-cat-1\"")
                    {
                        return Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .body(Body::empty())
                            .unwrap();
                    }
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .header("content-encoding", "gzip")
                        .header("etag", "\"etag-cat-1\"")
                        .body(Body::from((*gz).clone()))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap()
            }
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let source = GitHubAudioCppSource::with_base_urls(
            reqwest::Client::new(),
            &base,
            &base,
            &base,
            &base,
        )
        .with_updater_url(&base);

        let tag = source
            .fetch_latest_catalog_tag(ENGINE_ID_AUDIO_CPP)
            .await
            .unwrap();
        assert_eq!(tag.as_deref(), Some("v0.9.7"));

        let bundle = source
            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "v0.9.7", None)
            .await
            .unwrap()
            .expect("expected 200 catalog bundle");
        assert_eq!(bundle.source_kind, EngineSpecSourceKind::StraviaUpdater);
        assert_eq!(bundle.etag.as_deref(), Some("\"etag-cat-1\""));
        assert_eq!(bundle.specs_json["specs"][0]["family"], "qwen3_tts");
        assert_eq!(
            bundle.specs_json["hub_repos"]["audio-cpp/audio.cpp-gguf"]["files"]["Qwen3-TTS/model.gguf"]
                ["size_bytes"],
            123456
        );
        assert_eq!(
            bundle.licenses_json["qwen3_tts"]["license_id"],
            "Apache-2.0"
        );

        let not_mod = source
            .fetch_engine_specs(ENGINE_ID_AUDIO_CPP, "v0.9.7", Some("\"etag-cat-1\""))
            .await
            .unwrap();
        assert!(not_mod.is_none());

        server.abort();
    }
}
