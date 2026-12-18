use std::collections::HashMap;
use std::fmt::Write;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stravia_protocol_contract::protocol::{
    ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA, ir::AiErrorKind,
};
use stravia_vendor_common::common;
use stravia_vendor_sdk::net::{Options, Request, keys};
use stravia_vendor_sdk::{
    ErrorKind, GuestHost, LogLevel, PluginError, ProviderSnapshot, SearchRequest, SearchResponse,
    SearchSource, read_http_body,
};

use crate::{business, client, wire};

pub(super) const GROUNDING_HOST: &str = "vertexaisearch.cloud.google.com";
const REDIRECT_CONCURRENCY: usize = 6;
const REDIRECT_BUDGET: Duration = Duration::from_secs(4);
const MAX_SOURCES: usize = 20;
const MAX_ANSWER_BYTES: usize = 64 * 1024;
// CLI 1.5.19 NewCCPARequest 的搜索专用指令；不携带 CLI 的 Agent 提示词或工具。
const SEARCH_INSTRUCTION: &str = "You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar.";

// 对齐 CLI 1.5.19 CodeAssistClient.GetWebSearchResults -> GenerateContent 的外层 JSON 键序与字段：
// GenerateContent 统一填充 userAgent = "antigravity"；web_search 不携带 requestId。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchEnvelope<'a> {
    project: &'a str,
    request: &'a Value,
    model: &'a str,
    user_agent: &'static str,
    request_type: &'static str,
}

fn build_envelope<'a>(project: &'a str, model: &'a str, request: &'a Value) -> SearchEnvelope<'a> {
    SearchEnvelope {
        project,
        request,
        model,
        user_agent: "antigravity",
        request_type: "web_search",
    }
}

/// 使用已发现的搜索模型发起查询并解析引用；模型配置、查询或上游响应无效时返回错误。
pub(crate) fn execute(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    request: SearchRequest,
) -> Result<SearchResponse, PluginError> {
    let limit = source_limit(request.max_sources)?;
    let (model, enterprise) = search_model(provider)?;
    let body = build_request(request, enterprise)?;
    let request = if provider.channel == crate::BUSINESS_CHANNEL {
        business::generate(provider, model, body, business::Call::Search)?
    } else {
        let project = client::project(host, provider)?;
        let envelope = build_envelope(&project, model, &body);
        let body = serde_json::to_vec(&envelope)
            .map_err(|_| invalid("Antigravity search request could not be encoded"))?;
        Request {
            method: "POST".into(),
            url: client::endpoint(provider, "generateContent"),
            headers: client::headers(provider)?,
            body,
        }
    };
    host.emit_started()?;
    let response = client::http_start(host, request)?;
    let status = response.status()?;
    let headers = response.headers()?;
    let body = read_http_body(&response, client::MAX_JSON_BODY)?;
    if !(200..300).contains(&status) {
        return Err(client::upstream_error(status, &headers, &body));
    }
    let value = serde_json::from_slice(&body)
        .map_err(|_| upstream("Antigravity search response is not valid JSON"))?;
    let mut result = decode_response(value, &headers, limit)?;
    resolve_grounding_urls(host, &mut result.sources)?;
    Ok(result)
}

fn is_grounding_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.strip_prefix(GROUNDING_HOST))
        .and_then(|rest| rest.strip_prefix("/grounding-api-redirect/"))
        .is_some_and(|token| {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_=".contains(&b))
        })
}

fn redirect_destination(status: u16, headers: &stravia_vendor_sdk::Fields) -> Option<String> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let mut locations = headers
        .iter()
        .filter(|f| f.name.eq_ignore_ascii_case("location"));
    let location = std::str::from_utf8(&locations.next()?.bytes).ok()?;
    if locations.next().is_some() {
        return None;
    }
    let url = url::Url::parse(location).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str()? != GROUNDING_HOST)
        .then(|| url.into())
}

