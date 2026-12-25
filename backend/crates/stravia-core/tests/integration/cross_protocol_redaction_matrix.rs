//! 跨协议工具调用与可逆脱敏 4 不变量 CI 矩阵测试。
//!
//! 覆盖 4×4 标准协议（OpenAI Chat / Open Responses / Anthropic Messages / Google Gemini）
//! 与 6 类合成载荷（P1–P6），验证：
//! - `I1-NoLeak`：出站编码后的 wire JSON 绝不泄露任何合成明文凭据；
//! - `I2-LosslessRoundTrip`：非流式与逐字节/乱序流式还原无损还原原始载荷，不双重转义；
//! - `I3-NoPrivateMetaLeak`：任何私有元键（`__stravia_*` / `__open_responses_*` / `__devin_*` /
//!   `__google_media_part`）与跨协议 `protocol_native` 绝不泄露到出站 wire；
//! - `I4-NonRetryableLocalError`：所有 `RedactionError` 变体映射为本地非重试 HTTP 状态（422/500/503），
//!   永不回落为 502。

use std::sync::Arc;

use futures::StreamExt;
use serde_json::{Value, json};
use stravia_core::Gateway;
use stravia_core::config::GatewayConfig;
use stravia_core::db::models::CreateApiKey;
use stravia_protocol_codec::codec::namespace_tools::OPEN_RESPONSES_ITEM_FIELDS_META;
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::model_turn::{CanonicalEvent, ModelTurnError};
use stravia_runtime_contract::protocol::ids::{
    ANTHROPIC_MESSAGES_2023_06_01, GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    OPEN_RESPONSES_2026_04_24, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, Protocol, ProtocolEndpoint,
};
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiItemMetadata, AiRequest, AiResponse, AiStreamDelta, ContentBlock, CustomTool,
    MessageContent, NativeTool, Role, ToolArgumentsFormat, ToolCall, ToolSpec,
};
use stravia_runtime_contract::redaction::{RedactionError, RedactionTrace, outbound_restore_error};

/// 100% 合成占位凭据（精确 40 字符 `ghp_` + 36 字符，匹配内置 GitHub PAT 规则，非真实凭据）。
const SYNTHETIC_SECRET: &str = "ghp_SyntheticTestMatrixSecret0123456789A";

const ALL_ENDPOINTS: [ProtocolEndpoint; 4] = [
    OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
    OPEN_RESPONSES_2026_04_24,
    ANTHROPIC_MESSAGES_2023_06_01,
    GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
];

const FORBIDDEN_PRIVATE_META_MARKERS: [&str; 4] = [
    "\"__stravia_",
    "\"__open_responses_",
    "\"__devin_",
    "\"__google_media_part\"",
];

async fn test_gateway_with_redaction() -> (tempfile::TempDir, Gateway, Principal) {
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    gateway
        .storage
        .settings()
        .set(stravia_credential_protection::SETTING_KEY, "true")
        .await
        .unwrap();
    let created = gateway
        .storage
        .api_keys()
        .unwrap()
        .create(
            None,
            CreateApiKey {
                name: "cross-protocol-redaction-matrix".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let principal = Principal::new(created.id);
    (directory, gateway, principal)
}

fn assert_i1_no_leak(label: &str, wire_json: &str) {
    assert!(
        !wire_json.contains(SYNTHETIC_SECRET),
        "I1-NoLeak violated for {label}: raw synthetic secret leaked into wire body: {wire_json}"
    );
}

fn assert_i3_no_private_meta_leak(label: &str, wire_json: &str) {
    for marker in FORBIDDEN_PRIVATE_META_MARKERS {
        assert!(
            !wire_json.contains(marker),
            "I3-NoPrivateMetaLeak violated for {label}: forbidden private key prefix {marker} leaked into wire body: {wire_json}"
        );
    }
}

fn user_text_item(text: &str) -> AiItem {
    AiItem {
        role: Role::User,
        content: MessageContent::Text(text.to_owned().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

fn custom_exec_native_tool() -> NativeTool {
    NativeTool::Custom(CustomTool {
        name: "exec".into(),
        description: Some("Run shell snippet".into()),
        grammar: None,
        defer_loading: None,
    })
}

fn standard_json_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "run_cmd".into(),
        description: Some("Run command".into()),
        parameters: json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string" }
            },
            "required": ["cmd"]
        }),
        strict: None,
        defer_loading: None,
    }
}

