use std::collections::BTreeMap;

use super::policy::{apply_domain_filters, validate_fetch_request, validate_search_request};
use super::*;
#[cfg(test)]
pub(super) use stravia_web_access_contract::ProviderUsage;
pub(super) use stravia_web_access_contract::{
    AdapterSuccess, FetchExecutionContext, ProviderFailure, WebProviderAdapter,
};

fn search_failure_message(code: WebAccessErrorCode) -> &'static str {
    match code {
        WebAccessErrorCode::InvalidInput => "Web Search request is invalid",
        WebAccessErrorCode::Disabled => "Web Search is disabled",
        WebAccessErrorCode::Unsupported => "Web Search is unsupported",
        WebAccessErrorCode::Timeout => "Web Search timed out",
        WebAccessErrorCode::RateLimited => "Web Search is rate limited",
        WebAccessErrorCode::Unavailable => "Web Search is unavailable",
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FetchProviderExecutionDiagnostics {
    pub web_provider_id: Option<String>,
    pub worker_id: Option<String>,
    pub extension_metadata: Option<BTreeMap<String, String>>,
    pub attempts: u32,
    pub transferred_bytes: u64,
}

pub(crate) struct FetchExecutionReport {
    pub response: FetchResponse,
    pub diagnostics: FetchProviderExecutionDiagnostics,
}

#[derive(Clone)]
pub(super) struct WebAccessEngine {
    search_providers: Vec<Arc<dyn WebProviderAdapter>>,
    fetch_providers: Vec<Arc<dyn WebProviderAdapter>>,
    deadline: Duration,
}

impl WebAccessEngine {
    pub(super) fn new(
        search_providers: Vec<Arc<dyn WebProviderAdapter>>,
        fetch_providers: Vec<Arc<dyn WebProviderAdapter>>,
    ) -> Self {
        Self {
            search_providers,
            fetch_providers,
            deadline: WEB_ACCESS_DEADLINE,
        }
    }

    pub(super) fn has_search_providers(&self) -> bool {
        !self.search_providers.is_empty()
    }

    pub(super) fn has_fetch_providers(&self) -> bool {
        !self.fetch_providers.is_empty()
    }

    pub(super) async fn search(
        &self,
        request: SearchRequest,
    ) -> Result<SearchResponse, WebAccessError> {
        let request = validate_search_request(request)?;
        let deadline = tokio::time::Instant::now() + self.deadline;
        let mut last_failure = None;
        for (attempt_index, provider) in self.search_providers.iter().enumerate() {
            if !provider.supports_search() {
                continue;
            }
            let started = std::time::Instant::now();
            let attempt = tokio::time::timeout_at(deadline, provider.search(&request)).await;
            match attempt {
                Ok(Ok(AdapterSuccess {
                    result: mut response,
                    native_usage,
                    ..
                })) => {
                    apply_domain_filters(&request, &mut response);
                    tracing::info!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        result_count = response.results.len(),
                        native_usage = ?native_usage,
                        outcome = "success",
                        "Web Search attempt completed"
                    );
                    return Ok(response);
                }
                Ok(Err(failure)) => {
                    tracing::warn!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        error_code = ?failure.code,
                        outcome = "failed",
                        "Web Search attempt failed"
                    );
                    last_failure = Some(failure);
                }
                Err(_) => {
                    tracing::warn!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        error_code = ?WebAccessErrorCode::Timeout,
                        outcome = "timeout",
                        "Web Search attempt timed out"
                    );
                    return Err(WebAccessError::from_code(
                        WebAccessErrorCode::Timeout,
                        "Web Search deadline exceeded",
                    ));
                }
            }
        }

        match last_failure {
            Some(failure) => Err(WebAccessError::from_code(
                failure.code,
                search_failure_message(failure.code),
            )),
            None => Err(WebAccessError::from_code(
                WebAccessErrorCode::Unsupported,
                "Web Search is unavailable",
            )),
        }
    }

    #[cfg(test)]
    pub(super) async fn fetch(
        &self,
        request: FetchRequest,
    ) -> Result<FetchExecutionReport, WebAccessError> {
        self.fetch_with_context(request, &FetchExecutionContext::default())
            .await
    }

    pub(super) async fn fetch_with_context(
        &self,
        request: FetchRequest,
        context: &FetchExecutionContext,
    ) -> Result<FetchExecutionReport, WebAccessError> {
        let deadline = tokio::time::Instant::now() + self.deadline;
        let request = tokio::time::timeout_at(deadline, validate_fetch_request(request))
            .await
            .map_err(|_| {
                WebAccessError::from_code(
                    WebAccessErrorCode::Timeout,
                    "Web Fetch deadline exceeded",
                )
            })??;
        if self.fetch_providers.is_empty() {
            return Err(WebAccessError::from_code(
                WebAccessErrorCode::Unsupported,
                "Web Fetch is unavailable",
            ));
        }
        let selected_providers: Vec<&Arc<dyn WebProviderAdapter>> =
            if let Some(target) = context.preferred_provider_kind.as_deref() {
                self.fetch_providers
                    .iter()
                    .filter(|provider| {
                        provider.provider_kind() == Some(target) || provider.provider_id() == target
                    })
                    .collect()
            } else {
                self.fetch_providers.iter().collect()
            };
        if selected_providers.is_empty() {
            return Err(WebAccessError::from_code(
                WebAccessErrorCode::Unavailable,
                "Web Fetch is unavailable",
            ));
        }

        let effective_limit = request
            .max_characters
            .min(MAX_FETCH_TOTAL_CHARACTERS.max(request.max_characters) / request.urls.len());
        let mut pending: Vec<usize> = (0..request.urls.len()).collect();
        let mut completed: Vec<Option<FetchResult>> = vec![None; request.urls.len()];
        let mut diagnostics = FetchProviderExecutionDiagnostics::default();

        for (attempt_index, provider) in selected_providers.into_iter().enumerate() {
            if pending.is_empty() {
                break;
            }
            if !provider.supports_fetch() {
                continue;
            }
            diagnostics.attempts = diagnostics.attempts.saturating_add(1);
            diagnostics.web_provider_id = Some(provider.provider_id().to_owned());
            let attempt_request = FetchRequest {
                urls: pending
                    .iter()
                    .map(|index| request.urls[*index].clone())
                    .collect(),
                max_characters: effective_limit,
            };
            let started = std::time::Instant::now();
            let attempt = tokio::time::timeout_at(
                deadline,
                provider.fetch_with_context(&attempt_request, context),
            )
            .await;
            match attempt {
                Ok(Ok(AdapterSuccess {
                    result: results,
                    native_usage,
                    worker_id,
                    extension_metadata,
                })) if results.len() == pending.len() => {
                    let mut failed = Vec::new();
                    let mut any_succeeded = false;
                    for (index, mut result) in pending.into_iter().zip(results) {
                        result.url = request.urls[index].clone();
                        if result.status == FetchStatus::Success {
                            enforce_content_limit(&mut result, effective_limit);
                            if let Some(content) = &result.content {
                                diagnostics.transferred_bytes = diagnostics
                                    .transferred_bytes
                                    .saturating_add(content.len() as u64);
                            }
                            any_succeeded = true;
                            completed[index] = Some(result);
                        } else {
                            completed[index] = Some(result);
                            failed.push(index);
                        }
                    }
                    if any_succeeded || diagnostics.worker_id.is_none() {
                        diagnostics.worker_id = worker_id.or(diagnostics.worker_id);
                    }
                    if let Some(meta) = extension_metadata {
                        let target = diagnostics
                            .extension_metadata
                            .get_or_insert_with(BTreeMap::new);
                        target.extend(meta);
                    }
                    pending = failed;
                    tracing::info!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        remaining_urls = pending.len(),
                        native_usage = ?native_usage,
                        outcome = "completed",
                        "Web Fetch attempt completed"
                    );
                }
                Ok(Ok(_)) => {
                    tracing::warn!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        error_code = ?WebAccessErrorCode::Unavailable,
                        outcome = "invalid_response",
                        "Web Fetch provider returned a mismatched result count"
                    );
                }
                Ok(Err(failure)) => {
                    tracing::warn!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        error_code = ?failure.code,
                        outcome = "failed",
                        "Web Fetch attempt failed"
                    );
                    for index in &pending {
                        completed[*index] = Some(failed_fetch_result(
                            request.urls[*index].clone(),
                            failure.code,
                            None,
                        ));
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        web_provider_id = provider.provider_id(),
                        attempt_index = attempt_index + 1,
                        attempt_latency_ms = started.elapsed().as_millis() as u64,
                        error_code = ?WebAccessErrorCode::Timeout,
                        outcome = "timeout",
                        "Web Fetch attempt timed out"
                    );
                    for index in &pending {
                        completed[*index] = Some(failed_fetch_result(
                            request.urls[*index].clone(),
                            WebAccessErrorCode::Timeout,
                            Some("Web Fetch deadline exceeded".into()),
                        ));
                    }
                    break;
                }
            }
        }

        for index in pending {
            if completed[index].is_none() {
                completed[index] = Some(failed_fetch_result(
                    request.urls[index].clone(),
                    WebAccessErrorCode::Unavailable,
                    None,
                ));
            }
        }
        Ok(FetchExecutionReport {
            response: FetchResponse {
                results: completed
                    .into_iter()
                    .enumerate()
                    .map(|(index, result)| {
                        result.unwrap_or_else(|| {
                            failed_fetch_result(
                                request.urls[index].clone(),
                                WebAccessErrorCode::Unavailable,
                                None,
                            )
                        })
                    })
                    .collect(),
            },
            diagnostics,
        })
    }
}

pub(super) fn failed_fetch_result(
    url: String,
    code: WebAccessErrorCode,
    message: Option<String>,
) -> FetchResult {
    FetchResult {
        url,
        status: FetchStatus::Error,
        content: None,
        format: None,
        title: None,
        truncated: false,
        limitations: Vec::new(),
        error: Some(WebAccessPublicError { code, message }),
    }
}

fn enforce_content_limit(result: &mut FetchResult, limit: usize) {
    let Some(content) = result.content.as_mut() else {
        return;
    };
    if content.chars().count() <= limit {
        return;
    }
    *content = content.chars().take(limit).collect();
    result.truncated = true;
}
