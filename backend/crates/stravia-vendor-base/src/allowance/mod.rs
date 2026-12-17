mod billing;
mod clinepass;
mod parsers;

use serde_json::Value;
use stravia_vendor_sdk::net::Request;
use stravia_vendor_sdk::{
    AllowanceRequest, AllowanceResponse, ErrorKind, GuestHost, PluginError, ProviderSnapshot,
    read_http_body,
};

use parsers::Monitor;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub(crate) fn supports(vendor_id: &str, channel: &str) -> bool {
    clinepass::supports(vendor_id, channel) || monitor_for(vendor_id, channel).is_some()
}

pub(crate) fn execute(
    vendor_id: &str,
    host: &GuestHost,
    provider: ProviderSnapshot,
    request: AllowanceRequest,
) -> Result<AllowanceResponse, PluginError> {
    if clinepass::supports(vendor_id, provider.channel.as_str()) {
        return clinepass::execute(host, &provider, request);
    }
    let monitor = monitor_for(vendor_id, provider.channel.as_str()).ok_or_else(|| {
        error(
            ErrorKind::Unsupported,
            "allowance is not supported for this provider channel",
            None,
        )
    })?;
    let credential = credential_for(&provider)?;
    let response = host.http_start(request_for(monitor, credential), &crate::net_options())?;
    let status = response.status()?;
    if !(200..300).contains(&status) {
        return Err(status_error(status));
    }
    let body = read_http_body(&response, MAX_RESPONSE_BYTES)?;
    parsers::parse(monitor, &body).map_err(|()| invalid_response())
}

fn monitor_for(vendor_id: &str, channel: &str) -> Option<Monitor> {
    match (vendor_id, channel) {
        ("github-copilot", "default") => Some(Monitor::GitHubCopilot),
        ("kimi-for-coding", "default") => Some(Monitor::KimiCoding),
        ("nano-gpt", "default") => Some(Monitor::NanoGpt),
        ("zai-coding-plan", "default") => Some(Monitor::ZaiCodingPlan),
        ("zhipuai-coding-plan", "default") => Some(Monitor::ZhipuAiCodingPlan),
        ("minimax-coding-plan", "default") => Some(Monitor::MiniMaxCodingPlan),
        ("minimax-cn-coding-plan", "default") => Some(Monitor::MiniMaxCnCodingPlan),
        ("wafer.ai", "default") => Some(Monitor::Wafer),
        ("opencode-go", "default") => Some(Monitor::OpenCodeGo),
        ("crof", "default") => Some(Monitor::Crof),
        ("deepseek", "default") => Some(Monitor::DeepSeek),
        ("neuralwatt", "default") => Some(Monitor::NeuralWatt),
        _ => None,
    }
}

fn credential_for(provider: &ProviderSnapshot) -> Result<&str, PluginError> {
    ["access_token", "apiKey", "token"]
        .into_iter()
        .find_map(|key| provider.credentials.get(key).and_then(string_value))
        .ok_or_else(|| error(ErrorKind::Auth, "provider credential is missing", None))
}

fn string_value(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn request_for(monitor: Monitor, credential: &str) -> Request {
    let url = match monitor {
        Monitor::GitHubCopilot => "https://api.github.com/copilot_internal/user",
        Monitor::KimiCoding => "https://api.kimi.com/coding/v1/usages",
        Monitor::NanoGpt => "https://nano-gpt.com/api/subscription/v1/usage",
        Monitor::ZaiCodingPlan => "https://api.z.ai/api/monitor/usage/quota/limit",
        Monitor::ZhipuAiCodingPlan => "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
        Monitor::MiniMaxCodingPlan => {
            "https://api.minimax.io/backend/account/token_plan/remains_percent"
        }
        Monitor::MiniMaxCnCodingPlan => {
            "https://api.minimax.cn/backend/account/token_plan/remains_percent"
        }
        Monitor::Wafer => "https://pass.wafer.ai/v1/inference/quota",
        Monitor::OpenCodeGo => "https://opencode.ai/inference/go/v1/usage",
        Monitor::Crof => "https://crof.ai/usage_api/",
        Monitor::DeepSeek => "https://api.deepseek.com/user/balance",
        Monitor::NeuralWatt => "https://api.neuralwatt.com/v1/quota",
    };
    let mut headers = base_headers(monitor, credential);
    match monitor {
        Monitor::GitHubCopilot => {
            headers.push(("editor-version".into(), "vscode/1.141.1".into()));
            headers.push(("x-github-api-version".into(), "2025-04-01".into()));
        }
        Monitor::OpenCodeGo => {
            headers.push(("user-agent".into(), crate::OPENCODE_USER_AGENT.into()))
        }
        _ => {}
    }
    Request {
        method: "GET".into(),
        url: url.into(),
        headers: crate::fields(headers),
        body: Vec::new(),
    }
}

fn base_headers(monitor: Monitor, credential: &str) -> Vec<(String, String)> {
    let authorization = if monitor == Monitor::GitHubCopilot {
        format!("token {credential}")
    } else {
        format!("Bearer {credential}")
    };
    vec![
        ("authorization".into(), authorization),
        ("accept".into(), "application/json".into()),
    ]
}

fn status_error(status: u16) -> PluginError {
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        _ => ErrorKind::upstream_unknown(),
    };
    error(kind, "upstream allowance request failed", Some(status))
}

fn invalid_response() -> PluginError {
    error(
        ErrorKind::upstream_unknown(),
        "upstream allowance response has an unsupported shape",
        None,
    )
}

fn error(kind: ErrorKind, message: &str, upstream_status: Option<u16>) -> PluginError {
    PluginError {
        kind,
        message: message.into(),
        upstream_status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_go_allowance_uses_inference_endpoint_and_versioned_user_agent() {
        let request = request_for(Monitor::OpenCodeGo, "oc_sk_test");
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "https://opencode.ai/inference/go/v1/usage");
        assert!(request.headers.iter().any(|field| {
            field.name.eq_ignore_ascii_case("user-agent")
                && field.bytes == crate::OPENCODE_USER_AGENT.as_bytes()
        }));
    }

    #[test]
    fn minimax_allowance_uses_official_percent_endpoints() {
        for (monitor, host) in [
            (Monitor::MiniMaxCodingPlan, "api.minimax.io"),
            (Monitor::MiniMaxCnCodingPlan, "api.minimax.cn"),
        ] {
            let request = request_for(monitor, "sk-cp-test");
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.url,
                format!("https://{host}/backend/account/token_plan/remains_percent")
            );
            assert!(request.headers.iter().any(|field| {
                field.name.eq_ignore_ascii_case("authorization")
                    && field.bytes == b"Bearer sk-cp-test"
            }));
        }
    }
}
