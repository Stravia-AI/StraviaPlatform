//! AI 友好的白盒推理决策检查点、耗时瀑布、关键排障头摘要与结构化错误因果链。
//!
//! 检查点只记录决策结论、改动的 JSON Pointer 路径、有损降级告警与流式事件计数对账，
//! 绝不复制完整 canonical / projection 正文或明文凭据。

use std::collections::BTreeMap;

use aws_lc_rs::digest::{Context as Sha256Context, SHA256};
use serde::{Deserialize, Serialize};

/// 结构化错误因果链中的单个节点，避免拍平成单一非结构化字符串。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorCause {
    pub layer: String,
    pub component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_digest: Option<String>,
    pub code: String,
    pub kind: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_code: Option<String>,
    pub message: String,
}

/// 固化瞬间冻结的不可变运行环境快照（面向未来一键报错与自动根因分析预埋）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    pub stravia_version: String,
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_summary: Option<String>,
}

impl RuntimeSnapshot {
    pub fn current() -> Self {
        Self {
            stravia_version: env!("CARGO_PKG_VERSION").to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            provider_id: None,
            vendor_id: None,
            plugin_id: None,
            plugin_version: None,
            plugin_digest: None,
            route_summary: None,
        }
    }
}

/// 稳定错误指纹输入：由失败阶段、错误码、操作域/供应商、协议、HTTP 状态码与规范化上游错误类型派生。
#[derive(Debug, Clone, Default)]
pub struct ErrorFingerprintInput<'a> {
    pub stage: &'a str,
    pub error_code: &'a str,
    pub domain_or_vendor: &'a str,
    pub protocol: &'a str,
    pub http_status: Option<u16>,
    pub upstream_error_type: &'a str,
}

/// 计算 64 位小写十六进制稳定错误指纹（用于未来自动查重与聚合）。
pub fn compute_error_fingerprint(input: &ErrorFingerprintInput<'_>) -> String {
    let mut ctx = Sha256Context::new(&SHA256);
    ctx.update(b"stravia.error_fingerprint.v1\0");
    for field in [
        input.stage,
        input.error_code,
        input.domain_or_vendor,
        input.protocol,
        input.upstream_error_type,
    ] {
        ctx.update(field.trim().to_ascii_lowercase().as_bytes());
        ctx.update(&[0]);
    }
    if let Some(status) = input.http_status {
        ctx.update(&status.to_le_bytes());
    }
    crate::interaction_observation::hex(ctx.finish().as_ref())
}

