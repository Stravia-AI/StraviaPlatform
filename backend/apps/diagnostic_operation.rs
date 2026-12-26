//! 只有登记的内置方法、路径与操作 ID 三者同时匹配才使用诊断契约。
pub(super) fn matches(method: &str, route: &str, id: &str) -> bool {
    matches!(
        (method, route, id),
        ("GET", "observations/debug", "observation_debug")
            | ("DELETE", "observations/debug", "observation_debug_clear")
            | (
                "GET",
                "observations/platform-errors",
                "observation_platform_error_list"
            )
            | (
                "GET",
                "observations/platform-errors/{id}",
                "observation_platform_error_detail"
            )
            | (
                "POST",
                "observations/platform-errors/{id}/debug-bundle-tickets",
                "observation_platform_error_bundle"
            )
            | (
                "DELETE",
                "observations/history",
                "observation_history_clear"
            )
            | (
                "POST",
                "observations/interactions/{id}/debug-bundle-tickets",
                "observation_interaction_bundle"
            )
            | (
                "POST",
                "observations/rejections/{id}/debug-bundle-tickets",
                "observation_rejection_bundle"
            )
            | ("GET", "performance/recording", "performance_recording")
            | (
                "PUT",
                "performance/recording",
                "performance_recording_update"
            )
            | ("GET", "performance/snapshot", "performance_snapshot")
            | ("GET", "performance/timeline", "performance_timeline")
            | ("GET", "performance/export", "performance_export")
    )
}
