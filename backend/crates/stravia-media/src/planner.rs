use std::collections::HashSet;

use async_trait::async_trait;
use stravia_runtime_contract::Principal;

use crate::host::MediaRoute as Route;
use crate::types::MediaKind;
use stravia_runtime_contract::hook::{
    ActionBatch, ContextItem, EventKind, Hook, HookAction, HookDescriptor, HookEvent, HookId,
    HookRejection, HookSession, ReadExposureScope, ReplaceContextSpan, RequestPatch, ResponsePatch,
    SessionContext,
};
use stravia_runtime_contract::protocol::ir::request::{MediaRoutingMode, MediaRoutingPlan};

pub fn hook(gateway: &crate::host::MediaRuntime) -> std::sync::Arc<dyn Hook> {
    std::sync::Arc::new(MediaPlanningHook {
        gateway: gateway.clone(),
    })
}

struct MediaPlanningHook {
    gateway: crate::host::MediaRuntime,
}

impl Hook for MediaPlanningHook {
    fn descriptor(&self) -> HookDescriptor {
        HookDescriptor {
            id: HookId::new("media-understanding-planner"),
            event_kinds: vec![
                EventKind::Request,
                EventKind::ToolResult,
                EventKind::ClientOutput,
            ],
            requires_full_context: false,
            max_buffered_bytes: 0,
            max_delayed_events: 0,
        }
    }

    fn create_session(&self, context: &SessionContext) -> Box<dyn HookSession> {
        Box::new(MediaPlanningSession {
            gateway: self.gateway.clone(),
            principal: context.principal.clone(),
            run_id: context.run_id.clone(),
            media_deadline: std::time::Instant::now() + super::MEDIA_TOTAL_WALL_TIME,
            inherited_media_turns: context.inherited_media_turns.clone(),
            internal_agent: context.tools_fixed,
            planned: false,
            media_results: Vec::new(),
        })
    }
}

struct MediaPlanningSession {
    gateway: crate::host::MediaRuntime,
    principal: Principal,
    run_id: String,
    media_deadline: std::time::Instant,
    inherited_media_turns: Vec<(usize, Vec<String>)>,
    internal_agent: bool,
    planned: bool,
    media_results: Vec<serde_json::Value>,
}

impl Drop for MediaPlanningSession {
    fn drop(&mut self) {
        self.gateway.media_run_snapshots.remove(&self.run_id);
    }
}

