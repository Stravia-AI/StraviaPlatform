//! agy Business / Teams：许可证决定项目、区域与套餐，不使用个人账号的项目或路由缓存。
use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stravia_vendor_common::common::plugin_error;
use stravia_vendor_sdk::{
    ErrorKind, GuestHost, OriginDeclaration, OriginHost, PluginError, ProviderSnapshot,
    net::{Fields, Request},
};
use uuid::Uuid;

use crate::client;

pub(super) const HOST: &str = "businessaicode.googleapis.com";
pub(super) const BASE_URL: &str = "https://businessaicode.googleapis.com";

// 仅授权服务自己的两种区域域名；运行时不接受许可证携带的 URL。
pub(super) fn regional_origins() -> impl Iterator<Item = OriginDeclaration> {
    [
        r"[a-z]+-[a-z]+[0-9]+-businessaicode\.googleapis\.com",
        r"businessaicode\.[a-z]+\.rep\.googleapis\.com",
    ]
    .into_iter()
    .map(|regex| OriginDeclaration {
        scheme: "https".into(),
        host: OriginHost::Regex {
            regex: regex.into(),
        },
        port: None,
    })
}

fn invalid(message: &str) -> PluginError {
    plugin_error(ErrorKind::Invalid, message)
}

fn valid_location(location: &str) -> bool {
    let letters = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase());
    if location.len() > 48 {
        return false;
    }
    match location.split_once('-') {
        None => letters(location),
        Some((area, region)) => {
            let prefix = region.trim_end_matches(|c: char| c.is_ascii_digit());
            letters(area) && letters(prefix) && prefix.len() < region.len()
        }
    }
}

fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 63
        && !project.starts_with('-')
        && !project.ends_with('-')
        && project
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn valid_tier(tier: &str) -> bool {
    !tier.is_empty()
        && tier.len() <= 128
        && tier
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// 只允许选择服务返回的许可证。选择器本身既不是目标地址，也不是项目授权。
#[derive(Default)]
pub(super) struct Selection<'a> {
    project: Option<&'a str>,
    location: Option<&'a str>,
    tier: Option<&'a str>,
}

impl<'a> Selection<'a> {
    pub(super) fn split(input: &'a str) -> Result<(&'a str, Self), PluginError> {
        let Some((secret, target)) = input.trim().split_once(' ') else {
            return Ok((input.trim(), Self::default()));
        };
        let mut parts = target.trim().split('/');
        let selection = Self {
            project: parts.next(),
            location: parts.next(),
            tier: parts.next(),
        };
        if !selection.project.is_some_and(valid_project)
            || selection.location.is_some_and(|v| !valid_location(v))
            || selection.tier.is_some_and(|v| !valid_tier(v))
            || parts.next().is_some()
        {
            return Err(invalid(
                "Enter a Business project ID or PROJECT_ID/LOCATION/TIER after the credential",
            ));
        }
        Ok((secret, selection))
    }

    fn matches(&self, binding: &Binding<'_>) -> bool {
        self.project.is_none_or(|v| v == binding.project)
            && self.location.is_none_or(|v| v == binding.location)
            && self.tier.is_none_or(|v| v == binding.tier)
    }
}

pub(super) struct Binding<'a> {
    project: &'a str,
    location: &'a str,
    tier: &'a str,
}

impl<'a> Binding<'a> {
    fn new(project: &'a str, location: &'a str, tier: &'a str) -> Option<Self> {
        (valid_project(project) && valid_location(location) && valid_tier(tier)).then_some(Self {
            project,
            location,
            tier,
        })
    }

    pub(super) fn from_provider(provider: &'a ProviderSnapshot) -> Result<Self, PluginError> {
        let field = |key| client::credential(provider, key).unwrap_or_default();
        Self::new(field("project_id"), field("location"), field("user_tier")).ok_or_else(|| {
            plugin_error(ErrorKind::Auth, "Antigravity Business license is missing or invalid; authorize this connection again")
        })
    }

    fn endpoint(&self, rpc: &str) -> String {
        let location = self.location;
        let host = match location {
            "global" => HOST.to_owned(),
            region if region.contains('-') => format!("{region}-businessaicode.googleapis.com"),
            area => format!("businessaicode.{area}.rep.googleapis.com"),
        };
        format!(
            "https://{host}/v1beta/projects/{}/locations/{location}:{rpc}",
            self.project
        )
    }

