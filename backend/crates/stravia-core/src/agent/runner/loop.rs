use super::context::ParentAgentContext;
use super::tools::{ToolExecutionRequest, send_event};
use super::*;

impl AgentRunner {
    pub fn new(
        definitions: AgentDefinitionRegistry,
        model: Arc<dyn ModelTurnExecutor>,
        tools: Vec<Arc<dyn AgentTool>>,
        turns: Arc<dyn TurnChainStore>,
    ) -> Result<Self, AgentRunError> {
        Ok(Self {
            definitions,
            model,
            tools: AgentToolRegistry::new(tools)
                .map_err(|error| AgentRunError::new(error.code, error.message))?,
            run_limits: Arc::new(Mutex::new(HashMap::new())),
            run_lifecycles: Arc::from([]),
            tool_authorizer: None,
            definition_config_resolver: None,
            turns,
            atomic_state_store: None,
            prompt_admissions: None,
            artifacts: None,
            output_validators: Arc::new(HashMap::new()),
            capability_model_authorizations: Arc::new(HashMap::new()),
            hooks: None,
        })
    }

    pub(crate) fn with_atomic_state_store(
        mut self,
        store: crate::plugin::PluginStore,
        admissions: Arc<dyn crate::storage::PromptAdmissionStore>,
    ) -> Self {
        self.atomic_state_store = Some(store);
        self.prompt_admissions = Some(admissions);
        self
    }