#[async_trait]
impl HookSession for MediaPlanningSession {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String> {
        if let HookEvent::ToolResult { result, .. } = &event {
            if result.tool_id.as_str() == "stravia-read"
                && !result.is_error
                && let Some(value) = result.metadata.get("stravia_media")
            {
                self.media_results.push(value.clone());
            }
            return Ok(ActionBatch::default());
        }
        if let HookEvent::ClientOutput { .. } = &event {
            let turn_ids = collect_trusted_media_turn_ids(&self.media_results);
            if turn_ids.is_empty() {
                return Ok(ActionBatch::default());
            }
            return Ok(ActionBatch::one(HookAction::PatchResponse(
                ResponsePatch::SetTrustedMediaTurnIds(turn_ids),
            )));
        }
        let HookEvent::Request {
            current,
            input_start,
            context,
            read_scope,
            session,
            ..
        } = event
        else {
            return Ok(ActionBatch::default());
        };
        if self.internal_agent || self.planned {
            return Ok(ActionBatch::default());
        }
        let request = current;
        let images = match super::ingest::BridgeLayout::capture(&request.items) {
            Ok(images) => images,
            Err(error) => return Ok(reject(400, &error.code, &error.message)),
        };
        let has_images = images.has_images();
        if !has_images && self.inherited_media_turns.is_empty() {
            return Ok(ActionBatch::default());
        }
        self.planned = true;
        // 显式声明独立有效；冻结的透明注入范围不能因附件或历史回放扩大。
        let scope = match session.transparent_injections {
            Some(snapshot) => read_scope.union(snapshot.read),
            None if self
                .gateway
                .host
                .transparent_injection_enabled(&self.principal)
                .await =>
            {
                read_scope.union(ReadExposureScope::new(false, true))
            }
            None => read_scope,
        };
        let inherited = match self.restore_media_turns(request, scope).await? {
            Some(ReadExposureScope::NONE) if !has_images => return Ok(ActionBatch::default()),
            Some(scope) => scope,
            None if has_images => ReadExposureScope::NONE,
            None => {
                return Ok(reject(
                    503,
                    "media_understanding_unavailable",
                    "Media Understanding is unavailable",
                ));
            }
        };
        let route = match self
            .gateway
            .host
            .match_route(&self.principal, &request.model)
            .await
        {
            Ok(Some(route)) => route,
            Ok(None) => return Ok(ActionBatch::default()),
            Err(error) => return Ok(reject_gateway_error(error)),
        };
        let (native_targets, bridge_targets, tool_targets) = classify_targets(&route);
        if !has_images {
            if tool_targets.is_empty() {
                return Ok(reject(
                    400,
                    "input_modality_unsupported",
                    "No eligible Target can continue Media Understanding",
                ));
            }
            let mut actions = Vec::new();
            if inherited.image() {
                let mut controls = stravia_runtime_contract::protocol::ir::AiRequest::new(
                    request.model.clone(),
                    Vec::new(),
                );
                controls.instructions = request.instructions.clone();
                super::ingest::apply_bridge_instructions(&mut controls);
                actions.push(HookAction::PatchRequest(Box::new(RequestPatch::SetSystem(
                    controls.instructions,
                ))));
            }
            let plan = MediaRoutingPlan {
                mode: MediaRoutingMode::Bridge,
                target_keys: tool_targets,
                source_artifact_ids: Vec::new(),
            };
            actions.extend([
                HookAction::PatchRequest(Box::new(RequestPatch::SetMediaRouting(Some(plan)))),
                HookAction::expose_read(inherited),
            ]);
            return Ok(ActionBatch { actions });
        }
        if !native_targets.is_empty() {
            let plan = MediaRoutingPlan {
                mode: MediaRoutingMode::Native,
                target_keys: native_targets,
                source_artifact_ids: Vec::new(),
            };
            return Ok(ActionBatch {
                actions: vec![HookAction::PatchRequest(Box::new(
                    RequestPatch::SetMediaRouting(Some(plan)),
                ))],
            });
        }
        if bridge_targets.is_empty()
            || !scope.image()
            || !super::platform::is_available(&self.gateway, &self.principal, MediaKind::Image)
                .await
        {
            return Ok(reject(
                400,
                "input_modality_unsupported",
                "No eligible Target can preserve image semantics for this request",
            ));
        }
        // 已处理的 bridge 结果直接复用。只有路由改变、旧 native 图片必须转为
        // bridge 时，才显式重写历史；不能将这种适配伪装成新增输入。
        let rewrites_history = images.before(input_start);
        let rewrite_start = if rewrites_history { 0 } else { input_start };
        let mut pending = stravia_runtime_contract::protocol::ir::AiRequest::new(
            request.model.clone(),
            request.items[rewrite_start..].to_vec(),
        );
        pending.instructions = request.instructions.clone();
        let snapshot = super::snapshot_and_rewrite(
            &self.gateway,
            &self.principal,
            &self.run_id,
            &pending,
            &session.cancellation,
            self.media_deadline,
        );
        let (rewritten, source_ids) = tokio::select! {
            biased;
            _ = session.cancellation.cancelled() => {
                return Ok(reject(499, "cancelled", "Media Understanding cancelled"));
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(self.media_deadline)) => {
                return Ok(reject(
                    504,
                    "deadline_exceeded",
                    "Media Understanding deadline exceeded",
                ));
            }
            result = snapshot => match result {
                Ok(result) => result,
                Err(error) => {
                    return Ok(reject(
                        bridge_error_status(&error.code),
                        &error.code,
                        &error.message,
                    ));
                }
            },
        };
        let plan = MediaRoutingPlan {
            mode: MediaRoutingMode::Bridge,
            target_keys: bridge_targets,
            source_artifact_ids: source_ids
                .iter()
                .map(|source_id| source_id.as_str().to_owned())
                .collect(),
        };
        let mut actions = Vec::new();
        if rewrites_history {
            // 整窗替换必须使用新 ID；按原 AiItem 边界交付，不能将复合工具结果拆开。
            let replacement = rewritten
                .items
                .into_iter()
                .map(ContextItem::message)
                .collect();
            actions.push(HookAction::PatchRequest(Box::new(
                RequestPatch::ReplaceContextSpans(vec![ReplaceContextSpan {
                    start: context
                        .items
                        .first()
                        .expect("image context is nonempty")
                        .id()
                        .clone(),
                    end: context
                        .items
                        .last()
                        .expect("image context is nonempty")
                        .id()
                        .clone(),
                    replacement,
                }]),
            )));
        } else {
            for (index, item) in rewritten.items.into_iter().enumerate() {
                if images.at(input_start + index) {
                    actions.push(HookAction::PatchRequest(Box::new(
                        RequestPatch::SpliceInput {
                            range: index..index + 1,
                            items: vec![item],
                        },
                    )));
                }
            }
        }
        actions.extend([
            HookAction::PatchRequest(Box::new(RequestPatch::SetSystem(rewritten.instructions))),
            HookAction::PatchRequest(Box::new(RequestPatch::SetMediaRouting(Some(plan)))),
            HookAction::expose_read(ReadExposureScope::branches(
                false,
                false,
                true,
                inherited.audio(),
            )),
        ]);
        Ok(ActionBatch { actions })
    }

