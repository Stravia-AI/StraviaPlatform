//! Runtime Provider Catalog owned by the base vendor.
//!
//! The host persists the snapshot and scope bodies and schedules refreshes;
//! this module owns fetching, validation, and profile derivation through the
//! `sync-catalog` export. Catalog entries are upstream identities claiming an
//! SDK implementation — only entries mapping to an implemented protocol/auth
//! shape become Provider Profiles.

use std::collections::BTreeMap;

use serde::Deserialize;
use stravia_vendor_common::common;
use stravia_vendor_sdk::net::{Fields, HttpResponse, Request};
use stravia_vendor_sdk::{
    CatalogSyncOutcome, CatalogSyncRequest, ErrorKind, GuestHost, PluginError, ProviderDescriptor,
    read_http_body,
};

const MAX_VERSION_BODY: usize = 64 * 1024;
const MAX_INDEX_BODY: usize = 16 * 1024 * 1024;
const MAX_SCOPE_BODY: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct RemoteVersion {
    revision: String,
    generated_at: String,
}

/// One `providers.json` entry. Extra upstream fields (`doc`, `env`) are
/// tolerated but ignored — profiles never use documentation URLs.
#[derive(Deserialize)]
pub(crate) struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub npm: String,
    #[serde(default)]
    pub api: Option<String>,
}

/// `sync-catalog` implementation: optionally fetch the provider scope, then
/// either derive profiles from the supplied/embedded data or refresh the
/// index and derive from the confirmed revision. A refresh whose announced
/// revision equals the supplied snapshot revision reuses that snapshot and
/// returns no `snapshot_body`.
pub(crate) fn sync_catalog(
    host: &GuestHost,
    request: &CatalogSyncRequest,
) -> Result<CatalogSyncOutcome, PluginError> {
    let base_url = request.catalog_base_url.trim_end_matches('/');
    let scope_body = match request.scope_provider_id.as_deref() {
        Some(provider_id) => Some(fetch_scope(host, base_url, provider_id)?),
        None => None,
    };
    if !request.refresh_remote {
        let (providers, revision, generated_at) = match request.snapshot_body.as_deref() {
            Some(body) => (
                derive_profiles(body)?,
                request.snapshot_revision.clone().unwrap_or_default(),
                request.snapshot_generated_at.clone(),
            ),
            None => (
                bootstrap_profiles(),
                "bootstrap".to_owned(),
                Some("built-in".to_owned()),
            ),
        };
        return Ok(CatalogSyncOutcome {
            revision,
            generated_at,
            snapshot_body: None,
            scope_body,
            providers,
        });
    }

    let announced = fetch_version(host, base_url)?;
    // revision 对应的索引不可变：宿主快照已是该 revision 时直接复用，避免每次
    // 定时刷新或 scope 缺失都重新下载整本索引，并让宿主跳过重复的解析与落盘。
    if let (Some(body), Some(revision)) = (
        request.snapshot_body.as_deref(),
        request.snapshot_revision.as_deref(),
    ) && revision == announced.revision
    {
        return Ok(CatalogSyncOutcome {
            revision: announced.revision,
            generated_at: Some(announced.generated_at),
            snapshot_body: None,
            scope_body,
            providers: derive_profiles(body)?,
        });
    }
    let index_body = fetch_document(host, base_url, "providers.json", MAX_INDEX_BODY)?;
    // A second version read catches a publish racing the index fetch; the
    // profiles then come from the revision the service confirmed.
    let confirmed = fetch_version(host, base_url)?;
    let (version, index_body) = if confirmed.revision == announced.revision {
        (announced, index_body)
    } else {
        let index_body = fetch_document(host, base_url, "providers.json", MAX_INDEX_BODY)?;
        (confirmed, index_body)
    };
    let providers = derive_profiles(&index_body)?;
    Ok(CatalogSyncOutcome {
        revision: version.revision,
        generated_at: Some(version.generated_at),
        snapshot_body: Some(index_body),
        scope_body,
        providers,
    })
}