fn build_meta_with_three_zones(secret_in_native: &str) -> Box<AiItemMetadata> {
    let mut meta = AiItemMetadata::default();
    // Zone 1B: 内部运行态标志
    meta.insert_extension("__stravia_history_ref", json!("hist_ref_001"))
        .unwrap();
    meta.insert_extension("__stravia_tool_payload_kind", json!("text"))
        .unwrap();
    // Zone 2: Open Responses 协议原生高保真包
    meta.insert_extension(
        OPEN_RESPONSES_ITEM_FIELDS_META,
        json!({ "custom_note": secret_in_native }),
    )
    .unwrap();
    // Zone 3: 推理内容扩展（Chat 生态）
    meta.insert_extension(
        "reasoning_content",
        json!(format!("thinking with {secret_in_native}")),
    )
    .unwrap();
    Box::new(meta)
}

/// 构造包含 P1（PlainText `"\${p}view.cjs"`）、P2（标准 JSON）、P3（非 `\u` 非法转义）、
/// P4（截断尾反斜杠）与 P6（Refusal + reasoning_content + Zone 2 + Zone 1B）的规范请求。
fn build_matrix_request(payload_case: &str) -> (AiRequest, String) {
    let mut request = AiRequest::new("test-model", Vec::new());
    request.tools = Some(vec![standard_json_tool_spec()]);
    request
        .parameters
        .native_tools
        .push(custom_exec_native_tool());

    match payload_case {
        "P1_plain_text_shell_dollar" => {
            let raw_args = format!(
                "node \"\\${{p}}view.cjs\" --token \"{SYNTHETIC_SECRET}\" && echo \"$HOME\""
            );
            let mut call_item =
                AiItem::function_call(ToolCall::plain_text("call_p1", "exec", raw_args.clone()));
            call_item.meta = Some(build_meta_with_three_zones(SYNTHETIC_SECRET));
            let mut out_item =
                AiItem::function_call_output("call_p1", json!(format!("ok:{SYNTHETIC_SECRET}")));
            out_item.set_custom_tool_output(true);
            request.items = vec![
                user_text_item("run p1"),
                call_item,
                out_item,
                user_text_item("continue"),
            ];
            (request, raw_args)
        }
        "P2_json_standard_secret" => {
            let raw_args = json!({
                "cmd": format!("curl -H \"Authorization: Bearer {SYNTHETIC_SECRET}\" \"a\\nb\""),
                "tag": "<v1>"
            })
            .to_string();
            let call_item = AiItem::function_call(ToolCall {
                id: "call_p2".into(),
                name: "run_cmd".into(),
                arguments: raw_args.clone(),
                format: ToolArgumentsFormat::Json,
            });
            request.items = vec![
                user_text_item("run p2"),
                call_item,
                AiItem::function_call_output("call_p2", json!("done")),
                user_text_item("continue"),
            ];
            (request, raw_args)
        }
        "P3_json_non_unicode_illegal_escape" => {
            // 包含 \d / \s / \$ / \' / \U 非法 JSON 转义，同时携带合成凭据
            let raw_args = format!(
                r#"{{"cmd":"rg '\\d+\\s*' \"\\${{p}}view.cjs\" \\U --tok {SYNTHETIC_SECRET}"}}"#
            );
            let call_item = AiItem::function_call(ToolCall {
                id: "call_p3".into(),
                name: "run_cmd".into(),
                arguments: raw_args.clone(),
                format: ToolArgumentsFormat::Json,
            });
            request.items = vec![
                user_text_item("run p3"),
                call_item,
                AiItem::function_call_output("call_p3", json!("done")),
                user_text_item("continue"),
            ];
            (request, raw_args)
        }
        "P4_json_truncated_trailing_backslash" => {
            // 模拟 max_tokens 在字符串中间以反斜杠截断
            let raw_args = format!(r#"{{"cmd":"curl -H {SYNTHETIC_SECRET} \"#);
            let call_item = AiItem::function_call(ToolCall {
                id: "call_p4".into(),
                name: "run_cmd".into(),
                arguments: raw_args.clone(),
                format: ToolArgumentsFormat::Json,
            });
            request.items = vec![
                user_text_item("run p4"),
                call_item,
                AiItem::function_call_output("call_p4", json!("done")),
                user_text_item("continue"),
            ];
            (request, raw_args)
        }
        "P6_meta_reasoning_refusal_and_private_bags" => {
            let refusal_text = format!("cannot disclose {SYNTHETIC_SECRET}");
            let mut assistant = AiItem {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Text {
                        text: Arc::new("partial answer".into()),
                        cache_control: None,
                    },
                    ContentBlock::Refusal {
                        refusal: refusal_text.clone(),
                    },
                ]),
                tool_calls: None,
                tool_call_id: None,
                meta: Some(build_meta_with_three_zones(SYNTHETIC_SECRET)),
            };
            assistant
                .meta
                .as_mut()
                .unwrap()
                .insert_extension("__stravia_synthetic_flag", json!(true))
                .unwrap();
            request.items = vec![
                user_text_item("run p6"),
                assistant,
                user_text_item("continue"),
            ];
            (request, refusal_text)
        }
        other => panic!("unexpected payload case: {other}"),
    }
}