// 只向固定的中转服务发起匿名请求。Location 仅作为来源数据，不向站点发送请求或授予其网络权限。
fn resolve_grounding_urls(
    host: &GuestHost,
    sources: &mut [SearchSource],
) -> Result<(), PluginError> {
    let mut urls = sources
        .iter_mut()
        .map(|s| &mut s.url)
        .filter(|url| is_grounding_url(url))
        .peekable();
    if urls.peek().is_none() {
        return Ok(());
    }
    let mut options = Options::new();
    options
        .set(keys::HTTP_REDIRECT, "manual")
        .expect("valid redirect policy");
    options
        .set(keys::HTTP_OPTIONAL, "true")
        .expect("valid optional request");
    let start = Instant::now();
    let mut pending = Vec::with_capacity(REDIRECT_CONCURRENCY);
    while urls.peek().is_some() {
        let remaining = REDIRECT_BUDGET.saturating_sub(start.elapsed()).as_millis();
        if remaining == 0 {
            host.log(LogLevel::Debug, "Grounding redirect budget exhausted");
            break;
        }
        options
            .set(keys::HTTP_HEADERS_TIMEOUT, &remaining.to_string())
            .expect("bounded header timeout");
        // http_start 返回在途句柄，先启动整批再等待响应头，避免逐条串行等待。
        for url in urls.by_ref().take(REDIRECT_CONCURRENCY) {
            let response = host.http_start(Request::new("GET", url.as_str()), &options);
            pending.push((url, response));
        }
        for (url, response) in pending.drain(..) {
            let destination = response.and_then(|response| {
                Ok(redirect_destination(
                    response.status()?,
                    &response.headers()?,
                ))
            });
            match destination {
                Ok(Some(destination)) => *url = destination,
                Err(error)
                    if matches!(
                        error.kind,
                        ErrorKind::Cancelled | ErrorKind::DeadlineExceeded
                    ) =>
                {
                    return Err(error);
                }
                Ok(None) | Err(_) => host.log(
                    LogLevel::Debug,
                    "Grounding redirect unavailable; retaining original source",
                ),
            }
        }
    }
    Ok(())
}

fn source_limit(limit: Option<u32>) -> Result<usize, PluginError> {
    match limit {
        None => Ok(MAX_SOURCES),
        Some(limit @ 1..=20) => Ok(limit as usize),
        Some(_) => Err(invalid(
            "Antigravity search requires max_sources between 1 and 20",
        )),
    }
}

fn search_model(provider: &ProviderSnapshot) -> Result<(&str, bool), PluginError> {
    let metadata = provider
        .model_metadata
        .as_ref()
        .and_then(|metadata| metadata.extensions.get("antigravity_search"))
        .ok_or_else(|| invalid("Sync Antigravity models and select a discovered search model"))?;
    let id = metadata
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty() && *id != "*")
        .ok_or_else(|| invalid("Antigravity search model identity is missing"))?;
    // Business 的 model_id 是 experience，搜索工具不由 api_provider 决定。
    if provider.channel == crate::BUSINESS_CHANNEL {
        return Ok((id, true));
    }
    let enterprise = match metadata.get("api_provider") {
        None => false,
        Some(Value::Number(value)) => value.as_i64() == Some(3),
        Some(Value::String(value)) => value == "API_PROVIDER_GOOGLE_VERTEX",
        Some(_) => {
            return Err(invalid(
                "Sync Antigravity models to refresh the search API provider",
            ));
        }
    };
    Ok((id, enterprise))
}