/// The complete Provider Profile set owned by this vendor for a catalog
/// snapshot: statically declared internal profiles plus the catalog-derived
/// set. The host swaps the whole set — a profile absent here disappears.
pub(crate) fn provider_set(catalog_profiles: Vec<ProviderDescriptor>) -> Vec<ProviderDescriptor> {
    let mut providers = catalog_profiles;
    providers.extend(crate::INTERNAL_PROVIDER_IDS.iter().map(|provider_id| {
        crate::provider_descriptor(provider_id)
            .unwrap_or_else(|| panic!("base provider descriptor `{provider_id}` must exist"))
    }));
    // Catalog consumption is a property of the resolved provider id — catalog
    // profiles may be rewritten to storefront ids after borrowing an
    // implementation descriptor — so it is stamped here from the same id set
    // `generic::explicit_discovery` uses at runtime. This covers both the
    // `descriptor` manifest and the `sync-catalog` overlay set.
    for provider in &mut providers {
        set_catalog_consumption(provider);
    }
    providers
}

fn set_catalog_consumption(provider: &mut ProviderDescriptor) {
    let consumes =
        !crate::metadata::ACCOUNT_DISCOVERY_PROVIDER_IDS.contains(&provider.provider_id.as_str());
    for channel in &mut provider.channels {
        channel.consumes_catalog_models = consumes;
    }
}

/// Match the manifest's catalog-first order. Each operation gets a fresh
/// component instance, so reuse the sorted static index, not a lazy manifest.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn static_profile(provider_id: &str) -> Option<ProviderDescriptor> {
    let mut provider = if let Some(entry) = crate::metadata::bundled_catalog_profile(provider_id) {
        bootstrap_profile(entry)
    } else if crate::INTERNAL_PROVIDER_IDS.contains(&provider_id) {
        crate::provider_descriptor(provider_id)?
    } else {
        return None;
    };
    set_catalog_consumption(&mut provider);
    Some(provider)
}

/// Profiles derived from the embedded bootstrap catalog — identity-only
/// fallbacks used before the first successful remote sync.
pub(crate) fn bootstrap_profiles() -> Vec<ProviderDescriptor> {
    crate::metadata::bundled_catalog_profiles()
        .iter()
        .map(bootstrap_profile)
        .collect()
}

fn bootstrap_profile(profile: &crate::metadata::BundledCatalogProfile) -> ProviderDescriptor {
    crate::metadata::catalog_profile_descriptor(profile.id, profile.name, profile.npm, profile.api)
        .unwrap_or_else(|| {
            panic!(
                "bundled Catalog profile `{}` uses unsupported implementation `{}`",
                profile.id, profile.npm
            )
        })
}

/// Parses `providers.json` and derives the implementable subset. Malformed
/// entries fail the whole snapshot; unimplemented `npm` values are dropped.
pub(crate) fn derive_profiles(body: &str) -> Result<Vec<ProviderDescriptor>, PluginError> {
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_str(body).map_err(|_| {
        common::plugin_error(ErrorKind::Invalid, "provider index is not valid JSON")
    })?;
    let mut providers = Vec::new();
    for (key, value) in raw {
        let entry: CatalogEntry = serde_json::from_value(value).map_err(|_| {
            common::plugin_error(
                ErrorKind::Invalid,
                format!("provider index entry `{key}` is missing id/name/npm"),
            )
        })?;
        if entry.id != key || !valid_provider_id(&entry.id) {
            return Err(common::plugin_error(
                ErrorKind::Invalid,
                format!("provider index entry `{key}` has an invalid id"),
            ));
        }
        if entry.name.trim().is_empty() || entry.npm.trim().is_empty() {
            return Err(common::plugin_error(
                ErrorKind::Invalid,
                format!("provider index entry `{key}` has an empty name or npm"),
            ));
        }
        if let Some(descriptor) = crate::metadata::catalog_profile_descriptor(
            &entry.id,
            &entry.name,
            &entry.npm,
            entry.api.as_deref(),
        ) {
            providers.push(descriptor);
        }
    }
    if providers.is_empty() {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "provider index contains no supported providers",
        ));
    }
    Ok(providers)
}

