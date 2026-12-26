//! 宿主拥有的执行轨迹值对象（ADR-0119 Phase 1）。
//!
//! 跨厂商或同供应商跨账号/跨 OAuth 连接切换（含 A -> B -> A 切回）时，
//! 稳定历史标识 `client_conversation_id` 保持不变以延续对话历史与观测归属；
//! 宿主单调递增 `trajectory_epoch` 并据此派生轮换后的 `trajectory_id`、
//! `session_affinity`、`transport_affinity`、`websocket_affinity` 与规范 UUID
//! `execution_session_id`，确保插件会话与 `VendorWebSocketPool` 自动隔离。

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::store::EffectiveProvider;

pub(crate) const MODEL_TURN_PROVIDER_CHANGED: &str = "model_turn_provider_changed";
pub(crate) const TRAJECTORY_EPOCH: &str = "trajectory_epoch";
pub(crate) const TRAJECTORY_ID: &str = "trajectory_id";
pub(crate) const EXECUTION_SESSION_ID: &str = "execution_session_id";

/// 只能由宿主派生的轨迹元数据键；在合并外部元数据与执行前必须统一剥离。
pub(crate) const TRAJECTORY_RESERVED_METADATA_KEYS: [&str; 4] = [
    MODEL_TURN_PROVIDER_CHANGED,
    TRAJECTORY_EPOCH,
    TRAJECTORY_ID,
    EXECUTION_SESSION_ID,
];

/// 计算执行轨迹所需的宿主输入快照。
pub(crate) struct TrajectoryInputs<'a> {
    pub principal: Option<&'a str>,
    pub vendor_id: &'a str,
    pub provider_id: &'a str,
    pub oauth_connection_id: Option<&'a str>,
    pub conversation_id: Option<&'a str>,
    pub base_session_affinity: Option<&'a str>,
    pub base_transport_affinity: Option<&'a str>,
    pub base_websocket_affinity: Option<&'a str>,
    pub previous_effective_provider: Option<&'a EffectiveProvider>,
    pub persisted_epoch: u64,
}

/// 宿主派生的单次执行轨迹视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecutionTrajectory {
    /// 跨切换稳定的对话历史标识（`client_conversation_id`），不随切换变化。
    pub conversation_id: Option<String>,
    /// 当前生效的轨迹世代：首次生效连接为 `0`，每次 `EffectiveProvider` 变化（含切回）单调 `+1`。
    pub trajectory_epoch: u64,
    /// 本轮目标相对上一已发布生效连接是否发生了切换。
    pub provider_changed: bool,
    /// 64 位十六进制确定性轨迹标识。
    pub trajectory_id: String,
    /// 会话亲和键：`epoch == 0` 保持原值以向后兼容既有缓存/单测，`epoch >= 1` 混入世代隔离。
    pub session_affinity: Option<String>,
    /// 传输亲和键：`epoch == 0` 保持原值，`epoch >= 1` 混入世代隔离。
    pub transport_affinity: Option<String>,
    /// WebSocket 连接池分区键：与 `transport_affinity` 共享世代混入规则，自动隔离切回后的空闲连接。
    pub websocket_affinity: Option<String>,
    /// 规范小写 UUID（36 字符）执行会话轮换种子。
    ///
    /// 仅供会话型插件在 `trajectory_epoch >= 1` 时作为轮换种子喂回各自原生 ID 编码器
    /// （如 UUIDv7 / UUIDv5 / `sess_*` / `ses_*`），绝不绕过插件原生格式映射，也不得改变 `epoch == 0` 的既有派生结果。
    pub execution_session_id: Option<String>,
}

pub(crate) fn effective_provider_changed(
    previous: Option<&EffectiveProvider>,
    vendor_id: &str,
    provider_id: &str,
    oauth_connection_id: Option<&str>,
) -> bool {
    previous.is_some_and(|previous| {
        previous.vendor_id != vendor_id
            || previous.provider_id != provider_id
            || previous.oauth_connection_id.as_deref() != oauth_connection_id
    })
}