    pub(crate) fn with_hook_runtime(mut self, hooks: HookRuntime) -> Self {
        self.hooks = Some(hooks);
        self
    }
    pub fn with_artifact_store(mut self, artifacts: Option<Arc<dyn ArtifactStore>>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub(crate) fn with_tool_authorizer(mut self, authorizer: Arc<dyn AgentToolAuthorizer>) -> Self {
        self.tool_authorizer = Some(authorizer);
        self
    }

    pub(crate) fn with_definition_config_resolver(
        mut self,
        resolver: Arc<dyn AgentDefinitionConfigResolver>,
    ) -> Self {
        self.definition_config_resolver = Some(resolver);
        self
    }

    pub(crate) fn with_run_lifecycles(
        mut self,
        run_lifecycles: Vec<Arc<dyn AgentRunLifecycle>>,
    ) -> Self {
        self.run_lifecycles = run_lifecycles.into();
        self
    }

    pub fn with_output_validator(
        mut self,
        definition_id: AgentDefinitionId,
        revision: u32,
        validator: Arc<dyn AgentOutputValidator>,
    ) -> Self {
        Arc::make_mut(&mut self.output_validators).insert((definition_id, revision), validator);
        self
    }
    pub(crate) fn with_capability_model_authorization(
        mut self,
        definition_id: AgentDefinitionId,
        revision: u32,
        authorization: CapabilityModelAuthorization,
    ) -> Self {
        Arc::make_mut(&mut self.capability_model_authorizations)
            .insert((definition_id, revision), authorization);
        self
    }

    pub(crate) async fn definition_model(&self, id: &AgentDefinitionId) -> Option<String> {
        self.definitions
            .get_current(id)
            .await
            .ok()
            .filter(|record| record.config.enabled)
            .and_then(|record| record.config.model_id)
    }

    pub(crate) async fn definition_model_for_principal(
        &self,
        principal: &Principal,
        id: &AgentDefinitionId,
    ) -> Option<String> {
        if let Some(resolver) = &self.definition_config_resolver
            && let Ok(Some(config)) = resolver.resolve(principal, id).await
        {
            return config.enabled.then_some(config.model_id).flatten();
        }
        self.definition_model(id).await
    }

    pub(crate) async fn definition_model_with_thinking_level(
        &self,
        id: &AgentDefinitionId,
    ) -> Option<(String, stravia_runtime_contract::thinking::ThinkingLevel)> {
        self.definitions
            .get_current(id)
            .await
            .ok()
            .filter(|record| record.config.enabled)
            .and_then(|record| record.config.model_id.zip(record.config.thinking_level))
    }

    pub(crate) async fn definition_model_with_thinking_level_for_principal(
        &self,
        principal: &Principal,
        id: &AgentDefinitionId,
    ) -> Option<(String, stravia_runtime_contract::thinking::ThinkingLevel)> {
        if let Some(resolver) = &self.definition_config_resolver
            && let Ok(Some(config)) = resolver.resolve(principal, id).await
        {
            return config
                .enabled
                .then(|| config.model_id.zip(config.thinking_level))
                .flatten();
        }
        self.definition_model_with_thinking_level(id).await
    }

    pub(crate) fn validate_definition_tools(
        &self,
        definition: &stravia_runtime_contract::agent::AgentDefinitionSpec,
    ) -> Result<(), AgentRunError> {
        self.tools
            .model_specs(&definition.tools)
            .map(|_| ())
            .map_err(|error| AgentRunError::new(error.code, error.message))
    }

    pub fn run(&self, input: AgentInput) -> AgentEventStream {
        let runner = self.clone();
        let observation = crate::interaction_observation::scope::current();
        let root_request = crate::rpm::current_root_request();
        let (events, receiver) = mpsc::channel(32);
        use tracing::Instrument as _;
        let parent = tracing::Span::current();
        let driver = stream::once(
            crate::rpm::scope_root_request(
                root_request,
                crate::interaction_observation::scope::scope(observation.clone(), async move {
                    let terminal = match runner.execute(input, &events, observation).await {
                        Ok(result) if result.completion == AgentCompletion::Completed => {
                            AgentEvent::Completed(result)
                        }
                        Ok(result) => AgentEvent::Partial(result),
                        Err(error) => AgentEvent::Failed { error },
                    };
                    let _ = events.send(terminal).await;
                    None::<AgentEvent>
                }),
            )
            .instrument(parent),
        )
        .filter_map(futures::future::ready);
        Box::pin(stream::select(ReceiverStream::new(receiver), driver))
    }

    #[tracing::instrument(target = "stravia::perf", name = "agent.run", skip_all, fields(status))]
    async fn execute(
        &self,
        input: AgentInput,
        events: &mpsc::Sender<AgentEvent>,
        observation: Option<crate::interaction_observation::RunObserver>,
    ) -> Result<AgentResult, AgentRunError> {
        let cancellation = input.cancellation.clone();
        let history_epoch = match &self.prompt_admissions {
            Some(store) => Some(store.history_epoch().await.map_err(|error| {
                AgentRunError::new("atomic_state_unavailable", error.to_string())
            })?),
            None => None,
        };
        let ParentAgentContext {
            mut transcript,
            processed_input_items,
            snapshot: parent_snapshot,
            root_turn_id,
            state_checkpoint_id: parent_checkpoint_id,
            context_window_id: parent_window_id,
            context_window_index: parent_window_index,
            user_prompt_index: parent_prompt_index,
            user_turn_index: parent_user_turn_index,
            client_conversation_id: parent_conversation_id,
            client_conversation_created_at_ms: parent_conversation_created_at_ms,
        } = tokio::select! {
            _ = events.closed() => {
                cancellation.cancel();
                return Err(AgentRunError::new(
                    "cancelled",
                    "Agent Run consumer disconnected",
                ));
            }
            _ = cancellation.cancelled() => {
                return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
            }
            result = self.load_parent_context(
                &input.principal,
                input.parent_turn_id.as_ref(),
            ) => result?,
        };
        let user_prompt_index = parent_prompt_index.checked_add(1).ok_or_else(|| {
            AgentRunError::new("parent_turn_invalid", "Agent prompt index overflow")
        })?;
        let (context_window_id, context_window_index) = if root_turn_id.is_none() {
            let window = crate::generation_chain::VirtualWindow::root();
            (Some(window.id), Some(window.index))
        } else {
            (parent_window_id, parent_window_index)
        };
        let mut user_turn_index = if root_turn_id.is_none() {
            Some(1)
        } else {
            advance_user_turn(parent_user_turn_index)?
        };
        let (record, model_id, thinking_level) = if let Some(snapshot) = parent_snapshot {
            if snapshot.definition_id != input.definition_id {
                return Err(AgentRunError::new(
                    "parent_turn_definition_mismatch",
                    "Parent Turn belongs to a different Agent Definition",
                ));
            }
            let effective_enabled = match &self.definition_config_resolver {
                Some(resolver) => match resolver
                    .resolve(&input.principal, &snapshot.definition_id)
                    .await?
                {
                    Some(config) => config.enabled,
                    None => self
                        .definitions
                        .get_current(&snapshot.definition_id)
                        .await
                        .map(|current| current.config.enabled)
                        .unwrap_or(true),
                },
                None => self
                    .definitions
                    .get_current(&snapshot.definition_id)
                    .await
                    .map(|current| current.config.enabled)
                    .unwrap_or(true),
            };
            if !effective_enabled {
                return Err(AgentRunError::new(
                    "definition_disabled",
                    "Agent Definition is disabled",
                ));
            }
            let spec = self
                .definitions
                .load_revision(&snapshot.definition_id, snapshot.definition_revision)
                .await
                .map_err(|error| {
                    AgentRunError::new("definition_revision_unavailable", error.to_string())
                })?;
            (
                stravia_runtime_contract::agent::AgentDefinitionRecord {
                    spec,
                    spec_hash: String::new(),
                    config: stravia_runtime_contract::agent::AgentDefinitionConfig::default(),
                },
                snapshot.model_id,
                snapshot.thinking_level,
            )
        } else {
            let mut record = self
                .definitions
                .get_current(&input.definition_id)
                .await
                .map_err(|error| AgentRunError::new("definition_unavailable", error.to_string()))?;
            if let Some(resolver) = &self.definition_config_resolver
                && let Some(resolved_config) = resolver
                    .resolve(&input.principal, &input.definition_id)
                    .await?
            {
                record.config = resolved_config;
            }
            if !record.config.enabled {
                return Err(AgentRunError::new(
                    "definition_disabled",
                    "Agent Definition is disabled",
                ));
            }
            let model_id = record.config.model_id.clone().ok_or_else(|| {
                AgentRunError::new("model_unavailable", "Agent Definition has no bound Model")
            })?;
            let thinking_level = record.config.thinking_level;
            (record, model_id, thinking_level)
        };
        let started_at = Instant::now();
        let deadline = started_at + record.spec.budgets.total_wall_time;
        let working_deadline = started_at + record.spec.budgets.working_wall_time;
        let limiter = if let Some(concurrent_runs) = record.spec.budgets.concurrent_runs {
            let mut limits = self.run_limits.lock().await;
            Some(Arc::clone(
                limits
                    .entry((record.spec.id.clone(), record.spec.revision))
                    .or_insert_with(|| Arc::new(Semaphore::new(concurrent_runs as usize))),
            ))
        } else {
            None
        };
        let _run_permit = if let Some(limiter) = limiter {
            Some(tokio::select! {
                _ = events.closed() => {
                    return Err(AgentRunError::new(
                        "cancelled",
                        "Agent Run consumer disconnected",
                    ));
                }
                _ = cancellation.cancelled() => {
                    return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    cancellation.cancel();
                    return Err(AgentRunError::new(
                        "deadline_exceeded",
                        "Agent Run deadline exceeded while waiting for capacity",
                    ));
                }
                permit = limiter.acquire_owned() => permit.map_err(|_| {
                    AgentRunError::new("runner_unavailable", "Agent Runner concurrency gate closed")
                })?,
            })
        } else {
            None
        };
        let allowed_tools = self
            .tools
            .model_specs(&record.spec.tools)
            .map_err(|error| AgentRunError::new(error.code, error.message))?;
        let tool_feedback_alias = loop {
            let alias = crate::model_turn::new_tool_feedback_alias();
            if !allowed_tools.iter().any(|tool| tool.name == alias) {
                break alias;
            }
        };
        let turn_id = AgentTurnId::agent();
        let admission_id =
            stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
        let logical_turn_uuid = uuid::Uuid::new_v4();
        let user_prompt_id = logical_turn_uuid.to_string();
        let user_prompt_created_at_ms = chrono::Utc::now().timestamp_millis();
        let (client_conversation_id, client_conversation_created_at_ms) = if root_turn_id.is_none()
        {
            (
                Some(user_prompt_id.clone()),
                Some(user_prompt_created_at_ms),
            )
        } else {
            (parent_conversation_id, parent_conversation_created_at_ms)
        };
        // Child turns append to the same prompt prefix; keep provider cache routing on the root
        // identity while independent Agent chains remain isolated.
        let generation_session_id = root_turn_id.as_ref().unwrap_or(&turn_id);
        let mut run_lineage = crate::generation_chain::AgentRunLineage::admit(
            self.prompt_admissions.as_deref(),
            self.atomic_state_store.as_ref(),
            crate::generation_chain::AgentRunLineageConfig {
                principal: &input.principal,
                admission_id,
                logical_turn_id: logical_turn_uuid,
                created_at_ms: user_prompt_created_at_ms,
                generation_root_id: generation_session_id.as_str().to_owned(),
                parent_checkpoint_id,
                history_epoch,
                virtual_window: context_window_id
                    .zip(context_window_index)
                    .map(|(id, index)| crate::generation_chain::VirtualWindow { id, index }),
                user_prompt_index,
                user_turn_index,
                user_prompt_id: user_prompt_id.clone(),
                client_conversation: client_conversation_id
                    .clone()
                    .zip(client_conversation_created_at_ms)
                    .map(
                        |(id, created_at_ms)| crate::generation_chain::ClientConversation {
                            id,
                            created_at_ms,
                        },
                    ),
            },
            &cancellation,
        )
        .await
        .map_err(|error| AgentRunError::new(error.code(), error.to_string()))?;
        let result = async {
        let mut _run_guards = Vec::with_capacity(self.run_lifecycles.len());
        for lifecycle in self.run_lifecycles.iter() {
            _run_guards.push(lifecycle.start(&input.principal, &turn_id).await?);
        }
        send_event(
            events,
            AgentEvent::RunStarted {
                turn_id: turn_id.clone(),
            },
        )
        .await?;

        let mut content = vec![ContentBlock::Text {
            text: input.prompt.clone().into(),
            cache_control: None,
        }];
        let artifact_blocks = tokio::select! {
            _ = events.closed() => {
                cancellation.cancel();
                return Err(AgentRunError::new(
                    "cancelled",
                    "Agent Run consumer disconnected",
                ));
            }
            _ = cancellation.cancelled() => {
                return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                cancellation.cancel();
                return Err(AgentRunError::new(
                    "deadline_exceeded",
                    "Agent Run deadline exceeded while loading Artifacts",
                ));
            }
            result = self.load_artifact_blocks(
                &input.principal,
                &input.artifacts,
                &record.spec.artifact_policy,
            ) => result?,
        };
        content.extend(artifact_blocks);
        let mut current_input_gap = transcript.len();
        let mut pending_input = true;
        transcript.push(AiItem {
            role: Role::User,
            content: if content.len() == 1 {
                MessageContent::Text(std::sync::Arc::new(input.prompt.clone()))
            } else {
                MessageContent::Blocks(content)
            },
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        });
        transcript = self
            .hydrate_transcript(&input.principal, &transcript)
            .await?;
        let model_instructions = model_instructions(&record.spec);
        let capability_authorization = self
            .capability_model_authorizations
            .get(&(record.spec.id.clone(), record.spec.revision))
            .copied();
        let (output, context) = match &self.definition_config_resolver {
            Some(resolver) => resolver.model_limits(&model_id, capability_authorization.is_some()).await?,
            None => (None, None),
        };
        let new_request = |items| {
            let mut request = AiRequest::new(&model_id, items);
            request.generation.max_tokens.get_or_insert_with(|| {
                stravia_runtime_contract::protocol::ir::default_max_output_tokens(output, context)
            });
            request.instructions = Some(model_instructions.clone());
            request.reasoning.level = thinking_level;
            request
        };
        let mut initial_request = new_request(transcript.clone());
        initial_request.tools = (!allowed_tools.is_empty()).then_some(allowed_tools.clone());
        crate::generation_chain::set_generation_session_id(
            &mut initial_request,
            generation_session_id.as_str(),
        );
        let hooks = self
            .hooks
            .as_ref()
            .map(|runtime| {
                runtime.begin(
                    SessionContext {
                        custom_headers: Default::default(),
                        tools_fixed: true,
                        request_id: format!("agent-request-{}", turn_id.as_str()),
                        run_id: turn_id.as_str().to_owned(),
                        interaction_id: observation.as_ref().map(|observer| observer.interaction_id()),
                        ingress: stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24,
                        transport: TransportKind::Http,
                        principal: input.principal.clone(),
                        project_id: input.principal.cli_identity().map_or(crate::db::models::DEFAULT_PROJECT_ID, |(_, project)| project).to_owned(),
                        transparent_injections: None,
                        cancellation: cancellation.clone(),
                        inherited_media_turns: Vec::new(),
                        response_id: None,
                        previous_response_id: None,
                    },
                    &initial_request,
                    ContextCompleteness::Full,
                    processed_input_items,
                )
            })
            .transpose()
            .map_err(|error| AgentRunError::new("hook_policy_error", error.to_string()))?
            .map(|run| Arc::new(tokio::sync::Mutex::new(run)));
        let mut total_usage: Option<Usage> = None;
        let mut vendor_publications = Vec::new();
        let mut model_turns = 0_u32;
        let mut tool_calls = 0_u32;
        let mut repair_attempts = 0_u32;
        let mut partial = false;
        let mut finalizing = false;

        loop {
            if events.is_closed() {
                cancellation.cancel();
                return Err(AgentRunError::new(
                    "cancelled",
                    "Agent Run consumer disconnected",
                ));
            }
            if cancellation.is_cancelled() {
                return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
            }
            if Instant::now() >= deadline {
                cancellation.cancel();
                return Err(AgentRunError::new(
                    "deadline_exceeded",
                    "Agent Run deadline exceeded",
                ));
            }
            if model_turns >= record.spec.budgets.model_turns {
                return Err(AgentRunError::new(
                    "model_turn_limit",
                    "Agent Run exhausted its Model Turn budget",
                ));
            }
            if !finalizing
                && (Instant::now() >= working_deadline
                    || model_turns.saturating_add(1) >= record.spec.budgets.model_turns)
            {
                partial = true;
                finalizing = true;
                if !pending_input {
                    current_input_gap = transcript.len();
                    pending_input = true;
                }
                append_finalization_instruction(&mut transcript);
                user_turn_index = advance_user_turn(user_turn_index)?;
            }
            model_turns += 1;
            send_event(
                events,
                AgentEvent::ModelStepStarted {
                    ordinal: model_turns,
                },
            )
            .await?;

            let mut request = new_request(std::mem::take(&mut transcript));
            crate::generation_chain::set_generation_session_id(
                &mut request,
                generation_session_id.as_str(),
            );
            request.parallel_tool_calls = Some(
                record
                    .spec
                    .budgets
                    .tool_parallelism
                    .is_none_or(|value| value > 1),
            );
            let turn_tools = if finalizing {
                Vec::new()
            } else {
                allowed_tools.clone()
            };
            request.tools = (!turn_tools.is_empty()).then_some(turn_tools);
            let fixed_model = request.model.clone();
            let mut projected_input_gap = Some(current_input_gap);
            let fixed_tools = request.tools.clone();
            let hook_response = if let Some(hooks) = &hooks {
                let mut hooks = hooks.lock().await;
                let outcome = hooks
                    .on_request_with_provenance(&mut request)
                    .await
                    .map_err(|error| AgentRunError::new("hook_policy_error", error.to_string()))?;
                outcome.project_history_gaps(std::slice::from_mut(&mut projected_input_gap));
                let control = outcome.control;
                if hooks.has_exposed_tools()
                    || request.model != fixed_model
                    || request.tools != fixed_tools
                {
                    return Err(AgentRunError::new(
                        "agent_tool_policy_violation",
                        "Hook cannot change the Model or Tool allowlist of an Agent Run",
                    ));
                }
                match control {
                    HookControl::Continue => None,
                    HookControl::Respond(response) => Some(*response),
                    HookControl::Reject(rejection) => {
                        return Err(AgentRunError::new(rejection.code, rejection.message));
                    }
                    HookControl::StreamAbort { message } => {
                        return Err(AgentRunError::new("hook_stream_aborted", message));
                    }
                }
            } else {
                None
            };
            // 持久化实际处理结果，而不是下次重新执行 Hook；Artifact 仍是
            // 受主体约束的引用，不把模型发送时展开的媒体字节写回历史。
            transcript.clone_from(&request.items);
            if let Some(gap) = projected_input_gap {
                current_input_gap = gap;
            }
            let turn_deadline = if finalizing {
                deadline
            } else {
                working_deadline
            };
            let response_result = if let Some(response) = hook_response {
                Ok(AgentModelTurnResult {
                    response,
                    publication: None,
                    tool_feedback_enabled: false,
                })
            } else {
                let mut source_request = Arc::new(request.clone());
                Arc::make_mut(&mut source_request).normalize_parameters();
                run_lineage.advance_user_turn(user_turn_index);
                let turn_lineage = run_lineage
                    .next_model_turn(&source_request, projected_input_gap.map(|_| current_input_gap));
                pending_input = false;
                use tracing::Instrument as _;
                let span = tracing::info_span!(target: "stravia::perf", "agent.model_turn.execute", status = tracing::field::Empty);
                let result = self
                    .execute_model_turn(
                        {
                            let mut turn_input =
                                TurnInput::new(input.principal.clone(), Arc::clone(&source_request))
                                    .with_execution(
                                        cancellation.clone(),
                                        stravia_runtime_contract::Deadline::fixed(turn_deadline),
                                    )
                                    .with_lineage(turn_lineage);
                            let can_handle_tool_feedback = !finalizing
                                && record
                                    .spec
                                    .budgets
                                    .tool_calls
                                    .is_none_or(|limit| tool_calls < limit)
                                && model_turns.saturating_add(1) < record.spec.budgets.model_turns;
                            if can_handle_tool_feedback {
                                turn_input = turn_input
                                    .with_tool_feedback_alias(tool_feedback_alias.clone());
                            }
                            if let Some(observer) = observation.as_ref() {
                                turn_input = turn_input.with_observer(observer.for_agent_turn());
                            }
                            turn_input.root_request = crate::rpm::current_root_request();
                            if capability_authorization.is_some() {
                                turn_input = turn_input
                                    .with_authorization(ModelTurnAuthorization::CapabilityGrant);
                            }
                            turn_input
                        },
                        events,
                        hooks.as_ref(),
                    )
                    .instrument(span.clone())
                    .await;
                span.record("status", if result.is_ok() { "completed" } else { "error" });
                result
            };
            let turn_result = match response_result {
                Err(error)
                    if !finalizing
                        && error.code == "deadline_exceeded"
                        && Instant::now() >= working_deadline =>
                {
                    partial = true;
                    finalizing = true;
                    if !pending_input {
                        current_input_gap = transcript.len();
                        pending_input = true;
                    }
                    append_finalization_instruction(&mut transcript);
                    user_turn_index = advance_user_turn(user_turn_index)?;
                    continue;
                }
                result => result?,
            };
            if let Some(publication) = turn_result.publication {
                vendor_publications.push(publication);
            }
            let mut response = turn_result.response;
            if let Some(hooks) = &hooks {
                let mut hooks = hooks.lock().await;
                let outcome = hooks
                    .on_upstream_response_outcome(&request, &mut response)
                    .await
                    .map_err(|error| AgentRunError::new("hook_policy_error", error.to_string()))?;
                response = match outcome.control {
                    HookControl::Continue => response,
                    HookControl::Respond(replacement) => *replacement,
                    HookControl::Reject(rejection) => {
                        return Err(AgentRunError::new(rejection.code, rejection.message));
                    }
                    HookControl::StreamAbort { message } => {
                        return Err(AgentRunError::new("hook_stream_aborted", message));
                    }
                };
                hooks.next_round();
            }
            let current_usage = accumulate_usage(&mut total_usage, &response.usage);
            if record
                .spec
                .budgets
                .total_tokens
                .is_some_and(|limit| current_usage.total_tokens > limit)
            {
                return Err(AgentRunError::new(
                    "token_limit",
                    "Agent Run exceeded its total Token budget",
                ));
            }
            send_event(
                events,
                AgentEvent::UsageUpdated {
                    usage: current_usage.clone(),
                },
            )
            .await?;
            let output_start = transcript.len();
            transcript.extend(response.items.iter().cloned());
            crate::model_turn::support::restore_response_history(
                &mut transcript,
                output_start,
                &format!("{turn_id}:{model_turns}"),
                crate::model_turn::support::explicit_chat_reasoning_field(&response),
            );

            let response_tool_calls = response.tool_calls().cloned().collect::<Vec<_>>();
            if !response_tool_calls.is_empty() {
                if finalizing {
                    return Err(AgentRunError::new(
                        "tool_call_during_finalization",
                        "Model requested a Tool after Tool use was disabled",
                    ));
                }
                let working_tokens_exhausted = match (
                    record.spec.budgets.total_tokens,
                    record.spec.budgets.finalization_tokens,
                ) {
                    (Some(total), Some(finalization)) => {
                        total_usage
                            .as_ref()
                            .is_some_and(|usage| usage.total_tokens >= total.saturating_sub(finalization))
                    }
                    _ => false,
                };
                let next_call_count = tool_calls.saturating_add(response_tool_calls.len() as u32);
                let tool_calls_exhausted = record
                    .spec
                    .budgets
                    .tool_calls
                    .is_some_and(|limit| next_call_count > limit);
                if Instant::now() >= working_deadline
                    || working_tokens_exhausted
                    || tool_calls_exhausted
                    || model_turns.saturating_add(1) >= record.spec.budgets.model_turns
                {
                    partial = true;
                    finalizing = true;
                    if !pending_input {
                        current_input_gap = transcript.len();
                        pending_input = true;
                    }
                    append_finalization_instruction(&mut transcript);
                    user_turn_index = advance_user_turn(user_turn_index)?;
                    continue;
                }
                let results = self
                    .execute_tools(ToolExecutionRequest {
                        hooks: hooks.clone(),
                        allowlist: &record.spec.tools,
                        principal: &input.principal,
                        definition_id: &input.definition_id,
                        model_id: &model_id,
                        turn_id: &turn_id,
                        cancellation: &cancellation,
                        deadline: working_deadline,
                        calls: response_tool_calls,
                        feedback_alias: turn_result
                            .tool_feedback_enabled
                            .then_some(tool_feedback_alias.as_str()),
                        parallelism: record.spec.budgets.tool_parallelism,
                        ordinal_offset: tool_calls,
                        events,
                    })
                    .await?;
                tool_calls = next_call_count;
                if !pending_input {
                    current_input_gap = transcript.len();
                    pending_input = true;
                }
                transcript.extend(results);
                continue;
            }

            let completion = if partial {
                AgentCompletion::Partial
            } else {
                AgentCompletion::Completed
            };
            let response_text = response.output_text();
            let output = match parse_output(&response_text, record.spec.output_schema.as_ref()) {
                Ok(output) => {
                    if let Some(validator) = self
                        .output_validators
                        .get(&(record.spec.id.clone(), record.spec.revision))
                    {
                        validator
                            .validate(
                                &AgentOutputValidationContext {
                                    principal: input.principal.clone(),
                                    turn_id: turn_id.clone(),
                                    definition_id: record.spec.id.clone(),
                                    definition_revision: record.spec.revision,
                                    completion,
                                },
                                &transcript,
                                output,
                            )
                            .await
                    } else {
                        Ok(output)
                    }
                }
                Err(error) => Err(error),
            };
            if input.cancellation.is_cancelled() {
                return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
            }
            match output {
                Ok(output) => {
                    if !response_text.is_empty() {
                        send_event(
                            events,
                            AgentEvent::PublicOutputDelta {
                                text: response_text,
                            },
                        )
                        .await?;
                    }
                    let result = AgentResult {
                        turn_id: turn_id.clone(),
                        completion,
                        output,
                        usage: total_usage.unwrap_or_default(),
                    };
                    // Validators may durably retain evidence. Once pre-commit starts,
                    // Turn commit owns completion so cancellation cannot orphan that state.
                    if input.cancellation.is_cancelled() {
                        return Err(AgentRunError::new("cancelled", "Agent Run cancelled"));
                    }
                    // 多轮结果直到 validator 的持久化准备与 Agent Turn 原子提交结束
                    // 都受原 Vendor 版本保护；这里不保留任何活动 operation lease。
                    let _vendor_guards =
                        crate::model_turn::vendor_write_fences(&vendor_publications)
                            .await
                            .map_err(|_| {
                                AgentRunError::new(
                                    "cancelled",
                                    "Vendor result can no longer be published",
                                )
                            })?;
                    if let Some(validator) = self
                        .output_validators
                        .get(&(record.spec.id.clone(), record.spec.revision))
                    {
                        validator
                            .before_commit(
                                &AgentOutputValidationContext {
                                    principal: input.principal.clone(),
                                    turn_id: turn_id.clone(),
                                    definition_id: record.spec.id.clone(),
                                    definition_revision: record.spec.revision,
                                    completion,
                                },
                                &transcript,
                                &result.output,
                            )
                            .await?;
                    }
                    let state_checkpoint_id = run_lineage
                        .checkpoint()
                        .await
                        .map_err(|error| AgentRunError::new(error.code(), error.to_string()))?;
                    self.commit_turn(TurnCommitContext {
                        input: &input,
                        record: &record,
                        model_id: &model_id,
                        thinking_level,
                        turn_id: &turn_id,
                        state_checkpoint_id,
                        context_window_id,
                        context_window_index,
                        user_prompt_id: &user_prompt_id,
                        user_prompt_created_at_ms,
                        user_turn_index,
                        client_conversation_id: client_conversation_id.as_deref(),
                        client_conversation_created_at_ms,
                        transcript: &transcript,
                        processed_input_items: output_start,
                        result: &result,
                    })
                    .await?;
                    return Ok(result);
                }
                Err(error)
                    if repair_attempts < record.spec.repair_attempts
                        && record.spec.budgets.total_tokens.is_none_or(|limit| {
                            total_usage
                                .as_ref()
                                .map_or(0, |usage| usage.total_tokens)
                                < limit
                        }) =>
                {
                    repair_attempts += 1;
                    finalizing = true;
                    let instruction = user_instruction(format!(
                        "Your answer did not satisfy the required output schema: {}. Return only corrected JSON.",
                        error.message
                    ));
                    if !pending_input {
                        current_input_gap = transcript.len();
                        pending_input = true;
                    }
                    transcript.push(instruction);
                    user_turn_index = advance_user_turn(user_turn_index)?;
                }
                Err(error) => return Err(error),
            }
        }
        }.await;
        match (result, run_lineage.lease_failure()) {
            (Err(_), Some(failure)) => Err(AgentRunError::new(
                "atomic_state_unavailable",
                failure.to_string(),
            )),
            (result, _) => result,
        }
    }

    async fn execute_model_turn(
        &self,
        input: TurnInput,
        events: &mpsc::Sender<AgentEvent>,
        hooks: Option<&Arc<tokio::sync::Mutex<InferenceRun>>>,
    ) -> Result<AgentModelTurnResult, AgentRunError> {
        let deadline = input.deadline.clone();
        let cancellation = input.cancellation.clone();
        let turn = self
            .model
            .execute(input)
            .await
            .map_err(|error| AgentRunError::new(error.code, error.message))?;
        if let Some(hooks) = hooks {
            hooks.lock().await.set_route(turn.route.clone());
        }
        let publication = turn.target.publication.clone();
        let tool_feedback_enabled = turn.tool_feedback_enabled;
        let mut stream = turn.output;
        loop {
            let event = tokio::select! {
                _ = events.closed() => {
                    return Err(AgentRunError::new(
                        "cancelled",
                        "Agent Run consumer disconnected",
                    ));
                }
                _ = cancellation.cancelled() => {
                    return Err(AgentRunError::new("cancelled", "Agent Run was cancelled"));
                }
                () = deadline.wait() => {
                    return Err(AgentRunError::new(
                        "deadline_exceeded",
                        "Agent Model Turn deadline exceeded",
                    ));
                }
                event = stream.next() => event,
            };
            let Some(event) = event else {
                break;
            };
            match event.map_err(|error| AgentRunError::new(error.code, error.message))? {
                CanonicalEvent::Delta(_) => {}
                CanonicalEvent::Compacted(_) => {
                    return Err(AgentRunError::new(
                        "unexpected_compaction_result",
                        "Agent generation received a standalone compaction result",
                    ));
                }
                CanonicalEvent::Completed(response) => {
                    let publication = match publication.as_ref() {
                        Some(publication) => {
                            let publication = publication.current().map_err(|_| {
                                AgentRunError::new(
                                    "vendor_publication_missing",
                                    "Vendor result has no publication fence",
                                )
                            })?;
                            publication.ensure_current().map_err(|_| {
                                AgentRunError::new(
                                    "cancelled",
                                    "Vendor result can no longer be published",
                                )
                            })?;
                            Some(publication)
                        }
                        None => None,
                    };
                    return Ok(AgentModelTurnResult {
                        response: *response,
                        publication,
                        tool_feedback_enabled,
                    });
                }
            }
        }
        Err(AgentRunError::new(
            "model_stream_incomplete",
            "Model Turn ended without a completion",
        ))
    }

    async fn commit_turn(&self, commit: TurnCommitContext<'_>) -> Result<(), AgentRunError> {
        self.turns
            .commit(TurnCommit {
                id: commit.turn_id.clone(),
                parent_id: commit.input.parent_turn_id.clone(),
                principal: commit.input.principal.clone(),
                kind: TurnNodeKind::Agent,
                payload_version: 1,
                atomic_checkpoint_id: commit.state_checkpoint_id.clone(),
                payload: serde_json::json!({
                    "state_checkpoint_id": commit.state_checkpoint_id,
                    "context_window_id": commit.context_window_id,
                    "context_window_index": commit.context_window_index,
                    "definition_id": commit.record.spec.id.as_str(),
                    "definition_revision": commit.record.spec.revision,
                    "model_id": commit.model_id,
                    "thinking_level": commit.thinking_level,
                    "user_prompt_id": commit.user_prompt_id,
                    "user_prompt_created_at_ms": commit.user_prompt_created_at_ms,
                    "user_turn_index": commit.user_turn_index,
                    "client_conversation_id": commit.client_conversation_id,
                    "client_conversation_created_at_ms": commit.client_conversation_created_at_ms,
                    "transcript": commit.transcript,
                    "processed_input_items": commit.processed_input_items,
                    "completion": commit.result.completion,
                    "output": commit.result.output,
                    "usage": commit.result.usage,
                }),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .map_err(|error| {
                let code = if matches!(
                    error,
                    stravia_runtime_contract::turn_chain::TurnCommitError::AtomicStateUnavailable
                ) {
                    "atomic_state_unavailable"
                } else {
                    "turn_commit_failed"
                };
                AgentRunError::new(code, error.to_string())
            })?;
        Ok(())
    }
}

struct AgentModelTurnResult {
    response: AiResponse,
    publication: Option<crate::plugin::VendorPublicationFence>,
    tool_feedback_enabled: bool,
}

struct TurnCommitContext<'a> {
    input: &'a AgentInput,
    record: &'a stravia_runtime_contract::agent::AgentDefinitionRecord,
    model_id: &'a str,
    thinking_level: Option<stravia_runtime_contract::thinking::ThinkingLevel>,
    turn_id: &'a AgentTurnId,
    state_checkpoint_id: Option<String>,
    context_window_id: Option<uuid::Uuid>,
    context_window_index: Option<u64>,
    user_prompt_id: &'a str,
    user_prompt_created_at_ms: i64,
    user_turn_index: Option<u64>,
    client_conversation_id: Option<&'a str>,
    client_conversation_created_at_ms: Option<i64>,
    transcript: &'a [AiItem],
    processed_input_items: usize,
    result: &'a AgentResult,
}

pub(super) fn model_instructions(spec: &AgentDefinitionSpec) -> String {
    let Some(schema) = spec.output_schema.as_ref() else {
        return spec.instructions.clone();
    };
    format!(
        "{}\n\nReturn only JSON matching this output schema:\n{schema}",
        spec.instructions
    )
}

fn advance_user_turn(index: Option<u64>) -> Result<Option<u64>, AgentRunError> {
    index
        .map(|index| {
            index.checked_add(1).ok_or_else(|| {
                AgentRunError::new("parent_turn_invalid", "Agent user turn index overflow")
            })
        })
        .transpose()
}

fn append_finalization_instruction(transcript: &mut Vec<AiItem>) {
    let instruction = user_instruction(
        "The working budget is exhausted. Return the best possible final answer now without calling tools.",
    );
    transcript.push(instruction);
}

fn user_instruction(text: impl Into<String>) -> AiItem {
    AiItem {
        role: Role::User,
        content: MessageContent::Text(std::sync::Arc::new(text.into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

fn accumulate_usage<'a>(total: &'a mut Option<Usage>, turn: &Usage) -> &'a Usage {
    match total {
        Some(existing) => {
            crate::run_usage::add_usage(existing, turn);
            existing
        }
        None => total.insert(turn.clone()),
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn accumulate_usage_preserves_certainty_and_reasoning_tokens() {
        let mut total = None;
        let first = Usage {
            prompt_tokens: 100,
            completion_tokens: 40,
            total_tokens: 140,
            required_components_known: true,
            cache_read_tokens: Some(20),
            reasoning_tokens: Some(15),
            ..Usage::default()
        };
        let second = Usage {
            prompt_tokens: 60,
            completion_tokens: 25,
            total_tokens: 85,
            required_components_known: true,
            cache_read_tokens: Some(10),
            reasoning_tokens: Some(5),
            ..Usage::default()
        };
        accumulate_usage(&mut total, &first);
        let merged = accumulate_usage(&mut total, &second);
        assert!(merged.required_components_known);
        assert_eq!(merged.prompt_tokens, 160);
        assert_eq!(merged.completion_tokens, 65);
        assert_eq!(merged.total_tokens, 225);
        assert_eq!(merged.cache_read_tokens, Some(30));
        assert_eq!(merged.reasoning_tokens, Some(20));

        let unknown = Usage::default();
        let after_unknown = accumulate_usage(&mut total, &unknown);
        assert!(!after_unknown.required_components_known);
        assert_eq!(after_unknown.reasoning_tokens, None);
    }
}
