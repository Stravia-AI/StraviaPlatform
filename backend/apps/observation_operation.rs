//! 只识别精确匹配的内置观测操作，宿主扩展不得继承内置策略。
pub(super) fn matches(method: &str, route: &str, id: &str) -> bool {
    matches!(
        (method, route, id),
        (
            "GET",
            "observations/client-error-groups",
            "observation_client_error_groups"
        ) | (
            "GET",
            "observations/client-errors",
            "observation_client_error_list"
        ) | (
            "GET",
            "observations/client-errors/{kind}/{id}",
            "observation_client_error_detail"
        ) | ("GET", "observations/contents", "observation_contents")
            | ("GET", "observations/events", "observation_events")
            | (
                "GET",
                "observations/interactions",
                "observation_interaction_forest"
            )
            | (
                "POST",
                "observations/interactions/changes",
                "observation_interaction_changes"
            )
            | (
                "GET",
                "observations/interactions/{id}",
                "observation_interaction_detail"
            )
            | (
                "GET",
                "observations/interactions/{id}/events",
                "observation_interaction_events"
            )
            | (
                "GET",
                "observations/interactions/{id}/live",
                "observation_interaction_live"
            )
            | (
                "GET",
                "observations/rejections",
                "observation_rejection_list"
            )
            | (
                "GET",
                "observations/rejections/{id}",
                "observation_rejection_detail"
            )
            | (
                "GET",
                "observations/upstream-errors",
                "observation_upstream_error_list"
            )
            | (
                "GET",
                "observations/upstream-errors/{id}",
                "observation_upstream_error_detail"
            )
    )
}