impl ExecutionTrajectory {
    pub(crate) fn derive(inputs: TrajectoryInputs<'_>) -> Self {
        let conversation_id = non_empty(inputs.conversation_id);
        let base_session = non_empty(inputs.base_session_affinity);
        let base_transport = non_empty(inputs.base_transport_affinity);
        let base_websocket = non_empty(inputs.base_websocket_affinity);
        let effective_base_transport = base_websocket.or(base_transport);

        let provider_changed = effective_provider_changed(
            inputs.previous_effective_provider,
            inputs.vendor_id,
            inputs.provider_id,
            inputs.oauth_connection_id,
        );
        let trajectory_epoch = if provider_changed {
            inputs.persisted_epoch.saturating_add(1)
        } else {
            inputs.persisted_epoch
        };

        // epoch == 0 时保留既有基础亲和键不变，确保零冷启动回归且与历史父/分支亲和键兼容；
        // epoch >= 1 时显式混入 trajectory_epoch，使 A -> B -> A 切回自动隔离旧缓存与旧 WS 连接。
        let session_affinity = base_session.map(|base| {
            if trajectory_epoch == 0 {
                base.to_owned()
            } else {
                epoch_scoped_hex(
                    b"stravia:trajectory:session-affinity:v1\0",
                    base,
                    trajectory_epoch,
                )
            }
        });
        let transport_affinity = effective_base_transport.map(|base| {
            if trajectory_epoch == 0 {
                base.to_owned()
            } else {
                epoch_scoped_hex(
                    b"stravia:trajectory:transport-affinity:v1\0",
                    base,
                    trajectory_epoch,
                )
            }
        });
        let websocket_affinity = base_websocket.map(|base| {
            if effective_base_transport == Some(base) {
                transport_affinity
                    .clone()
                    .expect("transport_affinity derived from same base")
            } else if trajectory_epoch == 0 {
                base.to_owned()
            } else {
                epoch_scoped_hex(
                    b"stravia:trajectory:transport-affinity:v1\0",
                    base,
                    trajectory_epoch,
                )
            }
        });

        let session_seed = conversation_id
            .map(|id| ("conv", id))
            .or_else(|| base_session.map(|id| ("session", id)))
            .or_else(|| effective_base_transport.map(|id| ("transport", id)));

        let execution_session_id = session_seed.map(|(seed_kind, seed)| {
            let fallback_scope = if seed_kind == "conv" && inputs.principal.is_none() {
                base_session.or(effective_base_transport).unwrap_or("")
            } else {
                ""
            };
            let digest = trajectory_digest(
                b"stravia:execution-session-id:v1\0",
                inputs.principal.unwrap_or(""),
                inputs.vendor_id,
                inputs.provider_id,
                inputs.oauth_connection_id.unwrap_or(""),
                seed_kind,
                seed,
                fallback_scope,
                trajectory_epoch,
            );
            let bytes: [u8; 16] = digest[..16].try_into().expect("128 bits of SHA-256");
            uuid::Builder::from_random_bytes(bytes)
                .into_uuid()
                .to_string()
        });

        let (traj_seed_kind, traj_seed) = session_seed.unwrap_or(("ephemeral", ""));
        let traj_fallback_scope = if traj_seed_kind == "conv" && inputs.principal.is_none() {
            base_session.or(effective_base_transport).unwrap_or("")
        } else {
            ""
        };
        let trajectory_id = hex_digest(&trajectory_digest(
            b"stravia:execution-trajectory-id:v1\0",
            inputs.principal.unwrap_or(""),
            inputs.vendor_id,
            inputs.provider_id,
            inputs.oauth_connection_id.unwrap_or(""),
            traj_seed_kind,
            traj_seed,
            traj_fallback_scope,
            trajectory_epoch,
        ));

        Self {
            conversation_id: conversation_id.map(str::to_owned),
            trajectory_epoch,
            provider_changed,
            trajectory_id,
            session_affinity,
            transport_affinity,
            websocket_affinity,
            execution_session_id,
        }
    }

