//! 计费生命周期在 RunObserver 的同步入口推进，先于可丢弃的展示事件。
use super::{RequestMetadata, RunEvent, RunStart};
use crate::pg18::billing::{AttemptUsage, Backend, Settlement};
use crate::types::RoutePurpose;
use std::collections::HashMap;

#[derive(Clone)]
struct Turn {
    route_id: String,
    model_display_name: Option<String>,
    purpose: Option<RoutePurpose>,
}

struct Attempt {
    turn: Turn,
    started_at: i64,
    backend: Backend,
    backend_name: Option<String>,
    upstream_model: String,
    interaction_id: Option<String>,
}

pub(super) struct Attribution {
    run_id: String,
    api_key_id: Option<String>,
    cli_user_id: Option<String>,
    owner_user_id: Option<String>,
    project_id: Option<String>,
    default_turn: Turn,
    turns: HashMap<String, Turn>,
    attempts: HashMap<String, Attempt>,
}

impl Attribution {
    pub fn new(start: &RunStart, metadata: &RequestMetadata) -> Self {
        let nonempty = |id: &Option<String>| id.clone().filter(|s| !s.trim().is_empty());
        let cli_user_id = nonempty(&metadata.cli_user_id);
        Self {
            run_id: start.id.clone(),
            api_key_id: nonempty(&start.api_key_id),
            owner_user_id: cli_user_id
                .clone()
                .or_else(|| nonempty(&metadata.api_key_owner_user_id)),
            cli_user_id,
            project_id: nonempty(&metadata.project_id),
            default_turn: Turn {
                route_id: start.route_id.clone(),
                model_display_name: start.model_display_name.clone(),
                purpose: None,
            },
            turns: HashMap::new(),
            attempts: HashMap::new(),
        }
    }

    pub fn capture(
        &mut self,
        event: &RunEvent,
        at: i64,
        interaction_id: &Option<String>,
    ) -> Option<Settlement> {
        match event {
            RunEvent::ModelTurnStarted {
                model_turn_id,
                route_id,
                model_display_name,
                route_purpose,
                ..
            } => {
                self.turns.insert(
                    model_turn_id.clone(),
                    Turn {
                        route_id: route_id.clone(),
                        model_display_name: model_display_name.clone(),
                        purpose: *route_purpose,
                    },
                );
            }
            RunEvent::ModelTurnFinished { model_turn_id, .. } => {
                self.turns.remove(model_turn_id);
            }
            RunEvent::TargetAttemptStarted {
                model_turn_id,
                attempt_id,
                provider_id,
                provider_name,
                worker_id,
                worker_name,
                upstream_model,
                route_purpose,
                ..
            } => {
                let (backend, backend_name) = match provider_id {
                    Some(id) => (
                        Backend::Provider {
                            provider_id: id.clone(),
                        },
                        provider_name.clone(),
                    ),
                    None => (
                        Backend::Worker {
                            worker_id: worker_id
                                .clone()
                                .expect("worker attempt requires worker id"),
                        },
                        worker_name.clone(),
                    ),
                };
                let mut turn = self
                    .turns
                    .get(model_turn_id)
                    .unwrap_or(&self.default_turn)
                    .clone();
                turn.purpose = route_purpose.or(turn.purpose);
                self.attempts.entry(attempt_id.clone()).or_insert(Attempt {
                    turn,
                    started_at: at,
                    backend,
                    backend_name,
                    upstream_model: upstream_model.clone(),
                    interaction_id: interaction_id.clone(),
                });
            }
            RunEvent::TargetAttemptFinished {
                attempt_id,
                status,
                error,
                duration_ms,
                first_token_ms,
                usage,
                amounts,
                ..
            } => {
                let attempt = self.attempts.remove(attempt_id)?;
                let amounts = amounts.clone()?;
                let u = usage.clone().unwrap_or_default();
                // 分组由异步 Writer 决定。若尚未分组或准入被丢弃，以稳定 run_id 作关联标识，不等待 Writer。
                let interaction_id = attempt
                    .interaction_id
                    .or_else(|| interaction_id.clone())
                    .unwrap_or_else(|| self.run_id.clone());
                return Some(Settlement {
                    usage: AttemptUsage {
                        charged_at: chrono::DateTime::from_timestamp_millis(attempt.started_at)
                            .expect("wall clock in range"),
                        attempt_id: attempt_id.clone(),
                        interaction_id,
                        run_id: self.run_id.clone(),
                        api_key_id: self.api_key_id.clone(),
                        project_id: self.project_id.clone(),
                        owner_user_id: self.owner_user_id.clone(),
                        backend: attempt.backend,
                        route_id: attempt.turn.route_id,
                        upstream_model: attempt.upstream_model,
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        cache_read_tokens: u.cache_read_tokens,
                        cache_write_tokens: u.cache_write_tokens,
                        amounts,
                    },
                    observation: serde_json::json!({"status":status,"error_source":error.as_ref().and_then(|e|e.source.as_deref()),"model_display_name":attempt.turn.model_display_name,"backend_name":attempt.backend_name,"cli_user_id":self.cli_user_id,"reasoning_tokens":u.reasoning_tokens,"duration_ms":duration_ms,"first_token_ms":first_token_ms,"route_purpose":attempt.turn.purpose.map(RoutePurpose::as_str),"image_count":u.image_count,"input_characters":u.input_characters,"audio_duration_ms":u.audio_duration_ms}),
                });
            }
            _ => {}
        }
        None
    }
}