fn build_request(request: SearchRequest, enterprise: bool) -> Result<Value, PluginError> {
    if request.query.trim().is_empty() {
        return Err(invalid("Antigravity search query must not be empty"));
    }
    if request.continuation.is_some() {
        return Err(invalid(
            "Antigravity external search does not support continuation",
        ));
    }
    let mut query = request.query;
    // site: 只指导检索；最终 URL 的允许域名和公网检查仍由宿主强制执行。
    if let Some(domain) = request.allowed_domains.first() {
        if request.allowed_domains.len() == 1 {
            query.push_str(" site:");
            query.push_str(domain);
        } else {
            query.push_str(" (site:");
            query.push_str(domain);
            for domain in &request.allowed_domains[1..] {
                query.push_str(" OR site:");
                query.push_str(domain);
            }
            query.push(')');
        }
    }
    // 对齐 CLI 1.5.20：systemInstruction 保持官方逐字 SEARCH_INSTRUCTION，
    // 不追加 Cite at most 或语言指令；可选 language 仅附在用户 query 中。
    if let Some(language) = request
        .language
        .as_deref()
        .map(str::trim)
        .filter(|language| !language.is_empty())
    {
        query.push_str("\nWrite the summary in this language: ");
        query.push_str(language);
        query.push('.');
    }
    let tool = if enterprise {
        json!({"enterpriseWebSearch": {}})
    } else {
        // 原生构造器的固定值，不是 SearchRequest.max_sources。
        json!({"googleSearch": {"enhancedContent": {"imageSearch": {"maxResultCount": 5}}}})
    };
    Ok(json!({
        "contents": [{"role": "user", "parts": [{"text": query}]}],
        "systemInstruction": {"role": "user", "parts": [{"text": SEARCH_INSTRUCTION}]},
        "tools": [tool],
        "generationConfig": {"candidateCount": 1},
    }))
}

fn decode_response(
    mut value: Value,
    headers: &stravia_vendor_sdk::net::Fields,
    limit: usize,
) -> Result<SearchResponse, PluginError> {
    if let Some(error) = wire::response_error(&value, headers) {
        return Err(error);
    }
    let mut inner = value.get_mut("response").map(Value::take).unwrap_or(value);
    if inner
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !matches!(reason, "" | "BLOCK_REASON_UNSPECIFIED"))
    {
        return Err(common::model_error(
            AiErrorKind::ContentFiltered,
            "Antigravity search was blocked by upstream policy",
        ));
    }
    let candidates = inner
        .get("candidates")
        .and_then(Value::as_array)
        .filter(|candidates| candidates.len() == 1)
        .ok_or_else(|| upstream("Antigravity search requires one completed candidate"))?;
    let candidate = &candidates[0];
    if candidate
        .get("index")
        .is_some_and(|index| index.as_u64() != Some(0))
    {
        return Err(upstream(
            "Antigravity search returned an unexpected candidate",
        ));
    }
    match candidate.get("finishReason").and_then(Value::as_str) {
        Some("STOP") => {}
        Some("SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII") => {
            return Err(common::model_error(
                AiErrorKind::ContentFiltered,
                "Antigravity search was blocked by upstream policy",
            ));
        }
        _ => {
            return Err(upstream(
                "Antigravity search did not return a completed answer",
            ));
        }
    }
    let (answer, sources) = render_answer(candidate, limit)?;
    let limitations = if sources.is_empty() {
        vec!["No web sources were provided for this answer. Treat it as unverified.".into()]
    } else {
        Vec::new()
    };
    let usage = if inner.get("usageMetadata").is_some() {
        wire::normalize_final_usage(&mut inner);
        let metadata = inner.get_mut("usageMetadata").map(Value::take);
        stravia_vendor_common::ensure_native_platform();
        let bytes = serde_json::to_vec(&json!({"usageMetadata": metadata}))
            .map_err(|_| upstream("Antigravity search usage metadata could not be serialized"))?;
        Some(
            stravia_vendor_sdk::codec::decode_response(
                &GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.to_string(),
                &bytes,
                None,
            )
            .map_err(|err| err.into_response_plugin_error())?
            .usage,
        )
    } else {
        None
    };
    Ok(SearchResponse {
        answer,
        sources,
        limitations,
        usage,
    })
}