    /// 将宿主派生的只读轨迹字段写入 `operation_metadata`，保留 `client_conversation_id` 稳定不变。
    pub(crate) fn apply_to_metadata(&self, metadata: &mut BTreeMap<String, Value>) {
        metadata.insert(
            MODEL_TURN_PROVIDER_CHANGED.into(),
            Value::Bool(self.provider_changed),
        );
        metadata.insert(TRAJECTORY_EPOCH.into(), Value::from(self.trajectory_epoch));
        metadata.insert(
            TRAJECTORY_ID.into(),
            Value::String(self.trajectory_id.clone()),
        );
        if let Some(session_id) = &self.execution_session_id {
            metadata.insert(
                EXECUTION_SESSION_ID.into(),
                Value::String(session_id.clone()),
            );
        }
        if let Some(session_affinity) = &self.session_affinity {
            metadata.insert(
                "session_affinity".into(),
                Value::String(session_affinity.clone()),
            );
        }
        if let Some(transport_affinity) = &self.transport_affinity {
            metadata.insert(
                "transport_affinity".into(),
                Value::String(transport_affinity.clone()),
            );
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn update_len_prefixed(hasher: &mut Sha256, part: &[u8]) {
    hasher.update((part.len() as u64).to_be_bytes());
    hasher.update(part);
}

#[allow(clippy::too_many_arguments)]
fn trajectory_digest(
    domain: &[u8],
    principal: &str,
    vendor_id: &str,
    provider_id: &str,
    oauth_connection_id: &str,
    seed_kind: &str,
    seed: &str,
    fallback_scope: &str,
    trajectory_epoch: u64,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    update_len_prefixed(&mut hasher, principal.as_bytes());
    update_len_prefixed(&mut hasher, vendor_id.as_bytes());
    update_len_prefixed(&mut hasher, provider_id.as_bytes());
    update_len_prefixed(&mut hasher, oauth_connection_id.as_bytes());
    update_len_prefixed(&mut hasher, seed_kind.as_bytes());
    update_len_prefixed(&mut hasher, seed.as_bytes());
    update_len_prefixed(&mut hasher, fallback_scope.as_bytes());
    hasher.update(trajectory_epoch.to_be_bytes());
    hasher.finalize().into()
}

fn epoch_scoped_hex(domain: &[u8], base: &str, trajectory_epoch: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    update_len_prefixed(&mut hasher, base.as_bytes());
    hasher.update(trajectory_epoch.to_be_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    hex_digest(&digest)
}

fn hex_digest(digest: &[u8; 32]) -> String {
    stravia_runtime_contract::protocol::ir::canonical::hash_hex(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::store::ModelTurnCursor;

    fn effective(vendor: &str, provider: &str, oauth: Option<&str>) -> EffectiveProvider {
        EffectiveProvider {
            vendor_id: vendor.into(),
            provider_id: provider.into(),
            oauth_connection_id: oauth.map(str::to_owned),
        }
    }

    #[test]
    fn a_to_b_to_a_rotates_all_derived_affinities_while_preserving_conversation_id() {
        let conv = "0195c8a0-0000-7000-8000-000000000001";
        let base_session = "base-session-a";
        let base_transport = "base-transport-a";

        let mut persisted_provider: Option<EffectiveProvider> = None;
        let mut persisted_epoch = 0u64;

        // Turn 1: A (epoch 0)
        let a_first = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "vendor-a",
            provider_id: "prov-a",
            oauth_connection_id: None,
            conversation_id: Some(conv),
            base_session_affinity: Some(base_session),
            base_transport_affinity: Some(base_transport),
            base_websocket_affinity: Some(base_transport),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a_first.conversation_id.as_deref(), Some(conv));
        assert_eq!(a_first.trajectory_epoch, 0);
        assert!(!a_first.provider_changed);
        // epoch == 0 保持基础亲和键向后兼容。
        assert_eq!(a_first.session_affinity.as_deref(), Some(base_session));
        assert_eq!(a_first.transport_affinity.as_deref(), Some(base_transport));
        assert_eq!(a_first.websocket_affinity.as_deref(), Some(base_transport));
        let a_first_uuid = a_first
            .execution_session_id
            .as_deref()
            .expect("execution_session_id should be derived");
        assert_eq!(
            uuid::Uuid::parse_str(a_first_uuid)
                .expect("canonical uuid")
                .to_string(),
            a_first_uuid
        );

        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("vendor-a", "prov-a", None),
        );
        assert_eq!(persisted_epoch, 0);

        // Turn 2: A 连续轮次应保持 epoch 0 与完全相同的派生键。
        let a_second = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "vendor-a",
            provider_id: "prov-a",
            oauth_connection_id: None,
            conversation_id: Some(conv),
            base_session_affinity: Some(base_session),
            base_transport_affinity: Some(base_transport),
            base_websocket_affinity: Some(base_transport),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a_second, a_first);

        // Turn 3: 切到 B -> epoch 1
        let b_turn = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "vendor-b",
            provider_id: "prov-b",
            oauth_connection_id: None,
            conversation_id: Some(conv),
            base_session_affinity: Some("base-session-b"),
            base_transport_affinity: Some("base-transport-b"),
            base_websocket_affinity: Some("base-transport-b"),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(b_turn.conversation_id.as_deref(), Some(conv));
        assert_eq!(b_turn.trajectory_epoch, 1);
        assert!(b_turn.provider_changed);
        assert_ne!(b_turn.session_affinity.as_deref(), Some("base-session-b"));
        assert_ne!(
            b_turn.transport_affinity.as_deref(),
            Some("base-transport-b")
        );
        assert_eq!(b_turn.websocket_affinity, b_turn.transport_affinity);

        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("vendor-b", "prov-b", None),
        );
        assert_eq!(persisted_epoch, 1);

        // Turn 4: 切回 A -> epoch 2，所有派生键必须不同于首次 A，但 conversation_id 保持不变。
        let a_return = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "vendor-a",
            provider_id: "prov-a",
            oauth_connection_id: None,
            conversation_id: Some(conv),
            base_session_affinity: Some(base_session),
            base_transport_affinity: Some(base_transport),
            base_websocket_affinity: Some(base_transport),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a_return.conversation_id.as_deref(), Some(conv));
        assert_eq!(a_return.trajectory_epoch, 2);
        assert!(a_return.provider_changed);
        assert_ne!(a_return.trajectory_id, a_first.trajectory_id);
        assert_ne!(a_return.session_affinity, a_first.session_affinity);
        assert_ne!(a_return.transport_affinity, a_first.transport_affinity);
        assert_ne!(a_return.websocket_affinity, a_first.websocket_affinity);
        assert_ne!(a_return.execution_session_id, a_first.execution_session_id);
        assert_eq!(a_return.websocket_affinity, a_return.transport_affinity);

        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("vendor-a", "prov-a", None),
        );
        assert_eq!(persisted_epoch, 2);

