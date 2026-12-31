use super::*;
use crate::{
    db::models::RoutePurpose,
    flight_recorder::{DecisionCheckpoint, ErrorCause, OperationSink, OperationWireEvent},
    plugin::{VendorCallContext, VendorRequest},
    provider_models::ProviderModelRecord,
};
use FingerprintInconclusiveReason as Reason;
use std::time::Duration;
use stravia_runtime_contract::{
    Deadline,
    protocol::ir::{AiItem, AiRequest, AiStreamDelta, MessageContent, Role, StreamConfig},
    thinking::ThinkingLevel,
};
use stravia_vendor_runtime::RuntimeEvent;
use stravia_vendor_sdk::{Capability, Operation, OperationOutput};
const TIMEOUT: Duration = Duration::from_secs(120);
const LIMIT: usize = 256 * 1024;

// 仅提取宿主看到的 HTTP 状态，不保留请求、响应或任何观测记录。
#[derive(Clone, Copy, Debug, PartialEq)]
enum ResponseStatus {
    Http(u16),
    WebSocket(u16),
}
#[derive(Default)]
struct HttpStatus(Mutex<Option<ResponseStatus>>);
impl HttpStatus {
    fn take(&self) -> Option<ResponseStatus> {
        self.0.lock().expect("probe status").take()
    }
}
impl OperationSink for HttpStatus {
    fn record_wire(&self, event: OperationWireEvent) {
        let status = match (
            event.transport.as_str(),
            event.message_type.as_str(),
            event.status_code,
        ) {
            ("http", "response_headers", Some(n)) => ResponseStatus::Http(n),
            ("websocket", "handshake_response", Some(n)) => ResponseStatus::WebSocket(n),
            _ => return,
        };
        *self.0.lock().expect("probe status") = Some(status);
    }
    fn record_checkpoint(&self, _: Option<String>, _: Option<String>, _: DecisionCheckpoint) {}
    fn record_error_cause(&self, _: ErrorCause) {}
}
struct CancelSample<'a>(&'a stravia_runtime_contract::CancellationToken);
impl Drop for CancelSample<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Flight {
    runtime: Arc<Runtime>,
    key: (String, String),
    active: FingerprintActiveProbe,
}
impl Drop for Flight {
    fn drop(&mut self) {
        self.runtime
            .active
            .lock()
            .expect("flight lock")
            .remove(&self.key);
    }
}
impl Runtime {
    fn reserve(self: &Arc<Self>, p: &str, m: &str) -> Result<Flight, Error> {
        let key = (p.into(), m.into());
        let mut flights = self.active.lock().expect("flight lock");
        if flights.contains_key(&key) {
            return Err(Error::InProgress);
        }
        let active = FingerprintActiveProbe {
            run_id: uuid::Uuid::new_v4().to_string(),
            started_at_unix_ms: now(),
        };
        flights.insert(key.clone(), active.clone());
        Ok(Flight {
            runtime: self.clone(),
            key,
            active,
        })
    }
}
fn request(
    model: &ProviderModelRecord,
    prompt: String,
    effort: FingerprintEffort,
    protocol: &str,
) -> AiRequest {
    let mut req = AiRequest::new(
        &model.model_id,
        vec![AiItem {
            role: Role::User,
            content: MessageContent::Text(Arc::new(prompt)),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        }],
    );
    req.stream = StreamConfig {
        enabled: true,
        include_usage: false,
    };
    let meta = &model.metadata;
    req.generation.max_tokens = Some(
        meta.effective_output()
            .filter(|v| *v > 0)
            .unwrap_or(8192)
            .min(8192)
            .min(
                meta.registered_context()
                    .filter(|v| *v > 0)
                    .unwrap_or(8192)
                    .min(8192) as u32,
            ),
    );
    let level = match effort {
        FingerprintEffort::Off => ThinkingLevel::Off,
        FingerprintEffort::Minimal => ThinkingLevel::Minimal,
        FingerprintEffort::Low => ThinkingLevel::Low,
        FingerprintEffort::Medium => ThinkingLevel::Medium,
        FingerprintEffort::High => ThinkingLevel::High,
    };
    let map = crate::thinking::generate_thinking_level_map(meta);
    if let Some((level, control)) =
        crate::thinking::resolve_runtime_thinking_level(&map, level, meta, Some(protocol))
    {
        req.reasoning.level = Some(level);
        req.reasoning.target_control = Some(control.clone());
    }
    req
}
fn event(e: RuntimeEvent, text: &mut String, finish: &mut Option<String>) -> Result<(), Reason> {
    match e {
        RuntimeEvent::Delta(
            AiStreamDelta::TextDelta(s) | AiStreamDelta::TextDeltaWithMetadata { text: s, .. },
        ) => {
            if s.len() > LIMIT - text.len() {
                return Err(Reason::Truncated);
            }
            text.push_str(&s);
        }
        RuntimeEvent::Delta(AiStreamDelta::Done { stop_reason }) => *finish = Some(stop_reason),
        RuntimeEvent::Delta(AiStreamDelta::UnexpectedEof | AiStreamDelta::StreamError { .. })
        | RuntimeEvent::Failed { .. } => return Err(Reason::StreamInterrupted),
        _ => {}
    }
    Ok(())
}
fn completed(status: Option<ResponseStatus>, finish: Option<&str>) -> Result<(), Reason> {
    if !matches!(
        status,
        Some(ResponseStatus::Http(200) | ResponseStatus::WebSocket(101))
    ) {
        return Err(Reason::UpstreamError);
    }
    match finish {
        Some("length" | "max_tokens") => Err(Reason::Truncated),
        Some("stop" | "end_turn" | "completed") => Ok(()),
        _ => Err(Reason::StreamInterrupted),
    }
}
impl Gateway {
    async fn probe_model(&self, p: &str, m: &str) -> Result<ProviderModelRecord, Error> {
        let provider = self
            .storage
            .providers()
            .get(p)
            .await?
            .ok_or(Error::ProviderNotFound)?;
        let model = self
            .storage
            .provider_models()
            .get(p, m)
            .await?
            .ok_or(Error::ModelNotFound)?;
        if !provider.is_enabled
            || provider.credential_status == "invalid"
            || !model.effective_available()
            || !model
                .metadata
                .supports_route_purpose(RoutePurpose::Inference)
        {
            return Err(Error::Ineligible);
        }
        let descriptor = self
            .vendor_plugins
            .descriptor(provider.vendor.as_deref().ok_or(Error::Ineligible)?)
            .map_err(|_| Error::Ineligible)?;
        let channel = descriptor
            .channels
            .iter()
            .find(|c| c.id == provider.channel.as_deref().unwrap_or("default"))
            .ok_or(Error::Ineligible)?;
        crate::model_turn::validate_target_capability(channel, m, Some(&model), Capability::Infer)
            .map_err(|_| Error::Ineligible)?;
        Ok(model)
    }
    async fn sample(
        &self,
        model: &ProviderModelRecord,
        prompt: String,
        effort: FingerprintEffort,
        sample: &mut FingerprintSample,
    ) -> Result<String, Reason> {
        let token = self.lifecycle.cancellation.child_token();
        // 外部取消或 panic 也按逆声明顺序取消执行、释放租约，再清理临时主体。
        let mut conversation = None;
        let mut context = VendorCallContext::new(token.clone(), Deadline::fixed_after(TIMEOUT));
        let cancel = CancelSample(&token);
        let status = Arc::new(HttpStatus::default());
        context.operation_sink = Some(status.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        context.events = Some(tx);
        let run = async {
            let prepared = self
                .prepare_vendor_execution(
                    &model.provider_id,
                    Some(&model.model_id),
                    Operation::Infer,
                    &context,
                )
                .await
                .map_err(|_| Reason::UpstreamError)?;
            let mut req = Arc::new(request(model, prompt, effort, prepared.protocol()));
            let store = self.storage.vendor_plugins();
            let principal = conversation
                .insert(store.temporary_conversation())
                .principal();
            // 每道题都是独立的根轮次。只向插件投影身份，不发布历史、观测或用量。
            let lineage = crate::generation_chain::TurnLineage::admit_for_execution(
                None,
                self.storage.prompt_admissions().as_ref(),
                store,
                &self.compaction,
                principal,
                &req,
                &token,
            )
            .await
            .map_err(|error| {
                tracing::warn!(code = error.code(), "fingerprint admission failed");
                Reason::UpstreamError
            })?;
            let turn = lineage.logical_turn().ok_or(Reason::UpstreamError)?;
            let (lineage, ()) = lineage
                .seal_before_redaction(&mut req, &self.compaction, principal, async |_| {
                    Ok::<_, stravia_runtime_contract::model_turn::ModelTurnError>(())
                })
                .await
                .map_err(|_| Reason::UpstreamError)?;
            let turn_id = stravia_runtime_contract::identifier::new_type_id(
                stravia_runtime_contract::identifier::prefix::TRN,
            );
            crate::model_turn::preparer::project_session_metadata(
                &mut context.metadata,
                principal,
                &req,
                &lineage,
                &turn_id,
                &crate::router::selector::target_key(&model.provider_id, &model.model_id),
            );
            // request 固定只含一条根用户消息，其提示身份与逻辑轮次一致，不分配历史序号。
            context
                .metadata
                .insert("user_prompt_id".into(), turn.id.to_string().into());
            context.metadata.insert(
                "user_prompt_created_at_ms".into(),
                turn.created_at_ms.into(),
            );
            context.atomic_state = lineage.atomic_conversation().cloned();
            context.model_turn_registration = lineage.model_turn_registration(turn_id.clone());
            context.model_turn_id = Some(turn_id);
            // 准备阶段可能刷新凭据，不能把辅助请求的状态当作推理响应。
            status.take();
            let execution =
                self.execute_prepared_vendor_once(prepared, VendorRequest::Infer(req), &context);
            tokio::pin!(execution);
            let mut text = String::new();
            let mut finish = None;
            let response = loop {
                tokio::select! {
                    Some(e)=rx.recv()=>event(e.event,&mut text,&mut finish)?,
                    r=&mut execution=>break r.map_err(|_|Reason::UpstreamError)?,
                }
            };
            while let Ok(e) = rx.try_recv() {
                event(e.event, &mut text, &mut finish)?;
            }
            response
                .publication
                .ensure_current()
                .map_err(|_| Reason::Cancelled)?;
            let OperationOutput::Infer(response) = response.output else {
                return Err(Reason::StreamInterrupted);
            };
            if response.is_error() {
                return Err(Reason::UpstreamError);
            }
            if response.stop_reason.as_deref() == Some("length") {
                sample.finish_reason = Some("length".into());
                return Err(Reason::Truncated);
            }
            sample.finish_reason = finish
                .or(response.stop_reason.clone())
                .filter(|s| s.len() <= 64);
            if text.is_empty() {
                text = response.output_text()
            }
            if text.len() > LIMIT {
                return Err(Reason::Truncated);
            }
            Ok(text)
        };
        let result = tokio::select! {biased;_=token.cancelled()=>Err(Reason::Cancelled),result=tokio::time::timeout(TIMEOUT,run)=>result.unwrap_or(Err(Reason::Timeout))};
        drop(cancel);
        drop(context);
        let cleanup = match conversation {
            Some(conversation) => conversation.close().await,
            None => Ok(()),
        };
        let response_status = status.take();
        sample.http_status = response_status.map(|s| match s {
            ResponseStatus::Http(n) | ResponseStatus::WebSocket(n) => n,
        });
        let text = result?;
        cleanup.map_err(|_| Reason::UpstreamError)?;
        completed(response_status, sample.finish_reason.as_deref())?;
        Ok(text)
    }
    pub async fn start_model_fingerprint_probe(
        &self,
        p: &str,
        m: &str,
    ) -> Result<FingerprintActiveProbe, Error> {
        let flight = self.fingerprints.reserve(p, m)?;
        self.probe_model(p, m).await?;
        let row = self.fingerprint_row(p, m).await?;
        let input = FingerprintProbeRequest {
            provider_id: p.into(),
            model_id: m.into(),
            target_override: row.manual_target_id.clone(),
            top_k: row.top_k as u8,
            min_confidence: row.min_confidence,
            effort: decode(row.reasoning_effort.clone())?,
            persist_latest: true,
        };
        let active = flight.active.clone();
        let gw = self.background_clone();
        self.lifecycle.spawn(async move {
            if let Err(error) = gw.run_reserved(input, flight).await {
                tracing::warn!(%error,"fingerprint probe failed");
            }
        });
        Ok(active)
    }
    pub async fn run_model_fingerprint_probe(
        &self,
        input: FingerprintProbeRequest,
    ) -> Result<FingerprintProbeOutcome, Error> {
        validate(input.top_k, input.min_confidence)?;
        let flight = self
            .fingerprints
            .reserve(&input.provider_id, &input.model_id)?;
        self.run_reserved(input, flight).await
    }
    async fn run_reserved(
        &self,
        input: FingerprintProbeRequest,
        flight: Flight,
    ) -> Result<FingerprintProbeOutcome, Error> {
        let permit = tokio::select! {_=self.lifecycle.cancellation.cancelled()=>None,v=self.fingerprints.slots.acquire()=>v.ok()};
        let model = self
            .probe_model(&input.provider_id, &input.model_id)
            .await?;
        let bank = self.fingerprints.banks.current.load_full();
        let (expected_target_id, target_match_kind) = resolve(
            bank.as_ref().map_or(&[][..], |b| &b.models),
            &input.model_id,
            input.target_override.as_deref(),
        );
        let mut result = FingerprintProbeOutcome {
            provider_id: input.provider_id.clone(),
            model_id: input.model_id.clone(),
            run_id: flight.active.run_id.clone(),
            started_at_unix_ms: flight.active.started_at_unix_ms,
            finished_at_unix_ms: 0,
            expected_target_id,
            target_match_kind,
            outcome: FingerprintRunOutcome::Inconclusive,
            inconclusive_reason: None,
            scores: vec![],
            samples: vec![
                FingerprintSample {
                    state: FingerprintSampleState::Skipped,
                    finish_reason: None,
                    http_status: None,
                    valid: false
                };
                3
            ],
            bank_version: bank.as_ref().map(|b| b.detector.version().into()),
            bank_sha256: bank.as_ref().map(|b| b.sha.clone()),
        };
        if permit.is_none() {
            result.inconclusive_reason = Some(Reason::Cancelled)
        } else if let Some(bank) = bank {
            if result.expected_target_id.is_none() {
                result.inconclusive_reason = Some(Reason::TargetUnmatched)
            } else {
                let mut answers = Vec::new();
                for ((prompt, n), sample) in
                    detector::challenges()?.into_iter().zip(&mut result.samples)
                {
                    match self.sample(&model, prompt, input.effort, sample).await {
                        Ok(text) => {
                            sample.state = FingerprintSampleState::Completed;
                            answers.push((text, n))
                        }
                        Err(reason) => {
                            sample.state = FingerprintSampleState::Failed;
                            result.inconclusive_reason = Some(reason);
                            break;
                        }
                    }
                }
                if result.inconclusive_reason.is_none() {
                    let mut scored = result.clone();
                    let options = input.clone();
                    match tokio::task::spawn_blocking(move || {
                        bank.detector
                            .analyze(answers, &mut scored, &options, &bank.base)?;
                        Ok::<_, anyhow::Error>(scored)
                    })
                    .await
                    {
                        Ok(Ok(v)) => result = v,
                        _ => result.inconclusive_reason = Some(Reason::Unscorable),
                    }
                }
            }
        } else {
            result.inconclusive_reason = Some(Reason::BankUnavailable)
        }
        if self.lifecycle.cancellation.is_cancelled() {
            result.outcome = FingerprintRunOutcome::Inconclusive;
            result.inconclusive_reason = Some(Reason::Cancelled);
        }
        result.finished_at_unix_ms = now();
        if input.persist_latest {
            self.persist_result(&result).await?
        }
        Ok(result)
    }
}
#[cfg(test)]
mod vendor_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_probe_limits_and_non_reasoning_defaults() {
        use crate::provider_models::*;
        let mut model = ProviderModelRecord {
            provider_id: "p".into(),
            model_id: "m".into(),
            source_kind: ProviderModelSourceKind::Manual,
            snapshot_state: SnapshotState::Unregistered,
            source_metadata: None,
            metadata_source_provider_id: None,
            presence: ProviderModelPresence::Present,
            selection_policy: ProviderModelSelectionPolicy::Auto,
            metadata: ProviderModelMetadata::bare("m"),
            revision: 1,
            created_at: String::new(),
            updated_at: String::new(),
            cost_rules: vec![],
        };
        for (output, context, limit) in [
            (None, None, 8192),
            (None, Some(0), 8192),
            (Some(4096), Some(1024), 1024),
            (Some(256), None, 256),
            (None, Some(512), 512),
        ] {
            model.metadata.limit = Some(ModelLimit { context, output });
            let req = request(
                &model,
                "test".into(),
                FingerprintEffort::High,
                "openai-compatible",
            );
            assert!(req.reasoning.level.is_none() && req.reasoning.target_control.is_none());
            assert_eq!(req.generation.max_tokens, Some(limit));
            assert!(req.stream.enabled && !req.stream.include_usage);
        }
    }
    #[test]
    fn fingerprint_handshake_ignores_preparation_status() {
        let sink = HttpStatus::default();
        let record = |transport: &str, kind: &str, code| {
            sink.record_wire(OperationWireEvent {
                model_turn_id: None,
                attempt_id: None,
                direction: "upstream_response".into(),
                transport: transport.into(),
                protocol: String::new(),
                message_type: kind.into(),
                status_code: Some(code),
                url: None,
                headers: Default::default(),
                payload_encoding: "json",
                payload: serde_json::Value::Null.into(),
            })
        };
        record("http", "response_headers", 200);
        assert_eq!(sink.take(), Some(ResponseStatus::Http(200)));
        assert!(completed(sink.take(), Some("stop")).is_err());
        record("websocket", "handshake_response", 101);
        assert_eq!(completed(sink.take(), Some("stop")), Ok(()));
        record("websocket", "handshake_response", 200);
        assert!(completed(sink.take(), Some("stop")).is_err());
    }
    #[test]
    fn incomplete_samples_never_score() {
        for n in [101, 401, 403, 408, 429, 500, 503] {
            assert_eq!(
                completed(Some(ResponseStatus::Http(n)), Some("stop")),
                Err(Reason::UpstreamError)
            );
        }
        assert!(completed(None, Some("stop")).is_err());
        assert_eq!(
            completed(Some(ResponseStatus::Http(200)), Some("length")),
            Err(Reason::Truncated)
        );
        assert!(completed(Some(ResponseStatus::Http(200)), None).is_err());
    }
    #[tokio::test]
    async fn isolated_sample_does_not_write_accounting_or_history() -> anyhow::Result<()> {
        use crate::{
            config::GatewayConfig, db::models::CreateProviderRecord, provider_models::*,
            storage::SqliteStorage,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let app=axum::Router::new().fallback(axum::routing::post(||async {
            let delta=serde_json::json!({"id":"chatcmpl-probe","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"1 2 3"},"finish_reason":null}]});
            let stop=serde_json::json!({"id":"chatcmpl-probe","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            ([("content-type","text/event-stream")],format!("data: {delta}\n\ndata: {stop}\n\ndata: [DONE]\n\n"))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let dir = tempfile::tempdir()?;
        let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
        let gw = Gateway::from_storage(
            GatewayConfig {
                data_dir: dir.path().into(),
                ..Default::default()
            },
            Arc::new(SqliteStorage::from_pool(pool.clone())),
        )
        .await?;
        let p = gw
            .storage
            .providers()
            .create(CreateProviderRecord {
                name: "probe".into(),
                vendor: Some("custom".into()),
                protocol: "openai-compatible".into(),
                base_url: format!("http://{address}/v1"),
                preset_key: None,
                channel: Some("default".into()),
                models_source: None,
                static_models: None,
                api_key: uuid::Uuid::new_v4().to_string(),
                adapter_credentials: "{}".into(),
                vendor_options: "{}".into(),
                auth_mode: "apikey".into(),
                rpm_limit: None,
                proxy_mode: "none".into(),
            })
            .await?;
        let ProviderModelMutation::Applied(model) = gw
            .storage
            .provider_models()
            .create(
                NewProviderModelRecord {
                    provider_id: p.id,
                    model_id: "m".into(),
                    source_kind: ProviderModelSourceKind::Manual,
                    snapshot_state: SnapshotState::Unregistered,
                    source_metadata: None,
                    metadata_source_provider_id: None,
                    presence: ProviderModelPresence::Present,
                    selection_policy: ProviderModelSelectionPolicy::Auto,
                    metadata: ProviderModelMetadata {
                        modalities: Some(ModelModalities::text_only()),
                        ..ProviderModelMetadata::bare("m")
                    },
                },
                None,
            )
            .await?
        else {
            anyhow::bail!("model not created")
        };
        let counts = || {
            sqlx::query_scalar::<_,i64>("SELECT (SELECT COUNT(*) FROM projects)+(SELECT COUNT(*) FROM api_keys)+(SELECT COUNT(*) FROM project_spend)+(SELECT COUNT(*) FROM api_key_spend)+(SELECT COUNT(*) FROM interaction_observations)+(SELECT COUNT(*) FROM turn_nodes)").fetch_one(&pool)
        };
        let before = counts().await?;
        let mut sample = FingerprintSample {
            state: FingerprintSampleState::Skipped,
            finish_reason: None,
            http_status: None,
            valid: false,
        };
        let output = gw
            .sample(&model, "test".into(), FingerprintEffort::Low, &mut sample)
            .await;
        server.abort();
        assert_eq!(output, Ok("1 2 3".into()), "{sample:?}");
        assert_eq!(counts().await?, before);
        gw.shutdown().await;
        Ok(())
    }
    #[test]
    fn single_flight_releases_on_drop() {
        let r = Arc::new(Runtime::new(PathBuf::new()));
        let guard = r.reserve("p", "m").unwrap();
        assert!(matches!(r.reserve("p", "m"), Err(Error::InProgress)));
        drop(guard);
        assert!(r.reserve("p", "m").is_ok());
    }
}