    fn requires_terminal_buffering(&self) -> bool {
        false
    }
}

impl MediaPlanningSession {
    /// 历史标记只证明来源，不继承上一轮的注入偏好。仅按当前范围恢复可用的父轮次。
    /// 无需续接返回空范围；需要续接但平台能力不可用时返回 None。
    async fn restore_media_turns(
        &self,
        request: &stravia_runtime_contract::protocol::ir::AiRequest,
        scope: ReadExposureScope,
    ) -> Result<Option<ReadExposureScope>, String> {
        if self.inherited_media_turns.is_empty() || !(scope.image() || scope.audio()) {
            return Ok(Some(ReadExposureScope::NONE));
        }
        let turns = materialize_media_turns(request, &self.inherited_media_turns);
        if turns.is_empty() {
            return Ok(Some(ReadExposureScope::NONE));
        }
        let Some(service) = self.gateway.host.service().await else {
            return Ok(None);
        };
        let kinds = service
            .parent_kinds(&self.principal, &turns)
            .await
            .map_err(|error| error.message)?;
        let mut image = None;
        let mut audio = None;
        for (turn, kind) in kinds {
            let available = match kind {
                MediaKind::Image if scope.image() => &mut image,
                MediaKind::Audio if scope.audio() => &mut audio,
                _ => continue,
            };
            if available.is_none() {
                *available =
                    Some(super::platform::is_available(&self.gateway, &self.principal, kind).await);
            }
            if *available == Some(true) {
                self.gateway.media_run_snapshots.allow_turn(
                    &self.run_id,
                    &self.principal,
                    turn,
                    self.media_deadline,
                );
            }
        }
        Ok(match (image, audio) {
            (None, None) => Some(ReadExposureScope::NONE),
            (Some(true), _) | (_, Some(true)) => Some(ReadExposureScope::branches(
                false,
                false,
                image == Some(true),
                audio == Some(true),
            )),
            _ => None,
        })
    }
}

