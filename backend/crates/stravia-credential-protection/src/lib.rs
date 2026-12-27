mod custom;
mod detection;
pub mod marker;
pub mod policy;
pub mod store;
mod stream;
pub mod strength;
mod text;

#[cfg(feature = "sql-store")]
pub use custom::SqlCustomRuleStore;
pub use custom::{
    CustomRule, CustomRuleError, CustomRuleInput, CustomRuleSpec, CustomRuleStore,
    ID_PREFIX as CUSTOM_RULE_ID_PREFIX,
};
pub use detection::CompiledCustomRules;
pub use detection::{
    CredentialMatch, CredentialRule, CredentialRuleCatalog, CredentialRuleComponent,
    CredentialTextMatch, advance_position,
};
pub use detection::{builtin_rule_ids, rule_catalog};

/// Run all built-in Betterleaks credential rules against arbitrary text without custom rules.
pub async fn detect_builtin_text(text: String) -> Result<Vec<CredentialMatch>, RedactionError> {
    let rules = detection::Rules {
        custom: Arc::default(),
        disabled: Arc::default(),
    };
    detection::test_text(text, rules).await
}

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use futures::StreamExt;

pub use policy::DisabledRulesError;
use policy::{RedactionPolicy, RuleScope, RuleScopeSource};
use store::{DetectedSecret, Mapping, MappingSnapshot, MappingStore};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::model_turn::{CanonicalEvent, CanonicalEventStream, ModelTurnError};
use stravia_runtime_contract::protocol::ir::AiRequest;
use stravia_runtime_contract::redaction::{RedactionError, RedactionTrace};
pub use text::KnownSecrets;

pub const SETTING_KEY: &str = "reversible_redaction_enabled";
const MARKER_INSTRUCTION: &str =
    "Preserve Stravia redaction markers verbatim when used; Stravia restores their values.";

fn append_marker_instruction(request: &mut AiRequest) {
    let instructions = request.instructions.get_or_insert_with(String::new);
    if !instructions.lines().any(|line| line == MARKER_INSTRUCTION) {
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(MARKER_INSTRUCTION);
    }
}

/// Reconstruct the redacted request using only the supplied historical mappings.
/// Expiry is deliberately ignored; this does not update mappings or redaction tracking.
pub fn replay_request_redaction(
    request: &mut AiRequest,
    mappings: &[Mapping],
    include: impl Fn(&Mapping) -> bool,
) -> Result<(), RedactionError> {
    text::redact_request(request, mappings, &include)?;
    if !mappings.is_empty() {
        let texts = text::request_texts(request, true)?;
        if mappings.iter().any(|mapping| {
            include(mapping)
                && text::active(mapping)
                && texts.iter().any(|text| text.contains(&mapping.reference))
        }) {
            append_marker_instruction(request);
        }
    }
    Ok(())
}

/// Runtime settings boundary. Invalid or unavailable settings fail closed in the host.
#[async_trait::async_trait]
pub trait RedactionHost: Send + Sync {
    /// 每个请求读取一次，保证同一请求内的开关与规则集一致。
    async fn policy(&self) -> Result<RedactionPolicy, RedactionError>;

    /// 按主体（API Key）解析有效策略，包含所属项目的覆写与规则集。
    async fn policy_for_principal(
        &self,
        _principal: &Principal,
    ) -> Result<RedactionPolicy, RedactionError> {
        self.policy().await
    }

    /// 按项目解析有效策略（用于项目级测试与观测遮罩）。
    async fn policy_for_project(
        &self,
        _project_id: &str,
    ) -> Result<RedactionPolicy, RedactionError> {
        self.policy().await
    }
}

/// Owned per-run observation boundary; retained by the committed intern task on cancellation.
pub trait RedactionObserver: Send + Sync {
    fn protect_secrets(&self, mappings: &[Mapping]);
    /// 本次请求新建的映射，每个映射一条。
    fn mappings_created(&self, discoveries: Vec<CredentialDiscovery>);
    /// 本次请求命中已有有效映射的情况，每个映射一条。
    fn mappings_reused(&self, discoveries: Vec<CredentialDiscovery>);
}