/// 推理运行中触发或等待的跨操作平台引用（用于详情只读跳转与错误级联固化）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinkedPlatformOpRef {
    pub op_id: String,
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CandidateRejection {
    pub candidate_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookCheckpoint {
    pub hook_id: String,
    pub duration_ms: u64,
    pub action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified_pointer_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactionRuleHit {
    pub rule_id: String,
    pub replacement_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingCandidateDecision {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LossyWarning {
    pub field_path: String,
    pub action: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamEventReconciliation {
    pub upstream_counts: BTreeMap<String, u64>,
    pub canonical_counts: BTreeMap<String, u64>,
    pub client_projected_counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StageMilestone {
    pub stage: String,
    pub occurred_at_ms: i64,
    pub elapsed_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

/// 统一白盒管线检查点事件。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "checkpoint", rename_all = "snake_case")]
pub enum DecisionCheckpoint {
    /// 入口宿主或实际执行的组件；重试、切换供应商时按尝试保留。
    RuntimeSnapshot {
        runtime_snapshot: Box<RuntimeSnapshot>,
    },
    /// 1. 入站解析检查点
    IngressParse {
        protocol: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unknown_field_paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validation_error_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        validation_error_code: Option<String>,
    },
    /// 2. 归属判定检查点
    Attribution {
        matched_rule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interaction_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rejected_candidates: Vec<CandidateRejection>,
    },
    /// 3. Hook 与可逆脱敏检查点（不含秘密明文）
    HookAndRedaction {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hooks: Vec<HookCheckpoint>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        redaction_rule_hits: Vec<RedactionRuleHit>,
    },
    /// 4. 路由选路检查点
    RoutingSelection {
        route_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strategy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        affinity_hit: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<RoutingCandidateDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_target_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failover_reason: Option<String>,
    },
    /// 5. 协议转换与客户端投影检查点
    ProtocolAndProjection {
        stage: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lossy_warnings: Vec<LossyWarning>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_event_reconciliation: Option<StreamEventReconciliation>,
    },
    /// 6. 耗时瀑布与关键排障头摘要
    TimingAndHeaders {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        milestones: Vec<StageMilestone>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        troubleshooting_headers: Vec<(String, String)>,
    },
    /// 跨操作因果关联检查点
    LinkedPlatformOp(LinkedPlatformOpRef),
    /// 平台操作内部状态转换检查点（OAuth CAS/租约、额度暂停裁决、插件网络策略拦截等）
    PlatformStep {
        step: String,
        outcome: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        details: BTreeMap<String, String>,
    },
    /// 7. 前缀轨迹与缓存失效分层诊断（ADR-0119 Phase 3）
    ///
    /// 严格区分 Layer 1（IR 规范前缀）与 Layer 2（Egress 改写与轨迹切换），
    /// 仅记录摘要、位置与计数，绝不含明文提示词或消息正文。
    PrefixDiagnostics {
        /// `CanonicalPrefixView::controls_hash` 前 8 字节（16 位小写 hex）。
        controls_hash_prefix: String,
        /// 当前请求的 `AiItem` 总数（饱和至 `u32::MAX`）。
        #[serde(default)]
        total_items: u32,
        /// 与可比前缀基线匹配的最长公共 canonical unit 数；无可靠基线时为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_prefix_units: Option<u32>,
        /// 当前请求的 canonical history unit 总数（饱和至 `u32::MAX`）。
        total_units: u32,
        /// 与可比前缀基线的首个分叉 `AiItem` 下标；完全一致或无可靠基线时为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        divergence_item_index: Option<u32>,
        /// 路由亲和命中来源（`"conversation" | "prefix_cache" | "continuation" | "last_selected"`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        affinity_source: Option<String>,
        /// 宿主 `ExecutionTrajectory` 的单调递增轨迹世代。
        trajectory_epoch: u64,
        /// 本轮是否发生了跨 Provider/账号切换。
        provider_switched: bool,
        /// 准备阶段剥离的受保护推理块数量。
        protected_reasoning_stripped_count: u32,
        /// 宿主编码器实际将对话内 `system`/`developer` 降级为 `<system-reminder>` 的条数；
        /// 若插件自行编码或未走宿主指令降级路径则为 `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mid_conv_system_downgraded_count: Option<u32>,
        /// 准备阶段移除的 `configuration_update` 条目数。
        configuration_updates_removed_count: u32,
        /// 剥签后是否实际为至少一条对话内指令锚定了 `INLINE_BOUNDARY`。
        inline_boundary_preserved: bool,
        /// 原生 `previous_response_id` 续接裁剪掉的前缀消息条数。
        continuation_trimmed_items: u32,
    },
}

/// 自动提取的关键排障响应头白名单（全小写）。
const TROUBLESHOOTING_HEADER_ALLOWLIST: &[&str] = &[
    "x-request-id",
    "cf-ray",
    "anthropic-request-id",
    "openai-processing-ms",
    "openai-request-id",
    "retry-after",
    "content-type",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-remaining-tokens",
    "x-ratelimit-reset-requests",
    "x-ratelimit-reset-tokens",
    "x-amzn-requestid",
    "x-goog-request-id",
    "x-cloudaicompanion-trace-id",
    "x-trace-id",
    "traceparent",
];

/// 从有序 Header 切片中提炼关键排障头白名单（不复制无关或涉密头）。
pub fn extract_troubleshooting_headers<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    let mut extracted = Vec::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if TROUBLESHOOTING_HEADER_ALLOWLIST.contains(&lower.as_str()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                extracted.push((lower, trimmed.chars().take(256).collect()));
            }
        }
    }
    extracted
}

/// 比较改写前后的两棵 JSON 值，只提取发生变动的 JSON Pointer 路径（最多 64 条，不含明文内容）。
pub fn diff_json_pointer_paths(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Vec<String> {
    let mut paths = Vec::new();
    diff_json_inner(before, after, "", &mut paths, 64);
    paths
}

fn diff_json_inner(
    before: &serde_json::Value,
    after: &serde_json::Value,
    prefix: &str,
    out: &mut Vec<String>,
    limit: usize,
) {
    if out.len() >= limit || before == after {
        return;
    }
    match (before, after) {
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            for (k, av) in a {
                let ptr = format!("{prefix}/{}", escape_json_pointer(k));
                match b.get(k) {
                    Some(bv) => diff_json_inner(av, bv, &ptr, out, limit),
                    None if out.len() < limit => out.push(ptr),
                    None => return,
                }
            }
            for k in b.keys() {
                if !a.contains_key(k) && out.len() < limit {
                    out.push(format!("{prefix}/{}", escape_json_pointer(k)));
                }
            }
        }
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            let shared = a.len().min(b.len());
            for i in 0..shared {
                let ptr = format!("{prefix}/{i}");
                diff_json_inner(&a[i], &b[i], &ptr, out, limit);
            }
            for i in shared..a.len().max(b.len()) {
                if out.len() < limit {
                    out.push(format!("{prefix}/{i}"));
                }
            }
        }
        _ => {
            if out.len() < limit {
                out.push(if prefix.is_empty() {
                    "/".to_owned()
                } else {
                    prefix.to_owned()
                });
            }
        }
    }
}

fn escape_json_pointer(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_fingerprint_is_stable_and_distinguishes_causes() {
        let fp1 = compute_error_fingerprint(&ErrorFingerprintInput {
            stage: "upstream",
            error_code: "upstream_status",
            domain_or_vendor: "openai",
            protocol: "open_responses",
            http_status: Some(429),
            upstream_error_type: "rate_limit_exceeded",
        });
        let fp2 = compute_error_fingerprint(&ErrorFingerprintInput {
            stage: "UPSTREAM",
            error_code: "upstream_status",
            domain_or_vendor: "OpenAI",
            protocol: "open_responses",
            http_status: Some(429),
            upstream_error_type: "rate_limit_exceeded",
        });
        let fp3 = compute_error_fingerprint(&ErrorFingerprintInput {
            stage: "upstream",
            error_code: "upstream_status",
            domain_or_vendor: "openai",
            protocol: "open_responses",
            http_status: Some(500),
            upstream_error_type: "server_error",
        });
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
        assert_eq!(fp1.len(), 64);
    }

    #[test]
    fn diff_json_pointer_paths_records_only_changed_locations_without_values() {
        let before = serde_json::json!({
            "model": "gpt-5",
            "instructions": "old secret prompt",
            "tools": [{"name": "a"}, {"name": "b"}]
        });
        let after = serde_json::json!({
            "model": "gpt-5",
            "instructions": "rewritten prompt",
            "tools": [{"name": "a"}, {"name": "c"}],
            "temperature": 0.2
        });
        let paths = diff_json_pointer_paths(&before, &after);
        assert_eq!(
            paths,
            vec!["/instructions", "/tools/1/name", "/temperature"]
        );
    }

    #[test]
    fn extract_troubleshooting_headers_filters_to_allowlist() {
        let headers = vec![
            ("X-Request-Id", "req_123"),
            ("Authorization", "Bearer secret"),
            ("CF-Ray", "8abc-SJC"),
            ("Retry-After", "30"),
            ("X-Cloudaicompanion-Trace-Id", "1c1d3ab2817f271"),
            ("Set-Cookie", "session=secret"),
        ];
        let extracted = extract_troubleshooting_headers(headers);
        assert_eq!(
            extracted,
            vec![
                ("x-request-id".to_owned(), "req_123".to_owned()),
                ("cf-ray".to_owned(), "8abc-SJC".to_owned()),
                ("retry-after".to_owned(), "30".to_owned()),
                (
                    "x-cloudaicompanion-trace-id".to_owned(),
                    "1c1d3ab2817f271".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn prefix_diagnostics_checkpoint_roundtrips_and_matches_shared_webui_contract() {
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../frontend/stravia-webui/test/fixtures/prefix-diagnostics-contract.json");
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&fixture_path)
                .expect("read shared prefix-diagnostics-contract.json"),
        )
        .expect("parse shared prefix-diagnostics-contract.json");

        // 含可靠基线与精确降级计数时的完整往返，且与前端共享契约 JSON 字节级字段对齐。
        let full = DecisionCheckpoint::PrefixDiagnostics {
            controls_hash_prefix: "0123456789abcdef".into(),
            total_items: 8,
            matched_prefix_units: Some(12),
            total_units: 15,
            divergence_item_index: Some(6),
            affinity_source: Some("prefix_cache".into()),
            trajectory_epoch: 2,
            provider_switched: true,
            protected_reasoning_stripped_count: 3,
            mid_conv_system_downgraded_count: Some(1),
            configuration_updates_removed_count: 1,
            inline_boundary_preserved: true,
            continuation_trimmed_items: 4,
        };
        let encoded = serde_json::to_value(&full).expect("serialize full PrefixDiagnostics");
        assert_eq!(encoded, fixture["full"]);
        let decoded: DecisionCheckpoint =
            serde_json::from_value(encoded).expect("deserialize full PrefixDiagnostics");
        assert_eq!(decoded, full);

        // 无可靠基线且未走宿主降级统计时，可选字段必须省略而非伪造 0。
        let minimal = DecisionCheckpoint::PrefixDiagnostics {
            controls_hash_prefix: "fedcba9876543210".into(),
            total_items: 2,
            matched_prefix_units: None,
            total_units: 4,
            divergence_item_index: None,
            affinity_source: None,
            trajectory_epoch: 0,
            provider_switched: false,
            protected_reasoning_stripped_count: 0,
            mid_conv_system_downgraded_count: None,
            configuration_updates_removed_count: 0,
            inline_boundary_preserved: false,
            continuation_trimmed_items: 0,
        };
        let encoded_min =
            serde_json::to_value(&minimal).expect("serialize minimal PrefixDiagnostics");
        assert_eq!(encoded_min, fixture["minimal"]);
        let obj = encoded_min.as_object().expect("object");
        assert!(!obj.contains_key("matched_prefix_units"));
        assert!(!obj.contains_key("divergence_item_index"));
        assert!(!obj.contains_key("affinity_source"));
        assert!(!obj.contains_key("mid_conv_system_downgraded_count"));
        let decoded_min: DecisionCheckpoint =
            serde_json::from_value(encoded_min).expect("deserialize minimal PrefixDiagnostics");
        assert_eq!(decoded_min, minimal);

        // 旧帧缺少 total_items 时通过 #[serde(default)] 平滑反序列化为 0。
        let legacy_prefix: DecisionCheckpoint = serde_json::from_value(serde_json::json!({
            "checkpoint": "prefix_diagnostics",
            "controls_hash_prefix": "fedcba9876543210",
            "total_units": 4,
            "trajectory_epoch": 0,
            "provider_switched": false,
            "protected_reasoning_stripped_count": 0,
            "configuration_updates_removed_count": 0,
            "inline_boundary_preserved": false,
            "continuation_trimmed_items": 0
        }))
        .expect("legacy prefix_diagnostics without total_items deserializes");
        assert!(matches!(
            legacy_prefix,
            DecisionCheckpoint::PrefixDiagnostics { total_items: 0, .. }
        ));

        // 旧检查点 JSON 不受新增变体影响，继续正常反序列化。
        let legacy: DecisionCheckpoint = serde_json::from_value(serde_json::json!({
            "checkpoint": "routing_selection",
            "route_id": "gpt-5",
            "strategy": "priority",
            "selected_target_id": "openai:gpt-5"
        }))
        .expect("legacy checkpoint deserializes");
        assert!(matches!(
            legacy,
            DecisionCheckpoint::RoutingSelection { .. }
        ));
    }
}