fn valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn fetch_scope(host: &GuestHost, base_url: &str, provider_id: &str) -> Result<String, PluginError> {
    if !valid_provider_id(provider_id) {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "catalog scope provider id is invalid",
        ));
    }
    let path = format!("providers/{provider_id}/models.json");
    let response = request(host, base_url, &path)?;
    let status = response.status()?;
    if status == 404 {
        return Err(PluginError {
            kind: ErrorKind::ProviderNotFound,
            message: format!("provider `{provider_id}` has no catalog scope"),
            upstream_status: Some(status),
        });
    }
    let headers = response.headers()?;
    let body = read_http_body(&response, MAX_SCOPE_BODY)?;
    ensure_success(status, &headers, &body, "provider scope")?;
    String::from_utf8(body)
        .map_err(|_| common::plugin_error(ErrorKind::Invalid, "provider scope is not valid UTF-8"))
}

fn fetch_version(host: &GuestHost, base_url: &str) -> Result<RemoteVersion, PluginError> {
    let body = fetch_document(host, base_url, "version.json", MAX_VERSION_BODY)?;
    let version: RemoteVersion = serde_json::from_str(&body).map_err(|_| {
        common::plugin_error(ErrorKind::Invalid, "catalog version is not valid JSON")
    })?;
    if version.revision.is_empty()
        || version.revision.len() > 256
        || !version
            .revision
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "catalog revision must be a non-empty safe path segment",
        ));
    }
    if version.generated_at.trim().is_empty() || version.generated_at.len() > 256 {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "catalog generated_at must be a non-empty string",
        ));
    }
    Ok(version)
}

fn fetch_document(
    host: &GuestHost,
    base_url: &str,
    path: &str,
    limit: usize,
) -> Result<String, PluginError> {
    let response = request(host, base_url, path)?;
    let status = response.status()?;
    let headers = response.headers()?;
    let body = read_http_body(&response, limit)?;
    ensure_success(status, &headers, &body, path)?;
    String::from_utf8(body)
        .map_err(|_| common::plugin_error(ErrorKind::Invalid, format!("{path} is not valid UTF-8")))
}

fn request(host: &GuestHost, base_url: &str, path: &str) -> Result<HttpResponse, PluginError> {
    host.http_start(
        Request {
            method: "GET".to_owned(),
            url: format!("{base_url}/{path}"),
            headers: crate::fields(vec![("accept".to_owned(), "application/json".to_owned())]),
            body: Vec::new(),
        },
        &crate::net_options(),
    )
}

