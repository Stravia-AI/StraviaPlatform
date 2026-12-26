//! Offline, real component contract for the unified DeepControl and BidiSSE flows.
//! Build the vendor artifacts with `task build:vendors:all` before running this test.

use anyhow::Context;
use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use stravia_runtime_contract::protocol::ir::{
    AiItem, AiRequest, AiStreamDelta, MessageContent, Role,
};
use stravia_runtime_contract::thinking::TargetThinkingControl;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LogLevel, OperationScope,
    RuntimeEvent, VendorRuntime,
};
use stravia_vendor_sdk::net::{self, ConnectRequest, Field, Options, Request};
use stravia_vendor_sdk::{
    AuthRequest, AuthResponse, AuthStep, ErrorKind, ModelMetadata, OperationInput, OperationOutput,
    ProviderSnapshot,
};

fn artifact() -> anyhow::Result<std::path::PathBuf> {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/vendor-plugins-all");
    let manifest: Vec<Value> = serde_json::from_slice(
        &std::fs::read(dir.join("manifest.json"))
            .context("cannot read vendor manifest; run task build:vendors:all")?,
    )?;
    let file = manifest
        .iter()
        .find(|entry| entry["vendor_id"] == "xai-grok")
        .and_then(|entry| entry["file"].as_str())
        .context("xai-grok missing from vendor manifest; run task build:vendors:all")?;
    Ok(dir.join(file))
}

fn proto_len(field: usize, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + payload.len());
    for mut value in [(field << 3) | 2, payload.len()] {
        while value >= 128 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }
    out.extend_from_slice(payload);
    out
}

fn connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[derive(Default)]
struct Reply {
    body: Mutex<Option<Vec<u8>>>,
    stream: Mutex<Option<Invocation>>,
}

struct Invocation {
    appends: Arc<Mutex<Vec<Vec<u8>>>>,
    answer: String,
}

impl Invocation {
    // The component sends InvokeModel only after reading RunReady. Return the
    // matching invocation ID rather than inventing one before that handshake.
    fn frames(self) -> Vec<u8> {
        let appends = self.appends.lock();
        let invoke = field(field(&appends[1], 4).unwrap(), 2).unwrap();
        let id = proto_len(1, field(invoke, 1).unwrap());
        let delta = |field, text: &str| {
            let part = proto_len(field, &proto_len(1, text.as_bytes()));
            let invocation = [id.as_slice(), &proto_len(2, &part)].concat();
            connect_frame(0, &proto_len(3, &invocation))
        };
        let mut frames = delta(9, "mock reasoning");
        frames.extend(delta(1, &self.answer));
        frames.extend(connect_frame(0, &proto_len(4, &id)));
        frames.extend(connect_frame(2, b"{}"));
        frames
    }
}

#[async_trait]
impl HostHttpResponse for Reply {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(200)
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(Vec::new())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self
            .body
            .lock()
            .take()
            .or_else(|| self.stream.lock().take().map(Invocation::frames)))
    }
}

#[derive(Default)]
struct GrokMock {
    private: Mutex<Option<Vec<u8>>>,
    polls: Mutex<Vec<Value>>,
    appends: Arc<Mutex<Vec<Vec<u8>>>>,
    deltas: Mutex<Vec<AiStreamDelta>>,
    answer: Mutex<String>,
}

