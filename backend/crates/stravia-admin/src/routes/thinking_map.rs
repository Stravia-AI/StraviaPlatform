use super::*;
use std::collections::{BTreeMap, HashMap};

/// 计算路由目标分组使用的供应商类型键：
/// 同一供应商类型下相同上游模型 ID 才聚合为一个模型组；
/// `custom` 通用配置按线协议进一步区分，避免不同协议的自定义连接错误聚合。
pub(super) fn target_group_provider_type(provider: &stravia_core::db::models::Provider) -> String {
    if let Some(vendor) = provider
        .vendor
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if vendor == "custom" {
            let protocol = provider.protocol.trim();
            return if protocol.is_empty() {
                "custom".to_owned()
            } else {
                format!("custom:{protocol}")
            };
        }
        return vendor.to_owned();
    }
    if let Some(preset) = provider
        .preset_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return preset.to_owned();
    }
    let protocol = provider.protocol.trim();
    if !protocol.is_empty() {
        return protocol.to_owned();
    }
    format!("provider:{}", provider.id.trim())
}

#[derive(PartialEq, Eq, Clone)]
struct EffectiveTargetProfile {
    first_token_timeout_ms: i64,
    target_retry_budget: i32,
    target_cooldown_ms: i64,
    controls: Vec<(
        ThinkingLevel,
        Option<stravia_runtime_contract::thinking::TargetThinkingControl>,
    )>,
}

fn effective_create_target_profile(target: &CreateTarget) -> EffectiveTargetProfile {
    EffectiveTargetProfile {
        first_token_timeout_ms: target
            .first_token_timeout_ms
            .unwrap_or(DEFAULT_FIRST_TOKEN_TIMEOUT_MS),
        target_retry_budget: target
            .target_retry_budget
            .unwrap_or(DEFAULT_TARGET_RETRY_BUDGET),
        target_cooldown_ms: target
            .target_cooldown_ms
            .unwrap_or(DEFAULT_TARGET_COOLDOWN_MS),
        controls: ThinkingLevel::ALL
            .into_iter()
            .map(|level| {
                let control = target
                    .thinking_level_map
                    .iter()
                    .find(|row| row.level == level)
                    .map(|row| row.control.clone());
                (level, control)
            })
            .collect(),
    }
}

fn effective_saved_target_profile(target: &TargetConfig) -> EffectiveTargetProfile {
    EffectiveTargetProfile {
        first_token_timeout_ms: target.first_token_timeout_ms,
        target_retry_budget: target.target_retry_budget,
        target_cooldown_ms: target.target_cooldown_ms,
        controls: ThinkingLevel::ALL
            .into_iter()
            .map(|level| {
                let control = target
                    .thinking_level_map
                    .iter()
                    .find(|row| row.level == level)
                    .map(|row| row.control.clone());
                (level, control)
            })
            .collect(),
    }
}