fn materialize_media_turns(
    request: &stravia_runtime_contract::protocol::ir::AiRequest,
    inherited_media_turns: &[(usize, Vec<String>)],
) -> Vec<stravia_runtime_contract::agent::AgentTurnId> {
    let read_call_ids = request
        .items
        .iter()
        .filter(|item| {
            item.meta
                .as_ref()
                .and_then(|meta| meta.get("__stravia_history_marker_restored"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
        .filter_map(|item| item.tool_calls.as_ref())
        .flatten()
        .filter(|call| call.name == "StraviaRead")
        .map(|call| call.id.as_str())
        .collect::<HashSet<_>>();
    let mut turn_ids = Vec::new();
    for item in &request.items {
        if item.role != stravia_runtime_contract::protocol::ir::Role::Tool
            || item
                .meta
                .as_ref()
                .and_then(|meta| meta.get("__stravia_history_marker_restored"))
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        {
            continue;
        }
        let stravia_runtime_contract::protocol::ir::MessageContent::Blocks(blocks) = &item.content
        else {
            continue;
        };
        for block in blocks {
            let stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error: Some(false) | None,
                ..
            } = block
            else {
                continue;
            };
            if !read_call_ids.contains(tool_use_id.as_str()) {
                continue;
            }
            let Some(turn_path) = content.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Ok(turn_id) =
                stravia_runtime_contract::agent::AgentTurnId::from_reference(turn_path)
            else {
                continue;
            };
            if !inherited_media_turns
                .iter()
                .any(|(_, allowed)| allowed.iter().any(|allowed| allowed == turn_id.as_str()))
            {
                continue;
            }
            if !turn_ids
                .iter()
                .any(|existing: &stravia_runtime_contract::agent::AgentTurnId| existing == &turn_id)
            {
                turn_ids.push(turn_id);
            }
        }
    }
    turn_ids
}

fn collect_trusted_media_turn_ids(media_results: &[serde_json::Value]) -> Vec<String> {
    media_results
        .iter()
        .filter_map(|result| {
            let path = result.get("path")?.as_str()?;
            stravia_runtime_contract::agent::AgentTurnId::from_reference(path)
                .ok()
                .map(|turn_id| turn_id.as_str().to_owned())
        })
        .collect()
}

fn classify_targets(model: &Route) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut native_targets = Vec::new();
    let mut bridge_targets = Vec::new();
    let mut tool_targets = Vec::new();
    for target in &model.targets {
        let supports_image = super::platform::supports_image(&target.input_modalities);
        let target_key = format!("{}:{}", target.provider_id, target.model);
        if supports_image {
            native_targets.push(target_key.clone());
        }
        tool_targets.push(target_key.clone());
        if !supports_image {
            bridge_targets.push(target_key);
        }
    }
    (native_targets, bridge_targets, tool_targets)
}

fn reject_gateway_error(error: crate::host::MediaAuthorizationError) -> ActionBatch {
    ActionBatch::one(HookAction::Reject(HookRejection {
        status: error.status,
        code: error.code,
        message: error.message,
    }))
}
fn reject(status: u16, code: &str, message: &str) -> ActionBatch {
    ActionBatch::one(HookAction::Reject(HookRejection {
        status,
        code: code.into(),
        message: message.into(),
    }))
}
fn bridge_error_status(code: &str) -> u16 {
    match code {
        "cancelled" => 499,
        "media_download_failed" => 502,
        "media_understanding_unavailable" => 503,
        "media_storage_failed" => 500,
        _ => 400,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_routing_uses_modalities_without_tool_declarations() {
        let route = Route {
            id: "media-route".into(),
            is_enabled: true,
            text_output: true,
            audio_transcription: false,
            targets: vec![
                crate::host::MediaTarget {
                    provider_id: "native".into(),
                    model: "vision".into(),
                    input_modalities: vec!["text".into(), "image".into()],
                },
                crate::host::MediaTarget {
                    provider_id: "bridge".into(),
                    model: "text".into(),
                    input_modalities: vec!["text".into()],
                },
            ],
        };
        let (native, bridge, tools) = classify_targets(&route);
        assert_eq!(native, vec!["native:vision"]);
        assert_eq!(bridge, vec!["bridge:text"]);
        assert_eq!(tools, vec!["native:vision", "bridge:text"]);
    }

    #[test]
    fn media_planner_rejections_are_typed() {
        let batch = reject(400, "input_modality_unsupported", "unsupported");
        assert!(matches!(
            batch.actions.as_slice(),
            [HookAction::Reject(HookRejection { status: 400, code, .. })]
                if code == "input_modality_unsupported"
        ));
        assert_eq!(bridge_error_status("media_storage_failed"), 500);
        assert_eq!(bridge_error_status("media_understanding_unavailable"), 503);
        assert_eq!(bridge_error_status("media_download_failed"), 502);
        assert_eq!(bridge_error_status("media_source_too_large"), 400);
    }

    #[test]
    fn media_result_collects_trusted_turn_ids_without_client_extension() {
        let turn_ids = collect_trusted_media_turn_ids(&[serde_json::json!({
            "path": "stravia://turns/abcdefghijklmnopqrstuvwxyzab",
            "completion": "complete",
            "artifacts": [],
            "report": {
                "answer": "details",
                "artifacts": [],
                "limitations": []
            }
        })]);
        assert_eq!(turn_ids, vec!["abcdefghijklmnopqrstuvwxyzab"]);
    }

    #[test]
    fn media_turn_materialization_recovers_trusted_restored_tool_results() {
        let mut result = stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::Tool,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                    content_kind: Some(
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    ),
                    tool_use_id: "media-call".into(),
                    content: serde_json::json!({
                        "path": "stravia://turns/bcdefghijklmnopqrstuvwxyzabc",
                        "completion": "complete",
                        "artifacts": [],
                        "report": {
                            "answer": "understood",
                            "artifacts": [],
                            "limitations": []
                        }
                    }),
                    is_error: Some(false),
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: Some("media-call".into()),
            meta: None,
        };
        result.set_graph_metadata(
            None,
            None,
            stravia_runtime_contract::protocol::ir::AiItemProvenance::Platform,
            stravia_runtime_contract::protocol::ir::AiItemAudience::Internal,
        );
        result
            .meta
            .as_mut()
            .expect("graph metadata")
            .insert_extension(
                "__stravia_history_marker_restored",
                serde_json::Value::Bool(true),
            )
            .expect("marker key is not reserved");
        let mut call = stravia_runtime_contract::protocol::ir::AiItem {
            role: stravia_runtime_contract::protocol::ir::Role::Assistant,
            content: stravia_runtime_contract::protocol::ir::MessageContent::Text(
                std::sync::Arc::new(String::new()),
            ),
            tool_calls: Some(vec![stravia_runtime_contract::protocol::ir::ToolCall {
                id: "media-call".into(),
                name: "StraviaRead".into(),
                arguments: String::new(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        };
        call.set_graph_metadata(
            None,
            None,
            stravia_runtime_contract::protocol::ir::AiItemProvenance::Platform,
            stravia_runtime_contract::protocol::ir::AiItemAudience::Internal,
        );
        call.meta
            .as_mut()
            .expect("graph metadata")
            .insert_extension(
                "__stravia_history_marker_restored",
                serde_json::Value::Bool(true),
            )
            .expect("marker key is not reserved");
        let mut request =
            stravia_runtime_contract::protocol::ir::AiRequest::new("model", vec![call, result]);

        let allowed = [(0, vec!["bcdefghijklmnopqrstuvwxyzabc".into()])];
        let turns = materialize_media_turns(&request, &allowed);

        assert_eq!(
            turns,
            vec![stravia_runtime_contract::agent::AgentTurnId::new(
                "bcdefghijklmnopqrstuvwxyzabc"
            )]
        );

        request.items[0].tool_calls.as_mut().unwrap()[0].name = "ThirdParty".into();
        assert!(materialize_media_turns(&request, &allowed).is_empty());
    }
}
