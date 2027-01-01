//! Virtual context windows are derived only from validated compaction proofs.
//! They identify Stravia's local lineage, not a physical client session.
use std::io::{self, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::protocol::ir::{AiRequest, CanonicalPrefixView, canonical};

pub(super) fn matching_prefix<'a>(
    request: &AiRequest,
    prefix: Option<&'a CanonicalPrefixView>,
) -> Option<&'a CanonicalPrefixView> {
    prefix.filter(|view| {
        view.matches(request) && view.leading_control_items() == 0 && !view.has_compaction_trigger()
    })
}

fn gap_proof(
    request: &AiRequest,
    gap: usize,
    controls: &AiRequest,
    prefix: Option<&CanonicalPrefixView>,
) -> Option<([u8; 32], usize, [u8; 32])> {
    let items = request.items.get(..gap)?;
    let (hash, units) = match matching_prefix(request, prefix) {
        Some(view) => *view.history_prefixes().get(gap)?,
        None => canonical::history_context_hash_with_count(items),
    };
    let controls = matching_prefix(controls, prefix).map_or_else(
        || canonical::history_request_controls_hash(controls),
        CanonicalPrefixView::history_controls_hash,
    );
    Some((hash, units, controls))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceHistoryProof {
    pub hash: [u8; 32],
    pub units: u64,
    pub items: u64,
}

/// Fingerprint the complete effective source before redaction, excluding only
/// the operation trigger. No source prompt content is persisted in this proof.
#[cfg(test)]
pub(crate) fn source_history_proof(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
) -> SourceHistoryProof {
    source_history_proof_with_prefix(request, None)
}

pub(crate) fn source_history_proof_with_prefix(
    request: &AiRequest,
    prefix: Option<&CanonicalPrefixView>,
) -> SourceHistoryProof {
    let request = super::canonical_client_history_request(request);
    if let Some(view) = matching_prefix(&request, prefix) {
        let (hash, units) = view.history_prefixes()[request.items.len()];
        return SourceHistoryProof {
            hash,
            units: units as u64,
            items: request.items.len() as u64,
        };
    }
    let mut hash = canonical::history_context_hash(&[]);
    let mut units = 0u64;
    let mut items = 0u64;
    for item in request
        .items
        .iter()
        .filter(|item| !item.is_compaction_trigger())
    {
        let (next, count) = canonical::append_history_context_hash_with_count(&hash, item);
        hash = next;
        units += count as u64;
        items += 1;
    }
    SourceHistoryProof { hash, units, items }
}

/// Match only a source anchored before the replacement boundary. Content
/// after that boundary is client delta even when its bytes equal old content.
pub(super) fn source_prefix_before_boundary(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    boundary_start: usize,
    proof: SourceHistoryProof,
) -> Option<std::ops::Range<usize>> {
    let canonical = super::canonical_client_history_request(request);
    let leading = request.items.len() - canonical.items.len();
    let end = boundary_start
        .saturating_sub(leading)
        .min(canonical.items.len());
    let mut hash = canonical::history_context_hash(&[]);
    let mut units = 0u64;
    let mut items = 0u64;
    let mut source_end = 0;
    for (index, item) in canonical.items[..end].iter().enumerate() {
        if items == proof.items {
            break;
        }
        if item.is_compaction_trigger() {
            continue;
        }
        let (next, count) = canonical::append_history_context_hash_with_count(&hash, item);
        hash = next;
        units += count as u64;
        items += 1;
        source_end = index + 1;
    }
    (items == proof.items && units == proof.units && hash == proof.hash)
        .then_some(leading..leading + source_end)
}

pub(crate) fn history_boundary_candidate(
    admission_id: impl Into<String>,
    window: VirtualWindow,
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    item_gap: usize,
) -> Option<super::HistoryBoundaryCandidate> {
    history_boundary_candidate_with_prefix(admission_id, window, request, item_gap, None)
}

pub(crate) fn history_boundary_candidate_with_prefix(
    admission_id: impl Into<String>,
    window: VirtualWindow,
    request: &AiRequest,
    item_gap: usize,
    prefix: Option<&CanonicalPrefixView>,
) -> Option<super::HistoryBoundaryCandidate> {
    let (source_prefix_hash, units, source_controls_hash) =
        gap_proof(request, item_gap, request, prefix)?;
    Some(super::HistoryBoundaryCandidate {
        id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        window_id: window.id,
        source_admission_id: admission_id.into(),
        source_item_gap: u64::try_from(item_gap).ok()?,
        source_unit_gap: u64::try_from(units).ok()?,
        source_prefix_hash,
        source_controls_hash,
    })
}

impl super::HistoryBoundaryCandidate {
    /// 保留宿主分配的准入身份，只把已证明的位置投影到实际执行视图。
    /// 保存执行后的前缀证明，后续恢复不会依赖重新执行旧 Hook。
    pub(crate) fn at_projected_gap(
        &self,
        request: &stravia_runtime_contract::protocol::ir::AiRequest,
        item_gap: usize,
    ) -> Option<Self> {
        self.at_projected_gap_with_controls(request, item_gap, request)
    }

    pub(crate) fn at_projected_gap_with_controls(
        &self,
        request: &stravia_runtime_contract::protocol::ir::AiRequest,
        item_gap: usize,
        controls: &stravia_runtime_contract::protocol::ir::AiRequest,
    ) -> Option<Self> {
        self.at_projected_gap_with_controls_with_prefix(request, item_gap, controls, None)
    }

    pub(crate) fn at_projected_gap_with_controls_with_prefix(
        &self,
        request: &AiRequest,
        item_gap: usize,
        controls: &AiRequest,
        prefix: Option<&CanonicalPrefixView>,
    ) -> Option<Self> {
        let (source_prefix_hash, units, source_controls_hash) =
            gap_proof(request, item_gap, controls, prefix)?;
        Some(Self {
            source_item_gap: u64::try_from(item_gap).ok()?,
            source_unit_gap: u64::try_from(units).ok()?,
            source_prefix_hash,
            source_controls_hash,
            ..self.clone()
        })
    }
}

/// Project trusted, checkpoint-inherited source gaps onto an exact canonical
/// request. Unit offsets select a prefix, not a search for equal message text;
/// the immutable prefix proof validates that the source ancestry survived.
/// Unrepresentable intra-item or ambiguous zero-unit gaps remain unavailable.
pub(crate) fn project_history_boundaries(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    current: &super::HistoryBoundaryCandidate,
    retained: &[super::HistoryBoundaryCandidate],
) -> Option<super::turn_lineage::HistoryBoundaryMap> {
    project_history_boundaries_with_prefix(request, current, retained, None)
}

pub(crate) fn project_history_boundaries_with_prefix(
    request: &AiRequest,
    current: &super::HistoryBoundaryCandidate,
    retained: &[super::HistoryBoundaryCandidate],
    prefix: Option<&CanonicalPrefixView>,
) -> Option<super::turn_lineage::HistoryBoundaryMap> {
    let current_gap = usize::try_from(current.source_item_gap).ok()?;
    let owned;
    let (prefixes, controls) = if let Some(view) = matching_prefix(request, prefix) {
        (view.history_prefixes(), view.history_controls_hash())
    } else {
        let mut values = Vec::with_capacity(request.items.len() + 1);
        let (mut digest, mut units) = canonical::history_context_hash_with_count(&[]);
        values.push((digest, units));
        for item in &request.items {
            let (next, count) = canonical::append_history_context_hash_with_count(&digest, item);
            digest = next;
            units = units.checked_add(count)?;
            values.push((digest, units));
        }
        owned = values;
        (
            owned.as_slice(),
            canonical::history_request_controls_hash(request),
        )
    };
    if *prefixes.get(current_gap)?
        != (
            current.source_prefix_hash,
            usize::try_from(current.source_unit_gap).ok()?,
        )
        || controls != current.source_controls_hash
    {
        return None;
    }
    let mut boundaries = Vec::with_capacity(retained.len() + 1);
    for fact in retained
        .iter()
        .filter(|fact| fact.window_id == current.window_id)
    {
        if fact.id == current.id {
            continue;
        }
        let gap = usize::try_from(fact.source_unit_gap).ok()?;
        let start = prefixes.partition_point(|(_, units)| *units < gap);
        let end = prefixes.partition_point(|(_, units)| *units <= gap);
        if end != start + 1 || prefixes.get(start)?.0 != fact.source_prefix_hash {
            return None;
        }
        boundaries.push(super::turn_lineage::HistoryBoundary {
            id: fact.id.to_string(),
            item_index: start,
        });
    }
    boundaries.push(super::turn_lineage::HistoryBoundary {
        id: current.id.to_string(),
        item_index: current_gap,
    });
    boundaries.sort_by_key(|boundary| boundary.item_index);
    Some(super::turn_lineage::HistoryBoundaryMap {
        version: 1,
        window_id: current.window_id.to_string(),
        coverage: "complete".into(),
        boundaries,
        current_boundary_id: current.id.to_string(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VirtualWindow {
    pub id: uuid::Uuid,
    pub index: u64,
}

struct HashWriter(Sha256);
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl VirtualWindow {
    pub(crate) fn root() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            index: 0,
        }
    }

    /// Derive one virtual replacement identity from the entire verified
    /// boundary proof. Equivalent registrations deliberately yield one ID;
    /// record IDs, arrival order and provider session guesses are not inputs.
    pub(crate) fn install(
        self,
        principal: &Principal,
        boundary: &crate::compaction::ResolvedCompaction,
    ) -> anyhow::Result<Self> {
        if boundary.source_window != Some(self) {
            anyhow::bail!("compaction source window does not match current window");
        }
        if boundary.source_history.is_none() {
            anyhow::bail!("compaction source history proof is unavailable");
        }
        let index = self
            .index
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("context window index overflow"))?;
        let (window_hash, unit_count) =
            canonical::history_context_hash_with_count(&boundary.window);
        let mut writer = HashWriter(Sha256::new());
        writer.0.update(b"stravia-virtual-context-window-v1\0");
        serde_json::to_writer(
            &mut writer,
            &(
                principal.continuation_key(),
                self,
                &boundary.source_generation_id,
                boundary.source_history,
                &boundary.target,
                window_hash,
                unit_count,
            ),
        )?;
        let hash = writer.0.finalize();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&hash[..16]);
        // RFC 9562 UUIDv8: application-defined SHA-256-based identity.
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(Self {
            id: uuid::Uuid::from_bytes(bytes),
            index,
        })
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;
    use crate::generation_chain::GenerationChainState;
    use std::sync::Arc;
    use stravia_runtime_contract::protocol::ir::{
        AiItem, ContentBlock, MessageContent, Role, ToolCall,
    };

    #[test]
    fn prefix_proofs_match_full_projection_and_reject_stale_snapshots() {
        let mut call = AiItem::output_text("calling");
        call.tool_calls = Some(vec![ToolCall::json("a", "lookup", "{}")]);
        let mut request = Arc::new(AiRequest::new(
            "model",
            vec![call, AiItem::output_text("answer")],
        ));
        let view = CanonicalPrefixView::new(request.clone());
        let prefix = Some(&view);
        assert_eq!(
            source_history_proof_with_prefix(&request, prefix),
            source_history_proof(&request)
        );
        let state = |request: &AiRequest| {
            GenerationChainState::from_request_with_prefix(request, "target", None, prefix)
        };
        assert_eq!(
            state(&request),
            GenerationChainState::from_request(&request, "target", None)
        );
        let win = VirtualWindow::root();
        let retained =
            history_boundary_candidate_with_prefix("a", win, &request, 1, prefix).unwrap();
        let current =
            history_boundary_candidate_with_prefix("a", win, &request, 2, prefix).unwrap();
        assert_eq!(current.at_projected_gap(&request, 2), Some(current.clone()));
        let retained = &[retained];
        let expected = project_history_boundaries(&request, &current, retained).unwrap();
        assert_eq!(
            project_history_boundaries_with_prefix(&request, &current, retained, prefix),
            Some(expected)
        );
        let mut controls = (*request).clone();
        controls.generation.temperature = Some(0.5);
        assert_eq!(
            current.at_projected_gap_with_controls_with_prefix(&request, 1, &controls, prefix),
            current.at_projected_gap_with_controls(&request, 1, &controls)
        );
        Arc::make_mut(&mut request).items.swap(0, 1);
        assert!(
            project_history_boundaries_with_prefix(&request, &current, retained, prefix).is_none()
        );
        assert_eq!(
            state(&request),
            GenerationChainState::from_request(&request, "target", None)
        );
        assert_eq!(
            source_history_proof_with_prefix(&request, prefix),
            source_history_proof(&request)
        );
        Arc::make_mut(&mut request).items[0].role = Role::System;
        let controls = CanonicalPrefixView::new(request.clone());
        assert!(matching_prefix(&request, Some(&controls)).is_none());
        Arc::make_mut(&mut request).items[0].role = Role::User;
        Arc::make_mut(&mut request).items[0].content =
            MessageContent::Blocks(vec![ContentBlock::CompactionTrigger {}]);
        let trigger = CanonicalPrefixView::new(request.clone());
        assert_eq!(
            source_history_proof_with_prefix(&request, Some(&trigger)).items,
            1
        );
    }
}