fn ensure_success(
    status: u16,
    headers: &Fields,
    body: &[u8],
    document: &str,
) -> Result<(), PluginError> {
    if !(200..300).contains(&status) {
        let mut error = common::upstream_error(status, headers, body);
        error.message = format!("catalog {document} fetch failed: {}", error.message);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn derive_profiles_filters_unsupported_implementations() {
        let body = r#"{
            "made-up": {"id": "made-up", "name": "Made Up", "npm": "@fake/sdk", "api": "https://x"},
            "remote-openai": {"id": "remote-openai", "name": "Remote OpenAI", "npm": "@ai-sdk/openai-compatible", "api": "https://api.remote.test/v1"}
        }"#;
        let providers = derive_profiles(body).expect("index parses");
        assert_eq!(providers.len(), 1);
        let profile = &providers[0];
        assert_eq!(profile.provider_id, "remote-openai");
        assert_eq!(profile.display_name, "Remote OpenAI");
        assert_eq!(profile.catalog_id.as_deref(), Some("remote-openai"));
        assert_eq!(
            profile.implementation.as_deref(),
            Some("@ai-sdk/openai-compatible")
        );
        assert_eq!(
            profile.channels[0].default_base_url.as_deref(),
            Some("https://api.remote.test/v1")
        );
        let form = serde_json::to_value(profile).expect("catalog profile serializes");
        for path in [
            "/channels/0/name",
            "/config_fields/0/label",
            "/config_groups/0/label",
        ] {
            let text = form.pointer(path).expect("localized catalog field");
            for locale in ["en-US", "zh-CN"] {
                assert!(
                    text.get(locale)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                );
            }
        }
        assert_eq!(
            form.pointer("/config_fields/0/group"),
            Some(&serde_json::json!("credentials"))
        );
        assert_eq!(
            form.pointer("/config_groups/0/id"),
            Some(&serde_json::json!("credentials"))
        );
    }

    #[test]
    fn derive_profiles_preserves_catalog_identity_without_embedded_brand_overrides() {
        let body = r#"{
            "openai": {"id": "openai", "name": "OpenAI", "npm": "@ai-sdk/openai"},
            "alibaba-token-plan-cn": {"id": "alibaba-token-plan-cn", "name": "Alibaba Token Plan (China)", "npm": "@ai-sdk/openai-compatible", "api": "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"},
            "meta": {"id": "meta", "name": "Meta", "npm": "@ai-sdk/openai"},
            "perplexity-agent": {"id": "perplexity-agent", "name": "Perplexity Agent", "npm": "@ai-sdk/openai"},
            "unknown-openai": {"id": "unknown-openai", "name": "Unknown", "npm": "@ai-sdk/openai"},
            "anthropic": {"id": "anthropic", "name": "Anthropic", "npm": "@ai-sdk/anthropic"},
            "thinkingmachines": {"id": "thinkingmachines", "name": "Thinking Machines", "npm": "@ai-sdk/anthropic"}
        }"#;
        let profiles = derive_profiles(body).expect("index parses");
        for profile in &profiles {
            assert_eq!(
                profile.catalog_id.as_deref(),
                Some(profile.provider_id.as_str())
            );
            assert!(profile.icon_svg.is_none(), "{}", profile.provider_id);
        }
    }

    #[test]
    fn derive_profiles_rejects_mismatched_ids() {
        let body = r#"{"a": {"id": "b", "name": "B", "npm": "@ai-sdk/openai"}}"#;
        assert!(derive_profiles(body).is_err());
    }

    #[test]
    fn derive_profiles_rejects_index_without_supported_providers() {
        let body = r#"{"x": {"id": "x", "name": "X", "npm": "@fake/sdk"}}"#;
        assert!(derive_profiles(body).is_err());
    }

    #[test]
    fn static_lookup_matches_every_manifest_profile_byte_for_byte() {
        for expected in crate::descriptor().providers {
            let actual = static_profile(&expected.provider_id).unwrap();
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap(),
                "{}",
                expected.provider_id
            );
        }
        assert!(static_profile("openai-clone").is_none());
    }

    #[test]
    fn bootstrap_profiles_cover_the_embedded_catalog() {
        let profiles = bootstrap_profiles();
        assert_eq!(
            profiles.len(),
            crate::metadata::bundled_catalog_profiles().len()
        );
        assert!(profiles.iter().all(|profile| profile.catalog_id.is_some()));
        assert!(
            profiles
                .iter()
                .all(|profile| profile.implementation.is_some())
        );
    }

    #[test]
    fn provider_set_contains_internals_plus_catalog() {
        let set = provider_set(
            derive_profiles(
                r#"{"x": {"id": "x", "name": "X", "npm": "@ai-sdk/openai-compatible"}}"#,
            )
            .expect("index parses"),
        );
        assert!(set.iter().any(|p| p.provider_id == "custom"));
        assert!(set.iter().any(|p| p.provider_id == "x"));
        assert!(!set.iter().any(|p| p.provider_id == "openai"));
    }
}