#[async_trait]
impl HostServices for GrokMock {
    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)
    }

    fn http_start(
        &self,
        request: Request,
        _options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        assert_eq!(request.method, "POST");
        let path = request.url.strip_prefix("https://api2.cursor.sh").unwrap();
        let header = |name: &str| std::str::from_utf8(request.headers.get(name).unwrap()).unwrap();
        if path == "/auth/poll" {
            assert_eq!(header("user-agent"), "grok-shell/2.0.25 (linux; x86_64)");
        } else {
            assert_eq!(header("x-cursor-host-app-name"), "grok-build-tui");
            if path.ends_with("/AvailableModels") {
                assert_eq!(header("x-cursor-client-version"), "cli-2026.08.11");
                assert_eq!(
                    header("user-agent"),
                    "grok-pager/2.0.25 grok-shell/2.0.25 (linux; x86_64)"
                );
            } else {
                assert_eq!(header("user-agent"), "connect-es/1.6.1");
                assert_eq!(header("x-cursor-host-app-version"), "2.0.25");
                assert_eq!(header("x-cursor-client-app"), "cli");
                assert_eq!(header("x-cursor-app-domain"), "agent");
                let streaming = path.ends_with("/RunInferenceSSE");
                assert_eq!(
                    request.headers.get("x-cursor-streaming").is_some(),
                    streaming
                );
                assert_eq!(
                    header("content-type"),
                    if streaming {
                        "application/connect+proto"
                    } else {
                        "application/proto"
                    }
                );
            }
            assert_eq!(
                request.headers.get("authorization").unwrap(),
                b"Bearer mock-access"
            );
        }
        let mut reply = Reply::default();
        *reply.body.get_mut() = match path {
            "/auth/poll" => {
                let mut polls = self.polls.lock();
                polls.push(serde_json::from_slice(&request.body).unwrap());
                if polls.len() == 1 {
                    None
                } else {
                    Some(br#"{"accessToken":"mock-access","expiresIn":3600}"#.to_vec())
                }
            }
            "/aiserver.v1.AiService/AvailableModels" => {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).unwrap(),
                    json!({"useModelParameters":true,"doNotUseMarkdown":true})
                );
                Some(
                    serde_json::to_vec(&json!({"models":[{
                        "name":"grok-4.6",
                        "parameterDefinitions":[{
                            "id":"effort",
                            "parameterType":{"enumParameter":{"values":[
                                {"value":"low"}, {"value":"high"}
                            ]}}
                        }]
                    }]}))
                    .unwrap(),
                )
            }
            "/aiserver.v1.BidiService/BidiAppend" => {
                self.appends.lock().push(request.body);
                None
            }
            "/aiserver.v1.InferenceService/RunInferenceSSE" => {
                let ready = proto_len(2, &proto_len(1, &proto_len(1, b"grok-4.6")));
                *reply.stream.get_mut() = Some(Invocation {
                    appends: self.appends.clone(),
                    answer: std::mem::take(&mut *self.answer.lock()),
                });
                Some(connect_frame(0, &ready))
            }
            _ => panic!("unexpected Grok request: {path}"),
        };
        Ok(Arc::new(reply))
    }
    async fn ws_connect(
        &self,
        _request: ConnectRequest,
        _options: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        Err(HostFailure::new(ErrorKind::Trapped, "unexpected websocket"))
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.private.lock().clone())
    }
    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        *self.private.lock() = Some(bytes);
        Ok(())
    }
    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        if let RuntimeEvent::Delta(delta) = event {
            self.deltas.lock().push(delta);
        }
        Ok(())
    }
    fn log(&self, _level: LogLevel, _message: &str) {}
    fn generation_is_current(&self, _generation: u64) -> bool {
        true
    }
}

// Read the length-delimited fields in the component's BidiAppend/run envelopes.
fn field(mut bytes: &[u8], number: usize) -> Option<&[u8]> {
    fn varint(input: &mut &[u8]) -> usize {
        let mut n = 0;
        for shift in (0..usize::BITS).step_by(7) {
            let (&b, rest) = input.split_first().unwrap();
            *input = rest;
            n |= usize::from(b & 127) << shift;
            if b < 128 {
                return n;
            }
        }
        panic!("invalid varint")
    }
    while !bytes.is_empty() {
        let tag = varint(&mut bytes);
        match tag & 7 {
            0 => {
                varint(&mut bytes);
            }
            2 => {
                let len = varint(&mut bytes);
                let (value, rest) = bytes.split_at(len);
                if tag >> 3 == number {
                    return Some(value);
                }
                bytes = rest;
            }
            other => panic!("unexpected envelope wire type {other}"),
        }
    }
    None
}