fn render_answer(
    candidate: &Value,
    limit: usize,
) -> Result<(String, Vec<SearchSource>), PluginError> {
    let parts = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .ok_or_else(|| upstream("Antigravity search returned no summary"))?;
    let mut rendered_parts = Vec::with_capacity(parts.len());
    let mut text_bytes = 0usize;
    let mut has_summary = false;
    for part in parts {
        let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
        let visible =
            !text.is_empty() && part.get("thought").and_then(Value::as_bool) != Some(true);
        // 隐藏文本只参与引用校验，没有可写入答案的偏移。
        rendered_parts.push((visible.then_some(text_bytes), text));
        if visible {
            text_bytes += text.len();
            has_summary = has_summary || !text.trim().is_empty();
        }
    }
    if !has_summary || text_bytes > MAX_ANSWER_BYTES {
        return Err(upstream("Antigravity search summary is empty or too large"));
    }
    // 没有引用时仍交付可见文本；已返回的引用必须逐条通过校验。
    let grounding = match candidate.get("groundingMetadata") {
        None => None,
        Some(Value::Object(fields)) => Some(fields),
        Some(_) => {
            return Err(upstream(
                "Antigravity search returned invalid grounding metadata",
            ));
        }
    };
    let entries = |key: &str| match grounding.and_then(|fields| fields.get(key)) {
        None => Ok(&[][..]),
        Some(Value::Array(items)) => Ok(items.as_slice()),
        Some(_) => Err(upstream(
            "Antigravity search returned invalid grounding entries",
        )),
    };
    let chunks = entries("groundingChunks")?;
    let supports = entries("groundingSupports")?;
    let mut sources: Vec<SearchSource> = Vec::new();
    let mut source_by_url: HashMap<&str, usize> = HashMap::new();
    let mut citations = Vec::new();
    for support in supports {
        let segment = support
            .get("segment")
            .ok_or_else(|| upstream("Antigravity search citation omitted its segment"))?;
        let part_index = optional_index(segment, "partIndex")?;
        let &(base, text) = rendered_parts
            .get(part_index)
            .ok_or_else(|| upstream("Antigravity search citation references an unknown part"))?;
        if text.is_empty() {
            return Err(upstream(
                "Antigravity search citation references a non-text part",
            ));
        }
        let start = optional_index(segment, "startIndex")?;
        let end = segment
            .get("endIndex")
            .and_then(Value::as_u64)
            .and_then(|end| usize::try_from(end).ok())
            .ok_or_else(|| upstream("Antigravity search citation omitted its byte range"))?;
        // 私有 master 与 Google content.proto 均以原始 Part 的 UTF-8 byte 计数。
        let slice = text
            .get(start..end)
            .filter(|slice| !slice.is_empty())
            .ok_or_else(|| {
                upstream("Antigravity search citation has an invalid UTF-8 byte range")
            })?;
        if segment
            .get("text")
            .is_some_and(|value| value.as_str() != Some(slice))
        {
            return Err(upstream(
                "Antigravity search citation text does not match its byte range",
            ));
        }
        let indices = support
            .get("groundingChunkIndices")
            .and_then(Value::as_array)
            .filter(|indices| !indices.is_empty())
            .ok_or_else(|| upstream("Antigravity search citation has no source references"))?;
        for index in indices {
            let chunk = index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| chunks.get(index))
                .ok_or_else(|| {
                    upstream("Antigravity search citation references an unknown source")
                })?;
            let web = chunk.get("web").ok_or_else(|| {
                upstream("Antigravity search citation is not grounded in a web source")
            })?;
            let url = web
                .get("uri")
                .and_then(Value::as_str)
                .filter(|url| !url.trim().is_empty())
                .ok_or_else(|| upstream("Antigravity search source omitted its URL"))?;
            let Some(base) = base else { continue };
            let source_index = if let Some(index) = source_by_url.get(url) {
                *index
            } else {
                if sources.len() == limit {
                    return Err(upstream(
                        "Antigravity search exceeded its cited source limit",
                    ));
                }
                let index = sources.len();
                sources.push(SearchSource {
                    id: format!("g{}", index + 1),
                    url: url.to_owned(),
                    title: web
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(str::to_owned),
                    snippet: None,
                    published_at: None,
                });
                source_by_url.insert(url, index);
                index
            };
            citations.push((base + end, source_index));
        }
    }
    citations.sort_unstable();
    citations.dedup();
    let mut citations = citations.into_iter().peekable();
    let mut answer = String::with_capacity(text_bytes + citations.len() * 10);
    for (base, text) in rendered_parts {
        let Some(base) = base else { continue };
        let mut position = 0;
        while let Some(&(offset, source_index)) = citations.peek() {
            if offset > base + text.len() {
                break;
            }
            let local_offset = offset - base;
            answer.push_str(&text[position..local_offset]);
            write!(answer, "[sc:{}]", sources[source_index].id)
                .expect("writing to a String cannot fail");
            position = local_offset;
            citations.next();
        }
        answer.push_str(&text[position..]);
    }
    if answer.len() > MAX_ANSWER_BYTES || answer.trim().is_empty() {
        return Err(upstream(
            "Antigravity search cited summary is empty or too large",
        ));
    }
    Ok((answer, sources))
}