    fn finish_headers(&self, mut headers: Fields) -> Fields {
        headers.append("X-Goog-User-Project", self.project.as_bytes());
        headers.append("Accept-Encoding", b"gzip".as_slice());
        headers
    }
}

fn bind_license(
    values: &mut BTreeMap<String, Value>,
    payload: &Value,
    selection: &Selection<'_>,
) -> Result<(), PluginError> {
    let licenses = match payload.get("licenses") {
        Some(Value::Array(list)) => list.as_slice(),
        None if payload.is_object() => &[],
        _ => {
            return Err(plugin_error(
                ErrorKind::upstream_unknown(),
                "Malformed Business license list",
            ));
        }
    };
    let mut matched = None;
    for license in licenses {
        let string = |key: &str| license.get(key).and_then(Value::as_str).unwrap_or_default();
        let location = match license.get("location") {
            None => "global",
            Some(Value::String(location)) if location.is_empty() => "global",
            _ => string("location"),
        };
        let Some(binding) = Binding::new(string("projectId"), location, string("userTier")) else {
            return Err(plugin_error(
                ErrorKind::upstream_unknown(),
                "Business license has an invalid project, location or tier",
            ));
        };
        if selection.matches(&binding) && matched.replace((binding, license)).is_some() {
            return Err(invalid(
                "Multiple Business licenses match; specify PROJECT_ID/LOCATION/TIER after the credential",
            ));
        }
    }
    if payload
        .get("unreachable")
        .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
        && (matched.is_none() || selection.location.is_none())
    {
        return Err(plugin_error(
            ErrorKind::upstream_unknown(),
            "Business license discovery is incomplete",
        ));
    }
    let Some((binding, license)) = matched else {
        return Err(invalid(
            "No matching Antigravity Business license was found",
        ));
    };
    values.insert("project_id".into(), json!(binding.project));
    values.insert("location".into(), json!(binding.location));
    values.insert("user_tier".into(), json!(binding.tier));
    for (field, key) in [
        ("tierDisplayName", "tier_display_name"),
        ("organizationDisplayName", "organization_display_name"),
    ] {
        if let Some(text) = license
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            values.insert(key.into(), json!(text));
        }
    }
    Ok(())
}

pub(super) fn authorize(
    host: &GuestHost,
    values: &mut BTreeMap<String, Value>,
    selection: &Selection<'_>,
) -> Result<(), PluginError> {
    let token = values
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| plugin_error(ErrorKind::Auth, "Business access token is missing"))?;
    let mut headers = client::cli_headers(token, client::LOGIN_UA, false, "business")?;
    headers.append("Accept-Encoding", b"gzip".as_slice());
    let payload = client::request_json(
        host,
        "GET",
        format!("{BASE_URL}/v1beta:fetchLicenses"),
        headers,
        Vec::new(),
    )?;
    bind_license(values, &payload, selection)
}

fn get(host: &GuestHost, provider: &ProviderSnapshot, rpc: &str) -> Result<Value, PluginError> {
    let binding = Binding::from_provider(provider)?;
    let url = format!(
        "{}?entitlement.userTier={}",
        binding.endpoint(rpc),
        binding.tier
    );
    let headers = client::cli_headers(
        client::access_token(provider)?,
        client::BUSINESS_INVENTORY_UA,
        false,
        "business",
    )?;
    client::request_json(
        host,
        "GET",
        url,
        binding.finish_headers(headers),
        Vec::new(),
    )
}

pub(super) fn fetch_config(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<Value, PluginError> {
    get(host, provider, "fetchConfig")
}

pub(super) fn fetch_quota(
    host: &GuestHost,
    provider: &ProviderSnapshot,
) -> Result<Value, PluginError> {
    get(host, provider, "fetchQuotaStatus")
}

pub(super) enum Call<'a> {
    Agent {
        trajectory_id: Uuid,
        request_id: &'a str,
    },
    Search,
    Image,
}