impl RouteModule<'_> {
    pub(super) async fn prepare_thinking_maps(
        &self,
        existing: &[TargetConfig],
        proposed: &mut [CreateTarget],
    ) -> anyhow::Result<()> {
        for target in proposed {
            if target.worker_id.is_some() {
                target.thinking_level_map.clear();
                continue;
            }
            let model = target.model.clone();
            let provider_model = self
                .target_model(target.provider_id.trim(), model.trim())
                .await?
                .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_model()))?;
            let provider = self.get_provider(target.provider_id.trim()).await?;
            let current = existing.iter().find(|current| {
                current
                    .provider_id()
                    .is_some_and(|id| id.as_str() == target.provider_id.trim())
                    && current
                        .model()
                        .is_some_and(|m| m.as_str() == model.as_str())
            });
            if let Some(current) = current {
                if target.thinking_level_map.is_empty() {
                    if current.thinking_level_map.is_empty() {
                        target.thinking_level_map =
                            generate_thinking_level_map(&provider_model.metadata);
                    } else {
                        target.thinking_level_map = current.thinking_level_map.clone();
                    }
                } else {
                    let submitted = std::mem::take(&mut target.thinking_level_map);
                    target.thinking_level_map = ThinkingLevel::ALL
                        .into_iter()
                        .map(|level| {
                            if let Some(mut row) =
                                submitted.iter().find(|row| row.level == level).cloned()
                            {
                                let unchanged = current
                                    .thinking_level_map
                                    .iter()
                                    .find(|old| old.level == level)
                                    .is_some_and(|old| old.control == row.control);
                                row.source = if unchanged {
                                    current
                                        .thinking_level_map
                                        .iter()
                                        .find(|old| old.level == level)
                                        .map(|old| old.source)
                                        .unwrap_or(ThinkingMappingSource::Overridden)
                                } else {
                                    ThinkingMappingSource::Overridden
                                };
                                row
                            } else {
                                current
                                    .thinking_level_map
                                    .iter()
                                    .find(|old| old.level == level)
                                    .cloned()
                                    .unwrap_or(stravia_core::thinking::ThinkingLevelMapping {
                                        level,
                                        control: stravia_runtime_contract::thinking::TargetThinkingControl::Hidden,
                                        source: ThinkingMappingSource::Generated,
                                    })
                            }
                        })
                        .collect();
                }
                hide_unwritable_generated_controls(
                    &provider,
                    &provider_model.metadata,
                    &mut target.thinking_level_map,
                );
                continue;
            }

            let mut generated = generate_thinking_level_map(&provider_model.metadata);
            hide_unwritable_generated_controls(&provider, &provider_model.metadata, &mut generated);
            let submitted = std::mem::take(&mut target.thinking_level_map);
            target.thinking_level_map = ThinkingLevel::ALL
                .into_iter()
                .map(|level| {
                    let generated_row = generated
                        .iter()
                        .find(|row| row.level == level)
                        .cloned()
                        .expect("generated map contains every Thinking Level");
                    submitted
                        .iter()
                        .find(|row| row.level == level)
                        .cloned()
                        .map(|mut row| {
                            if !(row.source == ThinkingMappingSource::Generated
                                && row.control == generated_row.control)
                            {
                                row.source = ThinkingMappingSource::Overridden;
                            }
                            row
                        })
                        .unwrap_or(generated_row)
                })
                .collect();
        }
        Ok(())
    }

    async fn resolve_provider_types(
        &self,
        targets: &[CreateTarget],
    ) -> anyhow::Result<HashMap<String, String>> {
        let mut types = HashMap::new();
        for target in targets {
            let provider_id = target.provider_id.trim();
            if provider_id.is_empty() || types.contains_key(provider_id) {
                continue;
            }
            let provider = self.get_provider(provider_id).await?;
            types.insert(
                provider_id.to_owned(),
                target_group_provider_type(&provider),
            );
        }
        Ok(types)
    }

    /// 校验并解析同层同供应商类型同模型组内每个 Target 的 `config_mode`。
    /// 显式声明为 `shared` 的同组成员必须拥有一致的超时、重试预算、冷却与思考映射控制；
    /// 省略 `config_mode` 的旧调用方按存量与组内一致性安全推导，避免静默覆写或破坏兼容。
    pub(super) async fn resolve_target_config_modes(
        &self,
        existing: &[TargetConfig],
        proposed: &mut [CreateTarget],
    ) -> anyhow::Result<()> {
        let provider_types = self.resolve_provider_types(proposed).await?;
        let mut groups: BTreeMap<(bool, i32, String, String), Vec<usize>> = BTreeMap::new();
        for (index, target) in proposed.iter().enumerate() {
            let provider_type = if let Some(worker_id) = target.worker_id.as_deref() {
                format!(
                    "worker:{}:{}",
                    worker_id.trim(),
                    target.worker_engine_id.as_deref().unwrap_or("").trim()
                )
            } else {
                provider_types
                    .get(target.provider_id.trim())
                    .cloned()
                    .unwrap_or_default()
            };
            let key = (
                target.enabled,
                target.priority.unwrap_or(DEFAULT_TARGET_PRIORITY),
                provider_type,
                target.model.trim().to_owned(),
            );
            groups.entry(key).or_default().push(index);
        }

        for ((enabled, priority, provider_type, model), indices) in groups {
            let profiles: Vec<EffectiveTargetProfile> = indices
                .iter()
                .map(|&idx| effective_create_target_profile(&proposed[idx]))
                .collect();

            let explicit_shared: Vec<usize> = indices
                .iter()
                .enumerate()
                .filter_map(|(pos, _)| {
                    (proposed[indices[pos]].config_mode == Some(TargetConfigMode::Shared))
                        .then_some(pos)
                })
                .collect();

            if explicit_shared.len() > 1 {
                let anchor = &profiles[explicit_shared[0]];
                if explicit_shared.iter().any(|&pos| &profiles[pos] != anchor) {
                    return Err(AdminErrorKind::Conflict.error(
                        "TARGET_GROUP_CONFIG_CONFLICT",
                        "Shared targets in the same model group must have identical timeout, retry budget, cooldown, and thinking controls",
                        serde_json::json!({
                            "model": model,
                            "provider_type": provider_type,
                            "enabled": enabled,
                            "priority": priority,
                        }),
                    ));
                }
            }

            let baseline = if let Some(&first_shared) = explicit_shared.first() {
                Some(profiles[first_shared].clone())
            } else {
                // 仅在全部省略 config_mode 且存在多数一致配置（或全组一致）时作为共享基线。
                let mut counts: Vec<(usize, usize)> = Vec::new();
                for pos in 0..profiles.len() {
                    if proposed[indices[pos]].config_mode == Some(TargetConfigMode::Custom) {
                        continue;
                    }
                    if let Some((_, count)) = counts
                        .iter_mut()
                        .find(|(rep, _)| profiles[*rep] == profiles[pos])
                    {
                        *count += 1;
                    } else {
                        counts.push((pos, 1));
                    }
                }
                if counts.len() == 1 {
                    Some(profiles[counts[0].0].clone())
                } else {
                    counts
                        .into_iter()
                        .filter(|(_, count)| *count > 1)
                        .max_by_key(|(_, count)| *count)
                        .map(|(rep, _)| profiles[rep].clone())
                }
            };

            for (pos, &idx) in indices.iter().enumerate() {
                if proposed[idx].config_mode.is_some() {
                    continue;
                }
                let previous = proposed[idx]
                    .resolve_destination()
                    .ok()
                    .and_then(|dest| existing.iter().find(|current| current.destination == dest));
                let resolved = if let Some(prev) = previous {
                    let unchanged = effective_saved_target_profile(prev) == profiles[pos];
                    if unchanged && prev.config_mode == TargetConfigMode::Custom {
                        TargetConfigMode::Custom
                    } else if baseline.as_ref().is_some_and(|base| base == &profiles[pos]) {
                        TargetConfigMode::Shared
                    } else {
                        TargetConfigMode::Custom
                    }
                } else if baseline.as_ref().is_some_and(|base| base == &profiles[pos]) {
                    TargetConfigMode::Shared
                } else {
                    TargetConfigMode::Custom
                };
                proposed[idx].config_mode = Some(resolved);
            }
        }
        Ok(())
    }

    pub(super) async fn ensure_thinking_controls_representable(
        &self,
        targets: &[CreateTarget],
    ) -> anyhow::Result<()> {
        for target in targets {
            if target.worker_id.is_some() {
                continue;
            }
            let model = target.model.as_str();
            let provider = self.get_provider(target.provider_id.trim()).await?;
            let provider_model = self
                .target_model(target.provider_id.trim(), model.trim())
                .await?
                .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_model()))?;
            ensure_thinking_map_representable(
                &provider,
                model,
                &provider_model.metadata,
                &target.thinking_level_map,
            )?;
        }
        Ok(())
    }

    pub(crate) async fn reset_thinking_mapping(
        &self,
        route_id: &str,
        target_id: &str,
        level: ThinkingLevel,
    ) -> anyhow::Result<RouteConfig> {
        self.replace_generated_thinking_rows(route_id, target_id, Some(level))
            .await
    }

    pub(crate) async fn regenerate_thinking_map(
        &self,
        route_id: &str,
        target_id: &str,
    ) -> anyhow::Result<RouteConfig> {
        self.replace_generated_thinking_rows(route_id, target_id, None)
            .await
    }

    pub(crate) async fn reset_group_thinking_mapping(
        &self,
        route_id: &str,
        input: TargetGroupThinkingResetInput,
    ) -> anyhow::Result<RouteConfig> {
        self.replace_group_generated_thinking_rows(
            route_id,
            input.enabled,
            input.priority,
            &input.model,
            input.provider_type.as_deref(),
            Some(input.level),
            input.include_custom,
        )
        .await
    }

    pub(crate) async fn regenerate_group_thinking_map(
        &self,
        route_id: &str,
        input: TargetGroupThinkingRegenerateInput,
    ) -> anyhow::Result<RouteConfig> {
        self.replace_group_generated_thinking_rows(
            route_id,
            input.enabled,
            input.priority,
            &input.model,
            input.provider_type.as_deref(),
            None,
            input.include_custom,
        )
        .await
    }

    pub(super) async fn replace_generated_thinking_rows(
        &self,
        route_id: &str,
        target_id: &str,
        only_level: Option<ThinkingLevel>,
    ) -> anyhow::Result<RouteConfig> {
        let route = self.get(route_id).await?;
        anyhow::ensure!(
            route.purpose == Some(RoutePurpose::Inference),
            "Non-inference routes do not support thinking level mappings"
        );
        let target = route
            .targets
            .iter()
            .find(|target| target.id == target_id)
            .ok_or_else(|| {
                anyhow::Error::new(
                    crate::AdminErrorKind::NotFound.plain(format!("Target not found: {target_id}")),
                )
            })?;
        let Some((target_provider_id, target_model_id)) = target.destination.as_provider() else {
            anyhow::bail!("Worker targets do not support thinking level mappings");
        };
        let model = target_model_id.as_str();
        let provider_model = self
            .gw
            .storage
            .provider_models()
            .find(target_provider_id.as_str(), model)
            .await?
            .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_model()))?;
        let provider = self.get_provider(target_provider_id.as_str()).await?;
        let mut generated = generate_thinking_level_map(&provider_model.metadata);
        hide_unwritable_generated_controls(&provider, &provider_model.metadata, &mut generated);
        let mut targets = route_targets_for_update(&route);
        let edited_index = targets
            .iter()
            .position(|candidate| {
                candidate.provider_id == target_provider_id.as_str()
                    && candidate.model == target_model_id.as_str()
            })
            .expect("target was loaded from this Route");
        for row in &mut targets[edited_index].thinking_level_map {
            if only_level.is_none_or(|level| row.level == level) {
                *row = generated
                    .iter()
                    .find(|generated_row| generated_row.level == row.level)
                    .cloned()
                    .expect("generated map contains every Thinking Level");
            }
        }
        // 单目标重置/重新生成若导致其配置偏离同组其他共享成员，自动转为独立配置，保持共享组不变量。
        if targets[edited_index].config_mode == Some(TargetConfigMode::Shared) {
            let edited_profile = effective_create_target_profile(&targets[edited_index]);
            let edited_provider_type = target_group_provider_type(&provider);
            let group_key = (
                targets[edited_index].enabled,
                targets[edited_index]
                    .priority
                    .unwrap_or(DEFAULT_TARGET_PRIORITY),
                targets[edited_index].model.trim().to_owned(),
            );
            let mut conflicts_with_shared_peer = false;
            for (idx, candidate) in targets.iter().enumerate() {
                if idx == edited_index
                    || candidate.config_mode != Some(TargetConfigMode::Shared)
                    || (
                        candidate.enabled,
                        candidate.priority.unwrap_or(DEFAULT_TARGET_PRIORITY),
                        candidate.model.trim(),
                    ) != (group_key.0, group_key.1, group_key.2.as_str())
                    || effective_create_target_profile(candidate) == edited_profile
                {
                    continue;
                }
                let candidate_provider = self.get_provider(candidate.provider_id.trim()).await?;
                if target_group_provider_type(&candidate_provider) == edited_provider_type {
                    conflicts_with_shared_peer = true;
                    break;
                }
            }
            if conflicts_with_shared_peer {
                targets[edited_index].config_mode = Some(TargetConfigMode::Custom);
            }
        }
        self.ensure_thinking_controls_representable(&targets)
            .await?;
        self.change_record(
            route_id,
            UpdateRoute {
                targets: Some(targets),
                ..UpdateRoute::default()
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn replace_group_generated_thinking_rows(
        &self,
        route_id: &str,
        enabled: bool,
        priority: i32,
        model: &str,
        provider_type: Option<&str>,
        only_level: Option<ThinkingLevel>,
        include_custom: bool,
    ) -> anyhow::Result<RouteConfig> {
        let _guard = self.gw.route_media_mutation.lock().await;
        let route = self.get(route_id).await?;
        anyhow::ensure!(
            route.purpose == Some(RoutePurpose::Inference),
            "Non-inference routes do not support thinking level mappings"
        );
        let model = normalize_model_id(model)?;
        let provider_type = provider_type
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let mut targets = route_targets_for_update(&route);

        let mut matched_indices = Vec::new();
        for (idx, target) in route.targets.iter().enumerate() {
            let Some((target_provider_id, target_model_id)) = target.destination.as_provider()
            else {
                continue;
            };
            let in_scope = target.enabled == enabled
                && target.priority == priority
                && target_model_id.as_str() == model;
            let selected = include_custom || target.config_mode == TargetConfigMode::Shared;
            if !in_scope || !selected {
                continue;
            }
            if let Some(expected_type) = provider_type {
                let target_provider = self.get_provider(target_provider_id.as_str()).await?;
                if target_group_provider_type(&target_provider) != expected_type {
                    continue;
                }
            }
            matched_indices.push(idx);
        }
        if matched_indices.is_empty() {
            return Err(AdminErrorKind::NotFound.error(
                "TARGET_GROUP_NOT_FOUND",
                "Target group not found",
                serde_json::json!({
                    "route_id": route_id,
                    "enabled": enabled,
                    "priority": priority,
                    "model": model,
                    "provider_type": provider_type,
                }),
            ));
        }

        let mut member_specs = Vec::with_capacity(matched_indices.len());
        for &idx in &matched_indices {
            let target = &route.targets[idx];
            let (target_provider_id, target_model_id) = target
                .destination
                .as_provider()
                .expect("matched_indices filtered to provider targets");
            let provider = self.get_provider(target_provider_id.as_str()).await?;
            let provider_model = self
                .gw
                .storage
                .provider_models()
                .find(target_provider_id.as_str(), target_model_id.as_str())
                .await?
                .ok_or_else(|| anyhow::Error::new(crate::AdminError::missing_model()))?;
            let mut generated = generate_thinking_level_map(&provider_model.metadata);
            hide_unwritable_generated_controls(&provider, &provider_model.metadata, &mut generated);
            member_specs.push((idx, provider, provider_model.metadata, generated));
        }

        for level in ThinkingLevel::ALL {
            if !only_level.is_none_or(|target_level| target_level == level) {
                continue;
            }
            // 选择所有受影响成员都能共同写入的生成控制；若任一成员无法写入该档位，回退为 Hidden，
            // 保证组内所有共享成员结果一致且不会在保存时触发不可表达错误。
            let chosen_control = member_specs
                .iter()
                .filter_map(|(_, _, _, generated)| {
                    generated
                        .iter()
                        .find(|row| row.level == level)
                        .map(|row| &row.control)
                })
                .find(|control| {
                    !matches!(
                        control,
                        stravia_runtime_contract::thinking::TargetThinkingControl::Hidden
                    ) && member_specs.iter().all(|(_, provider, metadata, _)| {
                        thinking_control_writable(provider, metadata, control)
                    })
                })
                .cloned()
                .unwrap_or(stravia_runtime_contract::thinking::TargetThinkingControl::Hidden);

            for (idx, _, _, generated) in &member_specs {
                let own_generated = generated
                    .iter()
                    .find(|row| row.level == level)
                    .expect("generated map contains every Thinking Level");
                let source = if own_generated.control == chosen_control {
                    ThinkingMappingSource::Generated
                } else {
                    ThinkingMappingSource::Overridden
                };
                if let Some(row) = targets[*idx]
                    .thinking_level_map
                    .iter_mut()
                    .find(|row| row.level == level)
                {
                    row.control = chosen_control.clone();
                    row.source = source;
                }
            }
        }

        self.ensure_thinking_controls_representable(&targets)
            .await?;
        self.resolve_target_config_modes(&route.targets, &mut targets)
            .await?;
        self.change_record(
            route_id,
            UpdateRoute {
                targets: Some(targets),
                ..UpdateRoute::default()
            },
        )
        .await
    }
}

pub(super) fn ensure_thinking_map_representable(
    provider: &stravia_core::db::models::Provider,
    model_id: &str,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
    map: &[stravia_core::thinking::ThinkingLevelMapping],
) -> anyhow::Result<()> {
    ensure_thinking_rows_representable(provider, model_id, metadata, map.iter())
}

/// 上游清单同步仅校验重算后的 Generated 行；已保存的 Overridden 行原样保留，
/// 不得因上游收窄 `reasoning_efforts` 而阻塞整个 Provider 的模型同步（运行期
/// 会自动跳过并 clamp，管理界面高亮提示管理员调整或重置）。
pub(super) fn ensure_generated_thinking_map_representable(
    provider: &stravia_core::db::models::Provider,
    model_id: &str,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
    map: &[stravia_core::thinking::ThinkingLevelMapping],
) -> anyhow::Result<()> {
    ensure_thinking_rows_representable(
        provider,
        model_id,
        metadata,
        map.iter()
            .filter(|row| row.source == ThinkingMappingSource::Generated),
    )
}

fn ensure_thinking_rows_representable<'a>(
    provider: &stravia_core::db::models::Provider,
    model_id: &str,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
    rows: impl IntoIterator<Item = &'a stravia_core::thinking::ThinkingLevelMapping>,
) -> anyhow::Result<()> {
    let mut levels = Vec::new();
    let mut controls = Vec::new();
    for row in rows {
        if thinking_control_writable(provider, metadata, &row.control) {
            continue;
        }
        levels.push(row.level.as_str());
        let kind = row.control.kind();
        if !controls.contains(&kind) {
            controls.push(kind);
        }
    }
    if levels.is_empty() {
        return Ok(());
    }
    Err(AdminErrorKind::Invalid.error(
        "THINKING_CONTROL_UNREPRESENTABLE",
        "Target protocol cannot write this Target Thinking Control",
        serde_json::json!({
            "provider_id": provider.id,
            "model_id": model_id,
            "level": levels[0],
            "levels": levels,
            "control": controls[0],
            "controls": controls,
            "supported_controls": writable_thinking_control_kinds(
                provider,
                metadata,
            ),
            "protocol": provider.protocol,
        }),
    ))
}