fn optional_index(value: &Value, key: &str) -> Result<usize, PluginError> {
    match value.get(key) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| upstream("Antigravity search citation has an invalid index")),
    }
}

fn invalid(message: &str) -> PluginError {
    common::plugin_error(ErrorKind::Invalid, message)
}

fn upstream(message: &str) -> PluginError {
    common::model_error(AiErrorKind::ServerError, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> Value {
        json!({"response": {"candidates": [{
            "finishReason": "STOP",
            "content": {"parts": [
                {"text": "private reasoning", "thought": true},
                {"text": "你好。"},
                {"text": "Second."}
            ]},
            "groundingMetadata": {
                "groundingChunks": [
                    {"web": {"uri": "https://example.com/a", "title": "First"}},
                    {"web": {"uri": "https://example.com/a", "title": "Duplicate"}},
                    {"web": {"uri": "https://example.org/b", "title": "Second"}}
                ],
                "groundingSupports": [
                    {"segment": {"partIndex": 2, "endIndex": 7, "text": "Second."}, "groundingChunkIndices": [2]},
                    {"segment": {"partIndex": 1, "endIndex": 9, "text": "你好。"}, "groundingChunkIndices": [0, 1, 0]}
                ]
            }
        }]}})
    }

    #[test]
    fn only_grounding_tokens_are_requested_and_only_web_destinations_are_published() {
        for url in [
            "https://example.org/grounding-api-redirect/X",
            "https://vertexaisearch.cloud.google.com.evil.test/grounding-api-redirect/X",
            "https://vertexaisearch.cloud.google.com/grounding-api-redirect/../other",
            "https://vertexaisearch.cloud.google.com/grounding-api-redirect/",
            "http://vertexaisearch.cloud.google.com/grounding-api-redirect/X",
        ] {
            assert!(!is_grounding_url(url), "{url}");
        }
        let mut headers = stravia_vendor_sdk::Fields::new();
        assert_eq!(redirect_destination(302, &headers), None);
        for location in [
            "javascript:alert(1)",
            "https://user@example.org",
            "/other",
            "https://vertexaisearch.cloud.google.com/again",
        ] {
            headers.set("Location", location);
            assert_eq!(redirect_destination(302, &headers), None);
        }
        headers.set("Location", "https://example.org/a");
        assert_eq!(redirect_destination(200, &headers), None);
        headers.append("location", "https://example.org/b");
        assert_eq!(redirect_destination(307, &headers), None);
    }

    #[test]
    fn citations_use_part_local_utf8_bytes_and_deduplicate_sources() {
        let result = decode_response(response(), &Default::default(), 20).unwrap();
        assert_eq!(result.answer, "你好。[sc:g2]Second.[sc:g1]");
        assert_eq!(
            result
                .sources
                .iter()
                .map(|source| source.url.as_str())
                .collect::<Vec<_>>(),
            ["https://example.org/b", "https://example.com/a"]
        );
        assert!(result.usage.is_none());
    }

    #[test]
    fn malformed_grounding_never_becomes_a_successful_search() {
        let cases = [
            ("/response/candidates/0/groundingMetadata", Value::Null),
            (
                "/response/candidates/0/groundingMetadata/groundingSupports",
                json!({}),
            ),
            (
                "/response/candidates/0/groundingMetadata/groundingChunks",
                json!([]),
            ),
            (
                "/response/candidates/0/groundingMetadata/groundingSupports/0/segment/endIndex",
                json!(8),
            ),
            (
                "/response/candidates/0/groundingMetadata/groundingSupports/1/segment/endIndex",
                json!(2),
            ),
            (
                "/response/candidates/0/groundingMetadata/groundingSupports/0/segment/text",
                json!("invented"),
            ),
            (
                "/response/candidates/0/groundingMetadata/groundingSupports/0/groundingChunkIndices/0",
                json!(99),
            ),
            ("/response/candidates/0/finishReason", json!("MAX_TOKENS")),
        ];
        for (path, replacement) in cases {
            let mut value = response();
            *value.pointer_mut(path).unwrap() = replacement;
            assert!(
                decode_response(value, &Default::default(), 20).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn grounded_whitespace_is_not_a_search_answer() {
        let mut value = response();
        *value
            .pointer_mut("/response/candidates/0/content/parts")
            .unwrap() = json!([{"text": " \n"}]);
        *value
            .pointer_mut("/response/candidates/0/groundingMetadata/groundingSupports")
            .unwrap() = json!([
            {"segment": {"endIndex": 2}, "groundingChunkIndices": [0]}
        ]);
        assert!(decode_response(value, &Default::default(), 20).is_err());
    }

    #[test]
    fn source_limit_is_enforced_without_removing_citations() {
        assert!(decode_response(response(), &Default::default(), 1).is_err());
    }

    #[test]
    fn broken_thought_citations_do_not_pass_as_missing_evidence() {
        let mut value = response();
        value["response"]["candidates"][0]["groundingMetadata"] = json!({
            "groundingSupports": [
                {"segment": {"partIndex": 0, "endIndex": 17}, "groundingChunkIndices": [0]}
            ]
        });
        assert!(decode_response(value, &Default::default(), 20).is_err());
    }

    #[test]
    fn missing_or_thought_only_citations_leave_visible_text_unverified() {
        for grounding in [
            json!({}),
            json!({"webSearchQueries": ["query"], "groundingSupports": []}),
            json!({
                "groundingChunks": [{"web": {"uri": "https://example.org"}}],
                "groundingSupports": [
                    {"segment": {"partIndex": 0, "endIndex": 17}, "groundingChunkIndices": [0]}
                ]
            }),
        ] {
            let mut value = response();
            value["response"]["candidates"][0]["groundingMetadata"] = grounding;
            let result = decode_response(value, &Default::default(), 20).unwrap();
            assert_eq!(result.answer, "你好。Second.");
            assert!(result.sources.is_empty());
            assert!(result.limitations.iter().any(|s| s.contains("unverified")));
        }
    }

    #[test]
    fn search_envelope_matches_cli_1_5_20_shape_and_verbatim_instruction() {
        let body = build_request(
            SearchRequest {
                query: "rust".into(),
                allowed_domains: vec!["rust-lang.org".into()],
                max_sources: Some(5),
                language: Some("zh-CN".into()),
                continuation: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            SEARCH_INSTRUCTION
        );
        assert_eq!(
            body["contents"][0]["parts"][0]["text"],
            "rust site:rust-lang.org\nWrite the summary in this language: zh-CN."
        );
        let raw = serde_json::to_string(&build_envelope(
            "synth-project",
            "gemini-3.5-flash-lite",
            &body,
        ))
        .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["userAgent"], "antigravity");
        assert_eq!(parsed["requestType"], "web_search");
        assert!(parsed.get("requestId").is_none());
        let project_pos = raw.find("\"project\"").unwrap();
        let request_pos = raw.find("\"request\"").unwrap();
        let model_pos = raw.find("\"model\"").unwrap();
        let ua_pos = raw.find("\"userAgent\"").unwrap();
        let type_pos = raw.find("\"requestType\"").unwrap();
        assert!(
            project_pos < request_pos
                && request_pos < model_pos
                && model_pos < ua_pos
                && ua_pos < type_pos
        );
    }
}