pub(super) fn generate(
    provider: &ProviderSnapshot,
    experience: &str,
    mut body: Value,
    call: Call<'_>,
) -> Result<Request, PluginError> {
    let binding = Binding::from_provider(provider)?;
    let mut headers = client::cli_headers(
        client::access_token(provider)?,
        client::BUSINESS_ACP_UA,
        true,
        "business",
    )?;
    let rpc = match call {
        Call::Agent {
            trajectory_id,
            request_id,
        } => {
            // 同一用户轮的工具续跑共用 Prompt ID；不同分叉不能复用上游关联标识。
            let logical = provider
                .operation_metadata
                .get("logical_turn_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("Antigravity requires a trusted logical turn"))?;
            let digest = Sha256::new()
                .chain_update(trajectory_id.as_bytes())
                .chain_update(logical)
                .finalize();
            let prompt =
                Uuid::from_bytes(digest[..16].try_into().expect("SHA-256 prefix")).simple();
            headers.append("X-Aicode-Prompt-Id", prompt.to_string().into_bytes());
            headers.append("X-Aicode-Request-Id", request_id.as_bytes());
            headers.append(
                "X-Aicode-Trajectory-Id",
                trajectory_id.to_string().into_bytes(),
            );
            "streamGenerateContent?alt=sse"
        }
        Call::Search => "generateContent",
        Call::Image => {
            let id = crate::media_generation::request_id(
                chrono::Utc::now().timestamp_millis(),
                Uuid::new_v4(),
            );
            headers.append("X-Aicode-Request-Id", id.into_bytes());
            "generateContent"
        }
    };
    body["aicode"] = json!({"experience": experience});
    body["entitlement"] = json!({"userTier": binding.tier});
    if let Some(config) = body.get_mut("generationConfig") {
        crate::aicode::align_generation_config(config);
    }
    Ok(Request {
        method: "POST".into(),
        url: binding.endpoint(rpc),
        headers: binding.finish_headers(headers),
        body: serde_json::to_vec(&body)
            .map_err(|_| invalid("Business request could not be encoded"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_must_resolve_uniquely_without_changing_project_on_failure() {
        let payload = json!({"licenses":[
            {"projectId":"team","userTier":"standard","location":"us"},
            {"projectId":"team","userTier":"premium","location":"eu"},
            {"projectId":"other","userTier":"premium"}
        ]});
        let mut values = BTreeMap::new();
        for input in ["code", "code team", "code unknown", "code team/us/premium"] {
            let (_, selection) = Selection::split(input).unwrap();
            assert!(bind_license(&mut values, &payload, &selection).is_err());
            assert!(values.is_empty());
        }
        let (_, selection) = Selection::split("code team/eu/premium").unwrap();
        bind_license(&mut values, &payload, &selection).unwrap();
        assert_eq!(values["location"], "eu");
        assert_eq!(values["user_tier"], "premium");
        let (_, other) = Selection::split("code other").unwrap();
        bind_license(&mut values, &payload, &other).unwrap();
        assert_eq!(values["location"], "global");
        for bad in [
            json!({}),
            json!({"licenses":[]}),
            json!({"licenses":[{"userTier":"premium"}]}),
            json!({"licenses":[{"projectId":"team","userTier":"standard"}],"unreachable":["eu"]}),
        ] {
            assert!(bind_license(&mut values, &bad, &Selection::default()).is_err());
            assert_eq!(values["project_id"], "other");
        }
    }

    #[test]
    fn license_fields_cannot_change_authority_path_or_query() {
        for (location, host) in [
            ("global", HOST),
            ("us-central1", "us-central1-businessaicode.googleapis.com"),
            (
                "northamerica-northeast1",
                "northamerica-northeast1-businessaicode.googleapis.com",
            ),
            ("us", "businessaicode.us.rep.googleapis.com"),
            ("europe", "businessaicode.europe.rep.googleapis.com"),
        ] {
            let binding = Binding::new("project", location, "tier").unwrap();
            assert_eq!(
                binding.endpoint("fetchConfig"),
                format!("https://{host}/v1beta/projects/project/locations/{location}:fetchConfig")
            );
        }
        for bad in [
            "", "../other", "evil.com", "us:8080", "a@evil", "a?x=1", "a&b", "bad\r\n",
        ] {
            assert!(Binding::new(bad, "us", "tier").is_none());
            assert!(Binding::new("team", bad, "tier").is_none());
            assert!(Binding::new("team", "us", bad).is_none());
        }
    }
}
