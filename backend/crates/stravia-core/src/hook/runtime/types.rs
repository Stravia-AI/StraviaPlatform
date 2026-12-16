use super::*;

#[async_trait::async_trait]
pub trait DynamicPlatformToolLoader: Send + Sync + 'static {
    async fn load(
        &self,
        principal: &stravia_runtime_contract::Principal,
        project_id: &str,
    ) -> Vec<Arc<dyn stravia_runtime_contract::hook::PlatformTool>>;
}

#[derive(Clone, Default)]
pub struct HookRuntime {
    pub(super) hooks: Arc<[Arc<dyn Hook>]>,
    pub(super) tools: PlatformToolRegistry,
    pub(super) dynamic_tool_loaders: Arc<[Arc<dyn DynamicPlatformToolLoader>]>,
}

/// 只由实际成功应用的动作生成；Hook 无法自报历史仍然可信。
pub(super) enum RequestHistoryEdit {
    Splice {
        range: std::ops::Range<usize>,
        inserted: usize,
    },
    ReplaceContext,
}

pub(crate) struct RequestHookOutcome {
    pub control: HookControl,
    pub(super) history_edits: Vec<RequestHistoryEdit>,
    pub(super) refresh_context: bool,
}

impl RequestHookOutcome {
    pub(crate) fn preserves_history(&self) -> bool {
        self.history_edits.is_empty()
    }

    pub(crate) fn project_boundary(
        &self,
        candidate: &crate::generation_chain::HistoryBoundaryCandidate,
        request: &AiRequest,
        source_gap: usize,
    ) -> Option<crate::generation_chain::HistoryBoundaryCandidate> {
        let mut gaps = [Some(source_gap)];
        self.project_history_gaps(&mut gaps);
        candidate.at_projected_gap(request, gaps[0]?)
    }

    /// 被替换区间内部的 gap 没有来源证明；区间外及两端仍可精确投影。
    pub(crate) fn project_history_gaps(&self, gaps: &mut [Option<usize>]) {
        for gap in gaps {
            *gap = gap.and_then(|at| self.project_marker_span(at..at).map(|span| span.end));
        }
    }

    /// 零宽引用以右端为准。预览内发生编辑时仅保留引用，让修改后的正文独立落盘。
    pub(crate) fn project_marker_span(
        &self,
        mut span: std::ops::Range<usize>,
    ) -> Option<std::ops::Range<usize>> {
        for edit in &self.history_edits {
            let RequestHistoryEdit::Splice { range, inserted } = edit else {
                return None;
            };
            if span.end <= range.start {
                continue;
            }
            if span.end < range.end {
                return None;
            }
            span.end = span.end - range.len() + inserted;
            if span.start >= range.end {
                span.start = span.start - range.len() + inserted;
            } else {
                span.start = span.end;
            }
        }
        Some(span)
    }
}