#[tokio::test]
async fn cross_protocol_4x4_matrix_enforces_no_leak_roundtrip_and_no_private_meta() {
    let (_dir, gateway, principal) = test_gateway_with_redaction().await;
    let payload_cases = [
        "P1_plain_text_shell_dollar",
        "P2_json_standard_secret",
        "P3_json_non_unicode_illegal_escape",
        "P4_json_truncated_trailing_backslash",
        "P6_meta_reasoning_refusal_and_private_bags",
    ];

    for ingress in ALL_ENDPOINTS {
        for egress in ALL_ENDPOINTS {
            for payload_case in payload_cases {
                let label = format!("{ingress} -> {egress} [{payload_case}]");
                let (req, original_payload) = build_matrix_request(payload_case);
                let mut protected = Arc::new(req);

                // 1. 入站保护：所有非对抗载荷必须成功脱敏并创建/复用映射。
                let mappings = gateway
                    .redaction
                    .protect(&principal, &mut protected, None)
                    .await
                    .unwrap_or_else(|err| panic!("protect failed for {label}: {err}"));
                assert!(
                    !mappings.is_empty(),
                    "expected synthetic secret mapping for {label}"
                );

                // 提取保护后的工具参数或 refusal 文本用于模拟上游回显。
                let protected_clone = (*protected).clone();
                let protected_wire_value = ProtocolTransform::global()
                    .bind(ingress, egress)
                    .unwrap()
                    .encode_request(protected_clone.clone())
                    .unwrap_or_else(|err| panic!("encode_request failed for {label}: {err}"));
                let wire_json = serde_json::to_string(&protected_wire_value.body).unwrap();

                // I1-NoLeak
                assert_i1_no_leak(&label, &wire_json);
                // I3-NoPrivateMetaLeak
                assert_i3_no_private_meta_leak(&label, &wire_json);

                // 跨协议时 Zone 2 `protocol_native` 的 `custom_note` 不应泄露到非 OpenResponses 协议。
                if egress.protocol != Protocol::OpenResponses {
                    assert!(
                        !wire_json.contains("custom_note"),
                        "I3-NoPrivateMetaLeak violated for {label}: foreign protocol_native field leaked cross-protocol: {wire_json}"
                    );
                }

                // 2. I2-LosslessRoundTrip（非流式 + 逐段流式 + ToolCallComplete/ItemDone 竞态顺序）
                match payload_case {
                    "P1_plain_text_shell_dollar"
                    | "P2_json_standard_secret"
                    | "P3_json_non_unicode_illegal_escape"
                    | "P4_json_truncated_trailing_backslash" => {
                        let protected_call =
                            protected_clone.items[1].tool_calls.as_ref().unwrap()[0].clone();
                        assert!(
                            !protected_call.arguments.contains(SYNTHETIC_SECRET),
                            "I1-NoLeak violated inside canonical tool call for {label}"
                        );

                        // 2a. 流式还原：按 UTF-8 字符边界每 2 字符切分 + ToolCallComplete 后紧跟 ItemDone
                        let mut deltas = vec![AiStreamDelta::ToolCallStart {
                            index: 0,
                            id: protected_call.id.to_string(),
                            name: protected_call.name.clone(),
                            format: protected_call.format,
                        }];
                        let chars: Vec<char> = protected_call.arguments.chars().collect();
                        for chunk in chars.chunks(2) {
                            deltas.push(AiStreamDelta::ToolCallDelta {
                                index: 0,
                                arguments: chunk.iter().collect(),
                            });
                        }
                        deltas.push(AiStreamDelta::ToolCallComplete {
                            index: 0,
                            tool_call: protected_call.clone(),
                        });
                        deltas.push(AiStreamDelta::ItemDone {
                            index: 0,
                            item: AiItem::function_call(protected_call.clone()),
                        });
                        deltas.push(AiStreamDelta::Done {
                            stop_reason: "tool_calls".into(),
                        });

                        let response = AiResponse {
                            id: "resp_matrix".into(),
                            model: "test-model".into(),
                            items: vec![AiItem::function_call(protected_call.clone())],
                            stop_reason: Some("tool_calls".into()),
                            usage: Default::default(),
                            error: None,
                            vendor: Default::default(),
                            trusted_media_turn_ids: Default::default(),
                        };

                        let mut events: Vec<Result<CanonicalEvent, ModelTurnError>> = deltas
                            .into_iter()
                            .map(|d| Ok(CanonicalEvent::Delta(d)))
                            .collect();
                        events.push(Ok(CanonicalEvent::Completed(Box::new(response))));

                        let trace = RedactionTrace::default();
                        let mut stream = gateway.redaction.restore_stream(
                            Box::pin(futures::stream::iter(events)),
                            mappings.clone(),
                            trace,
                            None,
                        );

                        let mut streamed_args = String::new();
                        let mut complete_args = None;
                        let mut item_done_args = None;
                        let mut completed_resp_args = None;

                        while let Some(ev) = stream.next().await {
                            let ev = ev.unwrap_or_else(|err| {
                                panic!("restore_stream failed for {label}: {err:?}")
                            });
                            match ev {
                                CanonicalEvent::Delta(AiStreamDelta::ToolCallDelta {
                                    arguments,
                                    ..
                                }) => streamed_args.push_str(&arguments),
                                CanonicalEvent::Delta(AiStreamDelta::ToolCallComplete {
                                    tool_call,
                                    ..
                                }) => complete_args = Some(tool_call.arguments),
                                CanonicalEvent::Delta(AiStreamDelta::ItemDone { item, .. }) => {
                                    item_done_args = item
                                        .tool_calls
                                        .and_then(|mut c| c.pop())
                                        .map(|c| c.arguments);
                                }
                                CanonicalEvent::Completed(resp) => {
                                    completed_resp_args = resp.items[0]
                                        .tool_calls
                                        .as_ref()
                                        .map(|c| c[0].arguments.clone());
                                }
                                _ => {}
                            }
                        }

                        assert_eq!(
                            streamed_args, original_payload,
                            "I2-LosslessRoundTrip violated on streamed ToolCallDelta for {label}"
                        );
                        assert_eq!(
                            complete_args.as_deref(),
                            Some(original_payload.as_str()),
                            "I2-LosslessRoundTrip violated on ToolCallComplete for {label}"
                        );
                        assert_eq!(
                            item_done_args.as_deref(),
                            Some(original_payload.as_str()),
                            "I2-LosslessRoundTrip violated on ItemDone for {label}"
                        );
                        assert_eq!(
                            completed_resp_args.as_deref(),
                            Some(original_payload.as_str()),
                            "I2-LosslessRoundTrip violated on Completed AiResponse for {label}"
                        );
                    }
                    "P6_meta_reasoning_refusal_and_private_bags" => {
                        let protected_assistant = protected_clone.items[1].clone();
                        let response = AiResponse {
                            id: "resp_p6".into(),
                            model: "test-model".into(),
                            items: vec![protected_assistant],
                            stop_reason: Some("stop".into()),
                            usage: Default::default(),
                            error: None,
                            vendor: Default::default(),
                            trusted_media_turn_ids: Default::default(),
                        };
                        let trace = RedactionTrace::default();
                        let mut stream = gateway.redaction.restore_stream(
                            Box::pin(futures::stream::iter(vec![Ok(CanonicalEvent::Completed(
                                Box::new(response),
                            ))])),
                            mappings.clone(),
                            trace,
                            None,
                        );
                        let restored = match stream.next().await.unwrap().unwrap() {
                            CanonicalEvent::Completed(resp) => resp,
                            other => panic!("unexpected event for {label}: {other:?}"),
                        };
                        let item = &restored.items[0];
                        let restored_refusal = match &item.content {
                            MessageContent::Blocks(blocks) => blocks.iter().find_map(|b| match b {
                                ContentBlock::Refusal { refusal } => Some(refusal.as_str()),
                                _ => None,
                            }),
                            _ => None,
                        };
                        assert_eq!(
                            restored_refusal,
                            Some(original_payload.as_str()),
                            "I2-LosslessRoundTrip violated on ContentBlock::Refusal for {label}"
                        );
                        assert_eq!(
                            item.meta
                                .as_ref()
                                .and_then(|m| m.object_extensions())
                                .and_then(|ext| ext.get("reasoning_content"))
                                .and_then(Value::as_str),
                            Some(format!("thinking with {SYNTHETIC_SECRET}").as_str()),
                            "I2-LosslessRoundTrip violated on reasoning_content for {label}"
                        );
                        assert_eq!(
                            item.meta
                                .as_ref()
                                .and_then(|m| m.protocol_native())
                                .and_then(|pn| pn.fields.get(OPEN_RESPONSES_ITEM_FIELDS_META))
                                .and_then(|v| v.get("custom_note"))
                                .and_then(Value::as_str),
                            Some(SYNTHETIC_SECRET),
                            "I2-LosslessRoundTrip violated on Zone 2 protocol_native for {label}"
                        );
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    gateway.shutdown().await;
}

#[tokio::test]
async fn p5_adversarial_escape_payloads_fail_closed_and_i4_maps_never_502() {
    let (_dir, gateway, principal) = test_gateway_with_redaction().await;

    // P5 对抗样本：损坏的 \uXXXX、孤立代理项、未转义控制字符、跨非法转义拆分凭据
    let adversarial_args = [
        ("broken_u_hex", r#"{"cmd":"bad \uZZZZ escape"}"#.to_owned()),
        ("truncated_u_hex", r#"{"cmd":"bad \u12"}"#.to_owned()),
        (
            "lone_high_surrogate",
            r#"{"cmd":"bad \uD800 surrogate"}"#.to_owned(),
        ),
        (
            "raw_control_char",
            "{\"cmd\":\"bad \x01 control\"}".to_owned(),
        ),
        (
            "secret_split_across_illegal_escape",
            // 在 `ghp_` 与 `S` 之间插入非法转义 `\S`：去斜杠视图会拼回完整凭据，必须 fail-closed
            format!(
                r#"{{"cmd":"{}\{}"}}"#,
                &SYNTHETIC_SECRET[..4],
                &SYNTHETIC_SECRET[4..]
            ),
        ),
    ];

    // 先在 store 里注册一次凭据，确保 known_secrets 扫描能识别跨非法转义拆分的凭据
    let mut seed = Arc::new(AiRequest::new(
        "test-model",
        vec![user_text_item(&format!("seed {SYNTHETIC_SECRET}"))],
    ));
    let _seed_mappings = gateway
        .redaction
        .protect(&principal, &mut seed, None)
        .await
        .unwrap();

    for (case_name, bad_args) in adversarial_args {
        let mut req = Arc::new(AiRequest::new(
            "test-model",
            vec![AiItem::function_call(ToolCall {
                id: format!("call_{case_name}").into(),
                name: "run_cmd".into(),
                arguments: bad_args,
                format: ToolArgumentsFormat::Json,
            })],
        ));
        let err = match gateway.redaction.protect(&principal, &mut req, None).await {
            Ok(_) => panic!("P5 adversarial case `{case_name}` must fail closed with InvalidText"),
            Err(err) => err,
        };
        assert!(
            matches!(err, RedactionError::InvalidText),
            "expected InvalidText for `{case_name}`, got {err:?}"
        );
        // I4: 入站 InvalidText 必须映射为 redaction_invalid_text（422），绝不是 502。
        let turn_err = ModelTurnError::from(err);
        assert_eq!(turn_err.code, "redaction_invalid_text");
        assert!(turn_err.upstream_status.is_none());
    }

    // I4: 覆盖全部 RedactionError 变体的 ModelTurnError 分类契约
    assert_eq!(
        ModelTurnError::from(RedactionError::AmbiguousToolResult).code,
        "redaction_ambiguous_tool_result"
    );
    assert_eq!(
        ModelTurnError::from(RedactionError::Detection).code,
        "redaction_engine_failed"
    );
    assert_eq!(
        ModelTurnError::from(RedactionError::Storage).code,
        "redaction_storage_unavailable"
    );
    assert_eq!(
        outbound_restore_error(RedactionError::InvalidText).code,
        "reversible_redaction_failed"
    );

    gateway.shutdown().await;
}