/// Generated rows never block a Route: when the catalog declares a Thinking
/// Control the Provider cannot write, the level falls back to Hidden instead of
/// guessing a wire shape. Rows the user explicitly submits stay fail-closed in
/// `ensure_thinking_controls_representable`.
pub(super) fn hide_unwritable_generated_controls(
    provider: &stravia_core::db::models::Provider,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
    map: &mut [stravia_core::thinking::ThinkingLevelMapping],
) {
    for row in map.iter_mut() {
        if row.source == ThinkingMappingSource::Generated
            && !thinking_control_writable(provider, metadata, &row.control)
        {
            row.control = stravia_runtime_contract::thinking::TargetThinkingControl::Hidden;
        }
    }
}

fn thinking_control_writable(
    provider: &stravia_core::db::models::Provider,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
    control: &stravia_runtime_contract::thinking::TargetThinkingControl,
) -> bool {
    stravia_core::thinking::control_is_writable(&provider.protocol, metadata, control)
}

fn writable_thinking_control_kinds(
    provider: &stravia_core::db::models::Provider,
    metadata: &stravia_core::provider_models::ProviderModelMetadata,
) -> Vec<&'static str> {
    use stravia_runtime_contract::thinking::TargetThinkingControl;

    let mut kinds = Vec::with_capacity(2);
    let effort_writable = match metadata.reasoning_efforts.as_deref() {
        Some(efforts) => efforts.iter().any(|value| !value.trim().is_empty()),
        None => {
            stravia_runtime_contract::protocol::ids::Protocol::from_identifier(&provider.protocol)
                .is_some_and(|protocol| {
                    protocol.represents_target_thinking_control(&TargetThinkingControl::Effort {
                        value: "high".into(),
                    })
                })
        }
    };
    if effort_writable {
        kinds.push("effort");
    }
    kinds.push("hidden");
    kinds
}
