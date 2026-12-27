use std::collections::HashMap;

use super::{SearchReport, SearchSource, SearchTurnId, WebSearchInput, WebSearchRunPolicy};
use crate::host::{ExternalSearchExecution, WebSearchHost};

pub(super) async fn run(
    host: &dyn WebSearchHost,
    input: &WebSearchInput,
    policy: &WebSearchRunPolicy,
    turn_id: &SearchTurnId,
    route_id: &str,
) -> Result<(SearchReport, ExternalSearchExecution), super::WebSearchError> {
    let execution = host
        .execute_external_search(
            &input.principal,
            route_id,
            stravia_vendor_sdk::SearchRequest {
                query: input.query.clone(),
                continuation: None,
                allowed_domains: policy.allowed_domains.clone(),
                language: None,
                max_sources: Some(20),
            },
            input.cancellation.clone(),
            input.deadline,
        )
        .await?;
    Ok((project_response(turn_id, &execution.response), execution))
}

fn project_response(
    turn_id: &super::SearchTurnId,
    response: &stravia_vendor_sdk::SearchResponse,
) -> SearchReport {
    let mut replacements = HashMap::new();
    let mut sources = Vec::with_capacity(response.sources.len());
    for (index, source) in response.sources.iter().enumerate() {
        let path = format!("{}/sources/{}", turn_id.reference(), index + 1);
        let source_id = source.id.trim();
        if !source_id.is_empty() {
            replacements
                .entry(format!("[sc:{source_id}]"))
                .or_insert_with(|| format!("[{path}]"));
        }
        sources.push(SearchSource {
            path,
            url: source.url.clone(),
            title: source.title.clone(),
        });
    }

    let mut answer = response.answer.clone();
    for (marker, replacement) in replacements {
        answer = answer.replace(&marker, &replacement);
    }

    SearchReport {
        answer,
        sources,
        limitations: response.limitations.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_source_ids_are_projected_as_turn_scoped_paths() {
        let response = stravia_vendor_sdk::SearchResponse {
            answer: "Verified claim [sc:upstream-source]".into(),
            sources: vec![stravia_vendor_sdk::SearchSource {
                id: "upstream-source".into(),
                url: "https://8.8.8.8/source".into(),
                title: Some("Source".into()),
                snippet: None,
                published_at: None,
            }],
            limitations: Vec::new(),
            usage: None,
        };

        let report = project_response(
            &super::super::SearchTurnId::new("abcdefghijklmnopqrstuvwxyzab"),
            &response,
        );

        let path = "stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/1";
        assert_eq!(report.answer, format!("Verified claim [{path}]"));
        assert_eq!(report.sources[0].path, path);
    }

    #[test]
    fn projection_passes_through_empty_and_uncited_sources_without_rejection() {
        let turn_id = super::super::SearchTurnId::new("abcdefghijklmnopqrstuvwxyzab");

        let empty = project_response(
            &turn_id,
            &stravia_vendor_sdk::SearchResponse {
                answer: "Direct answer without citations".into(),
                sources: Vec::new(),
                limitations: Vec::new(),
                usage: None,
            },
        );
        assert_eq!(empty.answer, "Direct answer without citations");
        assert!(empty.sources.is_empty());

        let uncited = project_response(
            &turn_id,
            &stravia_vendor_sdk::SearchResponse {
                answer: "Answer with [sc:missing]".into(),
                sources: vec![stravia_vendor_sdk::SearchSource {
                    id: "".into(),
                    url: "https://vertexaisearch.cloud.google.com/grounding-api-redirect/abc"
                        .into(),
                    title: None,
                    snippet: None,
                    published_at: None,
                }],
                limitations: Vec::new(),
                usage: None,
            },
        );
        assert_eq!(uncited.answer, "Answer with [sc:missing]");
        assert_eq!(uncited.sources.len(), 1);
        assert_eq!(
            uncited.sources[0].path,
            "stravia://turns/abcdefghijklmnopqrstuvwxyzab/sources/1"
        );
    }
}