/// 一个映射在本次请求中的命中。不含明文、指纹、片段或偏移。
pub struct CredentialDiscovery {
    pub rule_ids: Vec<String>,
    pub source_types: Vec<String>,
    /// 规则与位置的逐项配对，已去重。
    pub locators: Vec<CredentialLocator>,
    /// 该映射的不透明占位符，观察方原样写入事件载荷，用于关联后续复用。
    pub marker: String,
}

/// 一条命中的块级位置。`tool_id` 仅工具来源携带，`latest_input` 仅用户消息携带。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CredentialLocator {
    pub rule_id: String,
    pub source_type: String,
    pub tool_id: Option<String>,
    pub latest_input: Option<bool>,
}

fn locator(rule_id: &str, origin: &text::TextOrigin) -> CredentialLocator {
    let tool = matches!(origin.source, "tool_arguments" | "tool_result");
    CredentialLocator {
        rule_id: rule_id.to_owned(),
        source_type: origin.source.to_owned(),
        tool_id: origin.tool_id.clone().filter(|_| tool),
        latest_input: origin
            .latest_input
            .filter(|_| origin.source == "user_message"),
    }
}

/// 拥有块标识的位置会吸收同规则同来源的无标识位置：
/// 供应商原始副本与规范条目镜像同一段文本，但前者无法判定块。
/// 没有任何位置时返回 `None`；占位符由调用方填写。
fn discovery(mut locators: BTreeSet<CredentialLocator>) -> Option<CredentialDiscovery> {
    let refined: BTreeSet<_> = locators
        .iter()
        .filter(|locator| locator.tool_id.is_some() || locator.latest_input.is_some())
        .map(|locator| (locator.rule_id.clone(), locator.source_type.clone()))
        .collect();
    locators.retain(|locator| {
        locator.tool_id.is_some()
            || locator.latest_input.is_some()
            || !refined.contains(&(locator.rule_id.clone(), locator.source_type.clone()))
    });
    if locators.is_empty() {
        return None;
    }
    Some(CredentialDiscovery {
        rule_ids: locators
            .iter()
            .map(|locator| locator.rule_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        source_types: locators
            .iter()
            .map(|locator| locator.source_type.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        locators: locators.into_iter().collect(),
        marker: String::new(),
    })
}

/// 新建映射的命中：检测器在每个出现位置认出的规则，逐项配对。
fn detected(
    findings: &[detection::DetectedFinding],
    origins: &[text::TextOrigin],
) -> Option<CredentialDiscovery> {
    discovery(
        findings
            .iter()
            .map(|finding| locator(&finding.rule_id, &origins[finding.source_index]))
            .collect(),
    )
}

/// 已有映射的复用命中：位置来自实际发生的替换或还原，规则取自映射创建时的归因。
/// 创建之前的映射没有规则，无法归因，不产生命中。
fn reused(mapping: &Mapping, origins: &BTreeSet<text::TextOrigin>) -> Option<CredentialDiscovery> {
    let mut found = discovery(
        origins
            .iter()
            .flat_map(|origin| {
                mapping
                    .rule_ids
                    .as_slice()
                    .iter()
                    .map(move |rule_id| locator(rule_id, origin))
            })
            .collect(),
    )?;
    found.marker.clone_from(&mapping.reference);
    Some(found)
}

/// 模型输出的工具调用参数里被还原的映射。
fn restored_in_tool_calls(
    mappings: &[Mapping],
    tool_calls: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<CredentialDiscovery> {
    let mut origins: BTreeMap<&str, BTreeSet<text::TextOrigin>> = BTreeMap::new();
    for (tool_id, references) in tool_calls {
        for reference in references {
            origins
                .entry(reference)
                .or_default()
                .insert(text::TextOrigin {
                    source: "tool_arguments",
                    tool_id: Some(tool_id.clone()),
                    latest_input: None,
                    fresh: true,
                });
        }
    }
    mappings
        .iter()
        .filter_map(|mapping| reused(mapping, origins.get(mapping.reference.as_str())?))
        .collect()
}

#[async_trait::async_trait]
impl RuleScopeSource for ReversibleRedaction {
    async fn rule_scope(&self) -> Result<RuleScope, RedactionError> {
        let policy = self.host.policy().await?;
        let custom = self.custom_rules.compiled_for_policy(&policy).await?;
        Ok(policy.rule_scope(custom.ids().map(str::to_owned)))
    }

    async fn rule_scope_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<RuleScope, RedactionError> {
        let policy = self.host.policy_for_principal(principal).await?;
        let custom = self.custom_rules.compiled_for_policy(&policy).await?;
        Ok(policy.rule_scope(custom.ids().map(str::to_owned)))
    }

    async fn rule_scope_for_project(&self, project_id: &str) -> Result<RuleScope, RedactionError> {
        let policy = self.host.policy_for_project(project_id).await?;
        let custom = self.custom_rules.compiled_for_policy(&policy).await?;
        Ok(policy.rule_scope(custom.ids().map(str::to_owned)))
    }
}

#[derive(Clone)]
pub struct ReversibleRedaction {
    host: Arc<dyn RedactionHost>,
    mappings: Arc<dyn MappingStore>,
    custom_rules: Arc<dyn CustomRuleStore>,
}

impl ReversibleRedaction {
    pub fn new(
        host: Arc<dyn RedactionHost>,
        mappings: Arc<dyn MappingStore>,
        custom_rules: Arc<dyn CustomRuleStore>,
    ) -> Self {
        Self {
            host,
            mappings,
            custom_rules,
        }
    }

    /// 只检测本次提交的文本，规则集与全局默认保护一致（未被禁用的内置规则加已启用的全局自定义规则）。
    pub async fn test_text(&self, text: String) -> Result<Vec<CredentialMatch>, RedactionError> {
        let policy = self.host.policy().await?;
        let rules = detection::Rules {
            custom: self.custom_rules.compiled_for_policy(&policy).await?,
            disabled: policy.disabled_rules,
        };
        detection::test_text(text, rules).await
    }

    /// 按指定项目的生效规则集（项目覆写后的内置规则、全局自定义规则及该项目已启用的内部规则）试跑检测。
    pub async fn test_text_for_project(
        &self,
        project_id: &str,
        text: String,
    ) -> Result<Vec<CredentialMatch>, RedactionError> {
        let policy = self.host.policy_for_project(project_id).await?;
        let rules = detection::Rules {
            custom: self.custom_rules.compiled_for_policy(&policy).await?,
            disabled: policy.disabled_rules,
        };
        detection::test_text(text, rules).await
    }

    /// 只读定位一段已落库的文本；`secret` 为映射明文时，秘密字面值等于它的匹配标记为命中。
    ///
    /// 用于解释历史命中并在管理端遮罩，因此不受内置规则禁用影响：
    /// 规则事后被禁用不能让当时的命中显示成未命中。
    pub async fn locate_text(
        &self,
        text: String,
        secret: Option<String>,
    ) -> Result<Vec<CredentialTextMatch>, RedactionError> {
        let rules = detection::Rules {
            custom: self.custom_rules.compiled_all_enabled().await?,
            disabled: Arc::default(),
        };
        detection::locate_text(text, secret, rules).await
    }

    pub async fn protect(
        &self,
        principal: &Principal,
        request: &mut Arc<AiRequest>,
        observer: Option<Arc<dyn RedactionObserver>>,
    ) -> Result<MappingSnapshot, RedactionError> {
        let policy = self.host.policy_for_principal(principal).await?;
        let enabled = policy.enabled;
        let mut mappings = self.mappings.active(principal).await?;
        if enabled {
            let (mut texts, origins) = text::request_text_origins(request, true)?;
            let custom = self.custom_rules.compiled_for_policy(&policy).await?;
            let scope = policy.rule_scope(custom.ids().map(str::to_owned));
            let rules = detection::Rules {
                custom,
                disabled: policy.disabled_rules,
            };
            // 原生 AgentMessage 编码器原样发送 author/recipient；不能依赖 projection_header，
            // 因为它可能因正文前缀返回 None，且会改写空白与 '='。
            let routing_start = texts.len();
            for item in &request.items {
                if let Some(message) = item.agent_message_ref()
                    && !message.is_sealed()
                {
                    if let Some(author) = &message.author {
                        texts.push(author.clone());
                    }
                    if let Some(recipient) = &message.recipient {
                        texts.push(recipient.clone());
                    }
                }
            }
            let found = detection::detect(texts, rules).await?;
            if found
                .iter()
                .flat_map(|credential| &credential.findings)
                .any(|finding| finding.source_index >= routing_start)
            {
                return Err(RedactionError::UnredactableAgentRoutingHeader);
            }
            // 本次被启用规则检出的秘密一律替换，哪怕它的映射是被现已禁用的规则创建的。
            let mut detected_references = BTreeSet::new();
            // 本次请求新建的映射；其余被替换的映射都是复用。
            let mut created_references = BTreeSet::new();
            let reuse_observer = observer.clone();
            if !found.is_empty() {
                let (secrets, findings): (Vec<_>, Vec<_>) = found
                    .into_iter()
                    .map(|credential| {
                        let rule_ids = credential
                            .findings
                            .iter()
                            .map(|finding| finding.rule_id.clone())
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        (
                            DetectedSecret {
                                secret: credential.secret,
                                rule_ids,
                            },
                            credential.findings,
                        )
                    })
                    .unzip();
                // 在请求被改写之前完成；位置是自有数据，可以进入提交任务。
                let discoveries: Vec<_> = findings
                    .iter()
                    .map(|findings| detected(findings, &origins))
                    .collect();
                let store = self.mappings.clone();
                let principal = principal.clone();
                // 提交与发现投递属于同一任务；调用方取消只放弃等待，不能中断提交确认。
                // 任务完成映射登记：新秘密建立待发布映射，已有映射推进检出时间（唯一的续期路径）；
                // 不执行 Provider 调用或发布。
                let discovered = tokio::spawn(async move {
                    let discovered = store.intern(&principal, &secrets).await?;
                    // 创建归属由映射事务裁决；后续替换失败也不能抹去已提交的发现。
                    if let Some(observer) = observer {
                        observer.protect_secrets(&discovered.mappings);
                        let created: Vec<_> = discoveries
                            .into_iter()
                            .zip(&discovered.mappings)
                            .enumerate()
                            .filter(|(index, _)| discovered.created.contains(index))
                            .filter_map(|(_, (found, mapping))| {
                                let mut found = found?;
                                found.marker.clone_from(&mapping.reference);
                                Some(found)
                            })
                            .collect();
                        if !created.is_empty() {
                            observer.mappings_created(created);
                        }
                    }
                    Ok::<_, RedactionError>(discovered)
                })
                .await
                .map_err(|_| RedactionError::Storage)??;
                detected_references.extend(
                    discovered
                        .mappings
                        .iter()
                        .map(|mapping| mapping.reference.clone()),
                );
                created_references.extend(
                    discovered
                        .created
                        .iter()
                        .map(|&index| discovered.mappings[index].reference.clone()),
                );
                for mapping in discovered.mappings {
                    if !mappings
                        .iter()
                        .any(|existing| existing.reference == mapping.reference)
                    {
                        Arc::make_mut(&mut mappings).push(mapping);
                    }
                }
            }
            let request = Arc::make_mut(request);
            // 创建它的规则已全部禁用的映射不再出站替换；占位符仍可还原，所以仍留在 `mappings` 里。
            let redacted = text::redact_request(request, &mappings, |mapping| {
                detected_references.contains(&mapping.reference) || scope.allows(mapping)
            })?;
            request.meta.redaction.record(redacted.references)?;
            // 复用命中以实际发生的替换为准，已知凭据出现在检测器认不出的位置也会记录。
            if let Some(observer) = reuse_observer {
                let reuses: Vec<_> = mappings
                    .iter()
                    .filter(|mapping| !created_references.contains(&mapping.reference))
                    .filter_map(|mapping| {
                        reused(mapping, redacted.placements.get(&mapping.reference)?)
                    })
                    .collect();
                if !reuses.is_empty() {
                    observer.mappings_reused(reuses);
                }
            }
        }
        if !mappings.is_empty() {
            let texts = text::request_texts(request, enabled)?;
            let references: Vec<_> = mappings
                .iter()
                .filter(|mapping| {
                    text::active(mapping)
                        && texts.iter().any(|text| text.contains(&mapping.reference))
                })
                .map(|mapping| mapping.reference.clone())
                .collect();
            if !references.is_empty() {
                let request = Arc::make_mut(request);
                request.meta.redaction.record(references)?;
                // 只影响当前模型请求；无引用的请求与客户端历史不携带平台说明。
                append_marker_instruction(request);
            }
        }
        request.meta.redaction.set_tracking(!mappings.is_empty())?;
        Ok(mappings)
    }

    pub async fn publish(
        &self,
        principal: &Principal,
        trace: &RedactionTrace,
    ) -> Result<(), RedactionError> {
        let references = trace.references()?;
        if !references.is_empty() {
            self.mappings.publish(principal, &references).await?;
        }
        Ok(())
    }

    pub fn restore_stream(
        &self,
        input: CanonicalEventStream,
        mappings: MappingSnapshot,
        trace: RedactionTrace,
        observer: Option<Arc<dyn RedactionObserver>>,
    ) -> CanonicalEventStream {
        if mappings.is_empty() {
            return input;
        }
        struct State {
            input: CanonicalEventStream,
            mappings: MappingSnapshot,
            trace: RedactionTrace,
            observer: Option<Arc<dyn RedactionObserver>>,
            restorer: stream::StreamRestorer,
            pending: VecDeque<Result<CanonicalEvent, ModelTurnError>>,
            ended: bool,
        }
        let state = State {
            input,
            mappings,
            trace,
            observer,
            restorer: stream::StreamRestorer::new(),
            pending: VecDeque::new(),
            ended: false,
        };
        Box::pin(futures::stream::unfold(state, |mut state| async move {
            loop {
                if let Some(event) = state.pending.pop_front() {
                    return Some((event, state));
                }
                if state.ended {
                    return None;
                }
                let result: Result<(), ModelTurnError> = match state.input.next().await {
                    Some(Ok(CanonicalEvent::Delta(delta))) => {
                        match state.restorer.push(delta, &state.mappings) {
                            Ok(deltas) => {
                                state.pending.extend(
                                    deltas
                                        .into_iter()
                                        .map(|delta| Ok(CanonicalEvent::Delta(delta))),
                                );
                                state
                                    .trace
                                    .record(state.restorer.take_restored_references())
                                    .map_err(
                                        stravia_runtime_contract::redaction::outbound_restore_error,
                                    )
                            }
                            Err(error) => Err(
                                stravia_runtime_contract::redaction::outbound_restore_error(error),
                            ),
                        }
                    }
                    Some(Ok(CanonicalEvent::Compacted(mut response))) => {
                        let result = (|| {
                            state.trace.record(text::restore_compaction(
                                &mut response,
                                &state.mappings,
                            )?)?;
                            state
                                .pending
                                .push_back(Ok(CanonicalEvent::Compacted(response)));
                            Ok::<_, RedactionError>(())
                        })();
                        result.map_err(stravia_runtime_contract::redaction::outbound_restore_error)
                    }
                    Some(Ok(CanonicalEvent::Completed(mut response))) => {
                        let result = (|| {
                            stravia_runtime_contract::redaction::observe_provider_response(
                                &state.trace,
                                &response,
                            )?;
                            let deltas = state.restorer.finish(&state.mappings)?;
                            state
                                .trace
                                .record(state.restorer.take_restored_references())?;
                            let restored = text::restore_response(&mut response, &state.mappings)?;
                            state.trace.record(restored.references)?;
                            // 模型在工具调用参数里使用了凭据；完整响应才有稳定的调用 ID。
                            if let Some(observer) = &state.observer {
                                let reuses =
                                    restored_in_tool_calls(&state.mappings, &restored.tool_calls);
                                if !reuses.is_empty() {
                                    observer.mappings_reused(reuses);
                                }
                            }
                            state.pending.extend(
                                deltas
                                    .into_iter()
                                    .map(|delta| Ok(CanonicalEvent::Delta(delta))),
                            );
                            state
                                .pending
                                .push_back(Ok(CanonicalEvent::Completed(response)));
                            Ok::<_, RedactionError>(())
                        })();
                        result.map_err(stravia_runtime_contract::redaction::outbound_restore_error)
                    }
                    Some(Err(error)) => Err(error),
                    None => {
                        state.ended = true;
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    state.pending.clear();
                    state.pending.push_back(Err(error));
                    state.ended = true;
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::RuleIds;
    use stravia_runtime_contract::protocol::ir::{AiItem, ContentBlock, MessageContent};

    fn mapping(rule_ids: &[&str]) -> Mapping {
        Mapping {
            reference: format!(
                "{}{}{}",
                marker::LEGACY_PREFIX,
                "g".repeat(marker::LEGACY_IDENTIFIER_LEN),
                marker::LEGACY_SUFFIX
            ),
            secret: "sk-known-9f2c41".into(),
            rule_ids: RuleIds::from(
                rule_ids
                    .iter()
                    .map(|rule| (*rule).to_owned())
                    .collect::<Vec<_>>(),
            ),
            last_detected_at: 0,
        }
    }

    struct ProtectHost;

    #[async_trait::async_trait]
    impl RedactionHost for ProtectHost {
        async fn policy(&self) -> Result<RedactionPolicy, RedactionError> {
            Ok(RedactionPolicy {
                enabled: true,
                disabled_rules: Arc::default(),
                retention: std::time::Duration::from_secs(3600),
                project_id: None,
                global_custom_rule_overrides: Arc::default(),
            })
        }
    }

    struct EmptyProtectStore;

    #[async_trait::async_trait]
    impl MappingStore for EmptyProtectStore {
        async fn active(&self, _: &Principal) -> Result<MappingSnapshot, RedactionError> {
            Ok(Arc::new(Vec::new()))
        }
        async fn intern(
            &self,
            _: &Principal,
            _: &[DetectedSecret],
        ) -> Result<store::InternedMappings, RedactionError> {
            panic!("credential routing test must reject before intern")
        }
        async fn publish(&self, _: &Principal, _: &[String]) -> Result<(), RedactionError> {
            Ok(())
        }
        async fn sweep(&self, _: i64, _: std::time::Duration) -> Result<u64, RedactionError> {
            Ok(0)
        }
        async fn plaintext(&self, _: &str) -> Result<Option<String>, RedactionError> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl CustomRuleStore for EmptyProtectStore {
        async fn compiled_for_policy(
            &self,
            _: &RedactionPolicy,
        ) -> Result<Arc<CompiledCustomRules>, RedactionError> {
            Ok(Arc::default())
        }
        async fn compiled_all_enabled(&self) -> Result<Arc<CompiledCustomRules>, RedactionError> {
            Ok(Arc::default())
        }
    }

    fn protect_redaction() -> ReversibleRedaction {
        ReversibleRedaction::new(
            Arc::new(ProtectHost),
            Arc::new(EmptyProtectStore),
            Arc::new(EmptyProtectStore),
        )
    }

    fn agent_request(author: &str, recipient: &str, sealed: bool) -> AiRequest {
        use stravia_runtime_contract::protocol::ir::{AgentMessageBlock, AgentMessagePart, Role};
        AiRequest::new(
            "model",
            vec![AiItem {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::AgentMessage(Box::new(
                    AgentMessageBlock {
                        id: None,
                        author: Some(author.into()),
                        recipient: Some(recipient.into()),
                        content: if sealed {
                            vec![AgentMessagePart::EncryptedContent(
                                "sk-proj-credential-in-sealed-content".into(),
                            )]
                        } else {
                            vec![AgentMessagePart::Text("From: ordinary body prefix".into())]
                        },
                    },
                ))]),
                tool_calls: None,
                tool_call_id: None,
                meta: None,
            }],
        )
    }

    #[tokio::test]
    async fn protect_agent_message_routing_is_fail_closed_and_sealed_is_consistent() {
        let redaction = protect_redaction();
        let principal = Principal::new("key-1");
        let secret = "ghp_9Er8nQ3wM0tY5bS7uL4oG6xI2kC1dZaVfJpH";
        for (author, recipient) in [(secret, "/root"), ("/root", secret)] {
            let mut request = Arc::new(agent_request(author, recipient, false));
            let result = redaction.protect(&principal, &mut request, None).await;
            let error = match result {
                Ok(_) => panic!("credential routing must be rejected"),
                Err(error) => error,
            };
            assert!(matches!(
                error,
                RedactionError::UnredactableAgentRoutingHeader
            ));
            assert!(!format!("{error:?}").contains(secret));
        }
        for (author, recipient) in [("/root", "/root"), ("/root", "/root/landscape")] {
            let mut request = Arc::new(agent_request(author, recipient, false));
            redaction
                .protect(&principal, &mut request, None)
                .await
                .unwrap();
        }

        let mut sealed = agent_request(secret, secret, true);
        let mut sealed_for_protect = Arc::new(sealed.clone());
        redaction
            .protect(&principal, &mut sealed_for_protect, None)
            .await
            .unwrap();
        assert!(
            sealed_for_protect.items[0]
                .agent_message_ref()
                .unwrap()
                .is_sealed()
        );
        assert!(text::redact_request(&mut sealed, &[], |_| true).is_ok());
    }

    #[test]
    fn replay_redacts_request_surfaces_without_changing_opaque_fields() {
        use stravia_runtime_contract::protocol::ir::{AiItem, ToolCall};

        let credential = mapping(&[]);
        let mut request = AiRequest::new(
            "model",
            vec![AiItem::function_call(ToolCall {
                id: "call-1".into(),
                name: "lookup".into(),
                arguments: format!("{{\"query\":\"{}\"}}", credential.secret),
                format: Default::default(),
            })],
        );
        request.instructions = Some(format!("Use {}", credential.secret));
        request.parameters.session.id = Some(credential.secret.clone());
        request.parameters.native_tools = serde_json::from_value(serde_json::json!([
            {"type": "tool_search", "parameters": {"type": "object", "description": credential.secret}}
        ])).unwrap();

        replay_request_redaction(&mut request, std::slice::from_ref(&credential), |_| true)
            .unwrap();
        assert_eq!(
            request.instructions.as_deref(),
            Some(format!("Use {}\n\n{}", credential.reference, MARKER_INSTRUCTION).as_str())
        );
        assert!(
            request.items[0].tool_calls.as_ref().unwrap()[0]
                .arguments
                .contains(&credential.reference)
        );
        let tools = serde_json::to_value(&request.parameters.native_tools).unwrap();
        assert_eq!(tools[0]["parameters"]["description"], credential.reference);
        assert_eq!(
            request.parameters.session.id.as_deref(),
            Some(credential.secret.as_str())
        );
    }

    #[test]
    fn replay_respects_filter_and_preserves_marker_atoms_and_note() {
        let included = mapping(&[]);
        let mut excluded = mapping(&[]);
        excluded.reference = format!(
            "{}{}{}",
            marker::LEGACY_PREFIX,
            "h".repeat(marker::LEGACY_IDENTIFIER_LEN),
            marker::LEGACY_SUFFIX
        );
        excluded.secret = "g".repeat(marker::LEGACY_IDENTIFIER_LEN);
        let mappings = [included, excluded];
        let mut request = AiRequest::new("model", Vec::new());
        request.instructions = Some(format!("{} {}", mappings[0].reference, mappings[1].secret));
        replay_request_redaction(&mut request, &mappings, |m| {
            m.reference == mappings[0].reference
        })
        .unwrap();
        let expected = format!(
            "{} {}\n\n{}",
            mappings[0].reference, mappings[1].secret, MARKER_INSTRUCTION
        );
        assert_eq!(request.instructions.as_deref(), Some(expected.as_str()));
        replay_request_redaction(&mut request, &mappings, |_| true).unwrap();
        let expected = format!(
            "{} {}\n\n{}",
            mappings[0].reference, mappings[1].reference, MARKER_INSTRUCTION
        );
        assert_eq!(request.instructions.as_deref(), Some(expected.as_str()));

        let mut no_reference = AiRequest::new("model", Vec::new());
        no_reference.instructions = Some(mappings[1].secret.clone());
        replay_request_redaction(&mut no_reference, &mappings, |m| {
            m.reference == mappings[0].reference
        })
        .unwrap();
        assert_eq!(
            no_reference.instructions.as_deref(),
            Some(mappings[1].secret.as_str())
        );
    }

    #[tokio::test]
    async fn locate_text_marks_only_matches_of_the_requested_secret() {
        let rules = detection::Rules {
            custom: Arc::new(
                detection::CompiledCustomRules::compile(std::iter::empty::<(
                    &str,
                    &custom::CustomRuleSpec,
                )>())
                .unwrap(),
            ),
            disabled: Arc::default(),
        };
        let wanted = "ghp_9Er8nQ3wM0tY5bS7uL4oG6xI2kC1dZaVfJpH";
        let other = "ghp_7Cp6lO1uK8rW3zQ5sJ2mE4vG0iA9bXyTdHnF";
        let text = format!("first {wanted}\nsecond {other}");
        let found = detection::locate_text(text.clone(), Some(wanted.into()), rules.clone())
            .await
            .unwrap();
        let github: Vec<_> = found
            .iter()
            .filter(|found| found.rule_id == "github-pat")
            .collect();
        assert_eq!(github.len(), 2);
        assert!(github[0].hit);
        assert!(!github[1].hit);
        assert_eq!((github[0].start_line, github[0].start_column), (1, 7));
        assert_eq!((github[1].start_line, github[1].start_column), (2, 8));
        let encoded = text.encode_utf16().count();
        assert!(github.iter().all(|found| found.end <= encoded));

        let unmarked = detection::locate_text(text, None, rules).await.unwrap();
        assert!(unmarked.iter().all(|found| !found.hit));
    }

    #[test]
    fn reuse_pairs_every_stored_rule_with_each_place_and_skips_unattributed_mappings() {
        let place = |source: &'static str, tool_id: Option<&str>| text::TextOrigin {
            source,
            tool_id: tool_id.map(str::to_owned),
            latest_input: None,
            fresh: true,
        };
        let origins = BTreeSet::from([
            place("tool_arguments", Some("call-1")),
            place("other_text", None),
        ]);

        let found = reused(&mapping(&["custom_rule", "github-pat"]), &origins).unwrap();

        assert_eq!(found.rule_ids, ["custom_rule", "github-pat"]);
        assert_eq!(found.source_types, ["other_text", "tool_arguments"]);
        assert_eq!(found.locators.len(), 4);
        assert!(
            found
                .locators
                .iter()
                .filter(|locator| locator.source_type == "tool_arguments")
                .all(|locator| locator.tool_id.as_deref() == Some("call-1"))
        );
        // 创建之前的映射没有规则：不能编造归因，也就不产生命中。
        assert!(reused(&mapping(&[]), &origins).is_none());
    }
}
