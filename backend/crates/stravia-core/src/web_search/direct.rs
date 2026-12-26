//! Synchronous Search Report delivery, independent of CLI and inference tools.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_web_access_contract::read_path::{MAX_ALLOWED_DOMAINS, MAX_SEARCH_TEXT_BYTES};
use stravia_web_search::{
    PublicSearchRequest, SearchReport, WebSearchError, execute_public_search,
};

use super::host::SearchHost;
use crate::Gateway;
use crate::db::models::RouteConfig;
use crate::error::{AccessDenial, GatewayError, TimeoutPhase};
use crate::interaction_observation::{
    AdmissionFacts, IngressObserver, RunEvent, RunOutcome, RunStart,
};
use crate::policy::{PolicyCapability, PolicyRequestContext};
use crate::proxy::context::RequestContext;
use crate::proxy::security::AuthenticatedPrincipal;

/// Protocol label shared by ingress and run observations.
pub(crate) const PROTOCOL: &str = "stravia.web_search";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    query: String,
    #[serde(default, deserialize_with = "bounded_domains")]
    allowed_domains: Vec<String>,
}

// Reject the 21st element while decoding, before a large array of short strings
// can amplify even a bounded request into hundreds of thousands of allocations.
fn bounded_domains<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Vec<String>, D::Error> {
    struct Domains;

    impl<'de> serde::de::Visitor<'de> for Domains {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "an array of at most {MAX_ALLOWED_DOMAINS} domains"
            )
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut entries: A,
        ) -> Result<Self::Value, A::Error> {
            let mut domains = Vec::new();
            while domains.len() < MAX_ALLOWED_DOMAINS {
                let Some(domain) = entries.next_element()? else {
                    return Ok(domains);
                };
                domains.push(domain);
            }
            if entries.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::invalid_length(
                    MAX_ALLOWED_DOMAINS + 1,
                    &self,
                ));
            }
            Ok(domains)
        }
    }
    decoder.deserialize_seq(Domains)
}

/// Decode a bounded JSON object and validate query bytes and raw domain count before admission.
pub(crate) fn decode(body: &[u8]) -> Result<PublicSearchRequest, GatewayError> {
    let invalid = || {
        GatewayError::bad_request(
            "invalid_input",
            "Expected query and optional allowed_domains",
        )
    };
    // Serde also accepts positional arrays for structs. Only objects are public.
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(invalid());
    }
    let input: SearchInput = serde_json::from_slice(body).map_err(|_| invalid())?;
    if input.query.len() > MAX_SEARCH_TEXT_BYTES || input.query.trim().is_empty() {
        return Err(GatewayError::bad_request(
            "invalid_input",
            "query must be nonblank and at most 64 KiB",
        ));
    }
    let allowed_domains = if input.allowed_domains.is_empty() {
        None
    } else {
        let domains = stravia_web_access_contract::normalize_domains(input.allowed_domains)
            .map_err(|_| GatewayError::bad_request("invalid_input", "Invalid allowed_domains"))?;
        if domains.is_empty() {
            return Err(GatewayError::bad_request(
                "invalid_input",
                "Invalid allowed_domains",
            ));
        }
        Some(domains)
    };
    Ok(PublicSearchRequest {
        query: input.query,
        previous_turn_id: None,
        allowed_domains,
    })
}

fn forbidden() -> GatewayError {
    GatewayError::Forbidden {
        reason: AccessDenial::Custom("Web Search is unavailable for this project".into()),
    }
}

fn search_error(error: WebSearchError) -> GatewayError {
    match error.code.as_str() {
        "invalid_input" => GatewayError::bad_request("invalid_input", error.message),
        "authorization_failed" | "web_search_unavailable" | "disabled" => forbidden(),
        "cancelled" => GatewayError::ClientCancelled,
        "deadline_exceeded" => GatewayError::UpstreamTimeout {
            phase: TimeoutPhase::Total,
        },
        "upstream_failed" | "invalid_report" => {
            GatewayError::upstream_status("Web Search", 502, None)
        }
        _ => GatewayError::provider_unavailable("Web Search", error.message),
    }
}

/// Authenticated and admitted search; can start only one root execution.
pub(crate) struct AdmittedSearch {
    auth: AuthenticatedPrincipal,
    request: PublicSearchRequest,
    route: RouteConfig,
}