fn message(role: Role, text: &str) -> AiItem {
    AiItem {
        role,
        content: MessageContent::Text(text.to_owned().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    }
}

#[tokio::test]
async fn grok_unified_login_reasoning_resume_and_fork_isolate_history() -> anyhow::Result<()> {
    let runtime = VendorRuntime::new()?;
    let plugin = runtime.load(&std::fs::read(artifact()?)?).await?;
    let host = Arc::new(GrokMock::default());
    let execute = async |input: OperationInput| {
        let (operation, input) = input.encode_for_host().unwrap();
        let scope = OperationScope::new(
            host.clone(),
            CancellationToken::new(),
            Deadline::from_now(Duration::from_secs(10)),
            0,
        );
        runtime
            .execute(&plugin, "grok", operation, input, scope)
            .await
            .unwrap()
    };
    let mut provider = ProviderSnapshot {
        provider_id: "xai-grok".into(),
        channel: "grok".into(),
        base_url: "https://api2.cursor.sh".into(),
        protocol: "cursor-run-inference-v1".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
        model: Some("grok-4.6".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::new(),
    };
    let auth = |step| OperationInput::Auth {
        provider: provider.clone(),
        request: AuthRequest { step },
    };
    let start = auth(AuthStep::Start {
        redirect_uri: String::new(),
        state: "mock-state".into(),
    });
    let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) = execute(start).await
    else {
        panic!("expected DeepControl login")
    };
    let login = url::Url::parse(&url)?;
    assert_eq!(login.path(), "/loginDeepControl");
    assert!(matches!(
        execute(auth(AuthStep::Poll)).await,
        OperationOutput::Auth(AuthResponse::Pending { .. })
    ));
    let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) =
        execute(auth(AuthStep::Poll)).await
    else {
        panic!("expected credentials")
    };
    provider.credentials = values;
    {
        let query_parameter = |name: &str| {
            login
                .query_pairs()
                .find_map(|(key, value)| (key == name).then_some(value))
                .unwrap_or_else(|| panic!("missing login parameter {name}"))
        };
        let polls = host.polls.lock();
        assert_eq!(polls[0], polls[1]);
        assert_eq!(polls[0]["uuid"], query_parameter("uuid").as_ref());
        let verifier = polls[0]["verifier"].as_str().unwrap();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(query_parameter("challenge"), challenge);
    }

    let OperationOutput::Discover(catalog) = execute(OperationInput::Discover {
        provider: provider.clone(),
        request: Default::default(),
    })
    .await
    else {
        panic!("expected Grok model catalog")
    };
    let model = catalog
        .models
        .into_iter()
        .find(|m| m.id == "grok-4.6")
        .unwrap();
    provider.model_metadata = Some(ModelMetadata {
        id: Some(model.id),
        family: model.family,
        selector: model.selector,
        capabilities: model.capabilities,
        extensions: model.metadata,
    });
    let mut history = Vec::new();
    let mut parent = None;
    let captures: Vec<Value> = serde_json::from_str(include_str!("fixtures/grok-branches.json"))?;
    assert_eq!(captures.len(), 5);
    for turn in ["root", "resume", "fork", "return", "rewind", "independent"] {
        let prompt = format!("turn-{turn}");
        let answer = format!("answer-{turn}");
        let fork = turn == "fork";
        let mut profile = provider.clone();
        let independent = turn == "independent";
        if turn == "rewind" {
            // 宿主撤回最近一问一答；插件不应从上次请求补回已撤销的历史。
            history.truncate(history.len() - 2);
        }
        if independent {
            history.clear();
        }
        profile.operation_metadata.insert(
            "client_conversation_id".into(),
            json!(if independent {
                "another-root"
            } else {
                "shared-root"
            }),
        );
        profile.operation_metadata.insert(
            "transport_affinity".into(),
            json!(if fork { "child" } else { "parent" }),
        );
        if fork {
            profile.operation_metadata.insert(
                "forked_from_thread_transport_affinity".into(),
                json!("parent"),
            );
        }
        let mut items = history.clone();
        if fork {
            items.push(AiItem::reasoning(
                vec!["public summary".into()],
                vec!["public detail".into()],
                Some("opaque-cipher".into()),
            ));
        }
        items.push(message(Role::User, &prompt));
        let mut request = AiRequest::new("grok-4.6", items);
        request.reasoning.target_control = Some(TargetThinkingControl::Effort {
            value: "high".into(),
        });
        request.parameters.session.forked_from_id = Some("untrusted-source".into());
        *host.answer.lock() = answer.clone();
        let result = execute(OperationInput::Infer {
            provider: profile,
            request,
        })
        .await;
        let OperationOutput::Infer(response) = result else {
            panic!("expected inference output")
        };
        assert!(response.error.is_none(), "{:?}", response.error);
        let deltas = std::mem::take(&mut *host.deltas.lock());
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, AiStreamDelta::ThinkingDelta(s) if s == "mock reasoning"))
        );
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d, AiStreamDelta::TextDelta(s) if s == &answer))
        );
        assert!(
            matches!(deltas.last(), Some(AiStreamDelta::Done { stop_reason }) if stop_reason == "stop")
        );

        let appends = std::mem::take(&mut *host.appends.lock());
        assert_eq!(appends.len(), 3);
        let run = field(field(&appends[0], 4).unwrap(), 1).unwrap();
        let current = field(run, 1).unwrap();
        let root = parent.get_or_insert_with(|| current.to_vec()).as_slice();
        assert_eq!(current != root, fork || independent);
        assert_eq!(field(run, 28), fork.then_some(root));
        let mode = if history.is_empty() {
            "unspecified"
        } else {
            "agent"
        };
        assert_eq!(field(run, 16), Some(mode.as_bytes()));
        let model = field(run, 3).unwrap();
        let effort = field(model, 3).unwrap();
        assert_eq!(field(effort, 1), Some("effort".as_bytes()));
        assert_eq!(field(effort, 2), Some("high".as_bytes()));
        let invoke = field(field(&appends[1], 4).unwrap(), 2).unwrap();
        let body = String::from_utf8_lossy(field(invoke, 2).unwrap());
        assert!(body.contains(&prompt));
        if !independent {
            let capture = captures.iter().find(|row| row["turn"] == turn).unwrap();
            assert_eq!(current == root, capture["conversation"] == "parent");
            assert_eq!(
                field(run, 28).is_some(),
                capture["prompt_cache_key"] == "parent"
            );
            assert_eq!(mode, capture["turn_agent_mode"]);
            let expected = capture["history"].as_array().unwrap();
            for row in &captures {
                for prefix in ["turn", "answer"] {
                    let marker = format!("{prefix}-{}", row["turn"].as_str().unwrap());
                    assert_eq!(
                        body.contains(&marker),
                        expected.contains(&json!(marker)),
                        "{turn}: {marker}"
                    );
                }
            }
        } else {
            assert!(!body.contains("answer-root"));
        }
        assert_eq!(
            body.matches("public summary\npublic detail").count(),
            usize::from(fork)
        );
        assert!(!body.contains("opaque-cipher"));
        if !fork {
            history.push(message(Role::User, &prompt));
            history.push(message(Role::Assistant, &answer));
        }
    }
    Ok(())
}