        // Turn 5: 切回 A 后继续同连接 A -> 保持 epoch 2 与切回首轮一致。
        let a_return_next = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "vendor-a",
            provider_id: "prov-a",
            oauth_connection_id: None,
            conversation_id: Some(conv),
            base_session_affinity: Some(base_session),
            base_transport_affinity: Some(base_transport),
            base_websocket_affinity: Some(base_transport),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a_return_next.trajectory_epoch, 2);
        assert!(!a_return_next.provider_changed);
        assert_eq!(a_return_next.trajectory_id, a_return.trajectory_id);
        assert_eq!(a_return_next.session_affinity, a_return.session_affinity);
        assert_eq!(
            a_return_next.transport_affinity,
            a_return.transport_affinity
        );
        assert_eq!(
            a_return_next.websocket_affinity,
            a_return.websocket_affinity
        );
        assert_eq!(
            a_return_next.execution_session_id,
            a_return.execution_session_id
        );
    }

    #[test]
    fn same_vendor_cross_account_and_oauth_switch_rotates_epoch_and_session() {
        let conv = "0195c8a0-0000-7000-8000-000000000002";
        let mut persisted_provider: Option<EffectiveProvider> = None;
        let mut persisted_epoch = 0u64;

        let a1 = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "openai-codex",
            provider_id: "acct-1",
            oauth_connection_id: Some("oauth-1"),
            conversation_id: Some(conv),
            base_session_affinity: Some("sess-acct-1"),
            base_transport_affinity: Some("trans-acct-1"),
            base_websocket_affinity: Some("trans-acct-1"),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("openai-codex", "acct-1", Some("oauth-1")),
        );

        // 同 vendor 跨账号 A1 -> A2
        let a2 = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "openai-codex",
            provider_id: "acct-2",
            oauth_connection_id: Some("oauth-2"),
            conversation_id: Some(conv),
            base_session_affinity: Some("sess-acct-2"),
            base_transport_affinity: Some("trans-acct-2"),
            base_websocket_affinity: Some("trans-acct-2"),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a2.trajectory_epoch, 1);
        assert!(a2.provider_changed);
        assert_ne!(a2.execution_session_id, a1.execution_session_id);
        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("openai-codex", "acct-2", Some("oauth-2")),
        );

        // 同 vendor 切回 A1 -> epoch 2
        let a1_back = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "openai-codex",
            provider_id: "acct-1",
            oauth_connection_id: Some("oauth-1"),
            conversation_id: Some(conv),
            base_session_affinity: Some("sess-acct-1"),
            base_transport_affinity: Some("trans-acct-1"),
            base_websocket_affinity: Some("trans-acct-1"),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a1_back.trajectory_epoch, 2);
        assert!(a1_back.provider_changed);
        assert_ne!(a1_back.execution_session_id, a1.execution_session_id);
        assert_ne!(a1_back.websocket_affinity, a1.websocket_affinity);
        ModelTurnCursor::advance_effective_provider(
            &mut persisted_provider,
            &mut persisted_epoch,
            &effective("openai-codex", "acct-1", Some("oauth-1")),
        );

        // 同 provider 重绑新 OAuth 账号 -> epoch 3
        let a1_rebound = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: Some("principal-1"),
            vendor_id: "openai-codex",
            provider_id: "acct-1",
            oauth_connection_id: Some("oauth-rebound"),
            conversation_id: Some(conv),
            base_session_affinity: Some("sess-acct-1"),
            base_transport_affinity: Some("trans-acct-1"),
            base_websocket_affinity: Some("trans-acct-1"),
            previous_effective_provider: persisted_provider.as_ref(),
            persisted_epoch,
        });
        assert_eq!(a1_rebound.trajectory_epoch, 3);
        assert!(a1_rebound.provider_changed);
        assert_ne!(
            a1_rebound.execution_session_id,
            a1_back.execution_session_id
        );
        assert_ne!(a1_rebound.websocket_affinity, a1_back.websocket_affinity);
    }

    #[test]
    fn stateless_request_omits_execution_session_id() {
        let trajectory = ExecutionTrajectory::derive(TrajectoryInputs {
            principal: None,
            vendor_id: "base",
            provider_id: "prov-1",
            oauth_connection_id: None,
            conversation_id: None,
            base_session_affinity: None,
            base_transport_affinity: None,
            base_websocket_affinity: None,
            previous_effective_provider: None,
            persisted_epoch: 0,
        });
        assert!(trajectory.execution_session_id.is_none());
        assert!(trajectory.session_affinity.is_none());
        assert!(trajectory.transport_affinity.is_none());
        assert!(trajectory.websocket_affinity.is_none());
        assert_eq!(trajectory.trajectory_epoch, 0);
        assert!(!trajectory.provider_changed);
    }
}