/// Verify capability policy and effective route, then charge one root RPM slot
/// only after both project and key spending checks pass.
pub(crate) async fn admit(
    gateway: &Gateway,
    ingress: &mut IngressObserver,
    auth: AuthenticatedPrincipal,
    request: PublicSearchRequest,
) -> Result<AdmittedSearch, GatewayError> {
    let key_id = auth.principal.api_key_id().expect("authenticated API key");
    let capability = PolicyCapability::WebSearch;
    let policy = gateway
        .policy_resolver
        .resolve(&PolicyRequestContext::capability(
            key_id,
            &auth.project_id,
            capability,
        ))
        .await
        .map_err(|denial| {
            if denial.status == 403 {
                forbidden()
            } else {
                GatewayError::provider_unavailable("Web Search", "Policy unavailable")
            }
        })?;
    if !policy.allows_capability(capability) {
        return Err(forbidden());
    }
    let config = gateway
        .effective_project_config()
        .resolve_web_search(&auth.project_id)
        .await
        .map_err(search_error)?;
    if !config.enabled {
        return Err(forbidden());
    }
    let unavailable =
        || GatewayError::provider_unavailable("Web Search", "No available search route");
    let route = super::bound_route(gateway, &config)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    ingress.set_model(route.model_id.as_str());
    gateway
        .check_spend_limits(
            auth.owner_user_id.as_deref(),
            &auth.project_id,
            auth.project_spend_limit_nanos,
            key_id,
            policy.tighten_spend_limit(auth.spend_limit_nanos),
        )
        .await?;
    gateway.acquire_root_rpm(
        auth.owner_user_id.as_deref(),
        auth.user_rpm_limit,
        &auth.project_id,
        auth.project_rpm_limit,
        &auth.principal,
        policy.tighten_rpm_limit(auth.rpm_limit),
    )?;
    Ok(AdmittedSearch {
        auth,
        request,
        route,
    })
}

/// Execute the admitted request in its observation and usage scopes. A successful
/// search commits its turn before the report is returned; cancellation drops the run.
pub(crate) async fn search(
    gateway: Gateway,
    ctx: &RequestContext,
    ingress: IngressObserver,
    admitted: AdmittedSearch,
) -> Result<SearchReport, GatewayError> {
    let AdmittedSearch {
        auth,
        request,
        route,
    } = admitted;
    let observer = ingress.admit(
        RunStart {
            id: ctx.request_id.clone(),
            principal: auth
                .principal
                .api_key_id()
                .expect("authenticated API key")
                .into(),
            api_key_id: Some(
                auth.principal
                    .api_key_id()
                    .expect("authenticated API key")
                    .into(),
            ),
            api_key_name: Some(auth.api_key_name),
            route_id: route.id.to_string(),
            model_display_name: route.display_name,
            ingress_protocol: PROTOCOL.into(),
        },
        AdmissionFacts {
            client_request: Arc::new(AiRequest::new(route.id.to_string(), Vec::new())),
            has_new_user: true,
            has_matching_pending_tool_result: false,
            generation_root_id: None,
            generation_parent_id: None,
        },
    );
    let root = crate::rpm::RootRequest::default();
    root.bind_key_project(
        auth.principal.api_key_id().expect("authenticated API key"),
        &auth.project_id,
    );
    let host = SearchHost(gateway);
    let work = execute_public_search(
        &host,
        request,
        auth.principal,
        ctx.cancellation.clone(),
        None,
    );
    let work = crate::rpm::scope_root_request(root, work);
    let work = crate::interaction_observation::scope::scope(Some(observer.clone()), work);
    let result = match tokio::time::timeout(ctx.deadline.remaining(), work).await {
        Ok(result) => result.map_err(search_error),
        Err(_) => Err(GatewayError::UpstreamTimeout {
            phase: TimeoutPhase::Total,
        }),
    };
    let status = match &result {
        Ok(_) => "completed",
        Err(GatewayError::ClientCancelled) => "cancelled",
        Err(_) => "failed",
    };
    if result.is_ok() {
        observer.record(RunEvent::ClientOutputCommitted);
    }
    observer.finish(RunOutcome {
        status: status.into(),
        client_output_committed: result.is_ok(),
        terminal_reason: result
            .as_ref()
            .err()
            .map(|error| error.stable_code().into()),
        delivery: None,
        delivery_completed_at: None,
        generation_node_id: None,
        generation_root_id: None,
    });
    result.map(|search| search.report)
}

/// Client projection with one-based citations and no internal resource references.
#[derive(Serialize)]
pub(crate) struct Report<'a> {
    answer: std::borrow::Cow<'a, str>,
    sources: Vec<Source<'a>>,
    limitations: Vec<std::borrow::Cow<'a, str>>,
}

#[derive(Serialize)]
struct Source<'a> {
    id: usize,
    url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<std::borrow::Cow<'a, str>>,
}

impl<'a> From<&'a SearchReport> for Report<'a> {
    fn from(report: &'a SearchReport) -> Self {
        static CITATION: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\[(stravia://turns/[^/\s\]]+/sources/([0-9]+))\]|\[?stravia://[A-Za-z0-9_:/.-]+\]?")
                .expect("valid search citation pattern")
        });
        let project = |text: &'a str| {
            CITATION.replace_all(text, |captures: &regex::Captures<'_>| {
                let ordinal = captures
                    .get(2)
                    .and_then(|n| n.as_str().parse::<usize>().ok());
                let source = ordinal
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|index| report.sources.get(index));
                if source.is_some_and(|source| source.path == captures[1]) {
                    format!("[{}]", &captures[2])
                } else {
                    String::new()
                }
            })
        };
        let sources = report
            .sources
            .iter()
            .enumerate()
            .map(|(index, source)| Source {
                id: index + 1,
                url: &source.url,
                title: source.title.as_deref().map(project),
            })
            .collect();
        Self {
            answer: project(&report.answer),
            sources,
            limitations: report
                .limitations
                .iter()
                .map(|text| project(text))
                .collect(),
        }
    }
}
