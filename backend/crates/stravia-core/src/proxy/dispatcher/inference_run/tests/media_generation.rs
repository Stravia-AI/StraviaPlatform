use super::*;
use crate::db::models::{
    CreateApiKey, CreateProviderRecord, CreateRoute, CreateTarget, UpdateApiKey,
};
use crate::media_generation::{ImageGenerationConfig, MediaGenerationConfig};
use crate::worker_tests::SpeechWorker;
use axum::response::IntoResponse;
use serde_json::{Value, json};

const PARENT_MODEL: &str = "media-generation-parent";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

struct GenerationHttpFixture {
    gateway: Gateway,
    _directory: tempfile::TempDir,
    headers: HeaderMap,
    key_id: String,
    fail_first_parent: Arc<std::sync::atomic::AtomicBool>,
    base_url: String,
    parent_requests: Arc<parking_lot::Mutex<Vec<Value>>>,
    generation_requests: Arc<parking_lot::Mutex<Vec<Value>>>,
    deferred: Option<Arc<GenerationBarrier>>,
    upstream: tokio::task::JoinHandle<()>,
}

impl Drop for GenerationHttpFixture {
    fn drop(&mut self) {
        self.upstream.abort();
    }
}

fn response_resource(id: &str, output: Vec<Value>) -> Value {
    let (input, output_tokens) = if id == "resp_generate_call" {
        (526, 669)
    } else {
        (1393, 213)
    };
    stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
        id,
        "provider-model",
        "completed",
        output,
        Value::Null,
        Value::Null,
        json!({
            "input_tokens": input,
            "output_tokens": output_tokens,
            "total_tokens": input + output_tokens,
            "input_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 7},
            "output_tokens_details": {"reasoning_tokens": 5}
        }),
    )
}

#[derive(Default)]
struct GenerationBarrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Clone, Copy)]
enum ImageUsage {
    Unknown,
    RequiredOnly,
    MissingCacheWrite,
    Complete,
}

fn image_generation_json(image_usage: ImageUsage) -> Value {
    let mut response = json!({
        "created": 1796832188,
        "background": "opaque",
        "data": [{
            "b64_json": PNG,
            "generation_id": "ig_local"
        }],
        "model": "gpt-5.4",
        "output_format": "png",
        "quality": "high",
        "size": "1536x1024"
    });
    if !matches!(image_usage, ImageUsage::Unknown) {
        let mut usage = json!({
            "input_tokens": 109,
            "output_tokens": 2061,
            "total_tokens": 2170,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0}
        });
        if matches!(image_usage, ImageUsage::Complete) {
            usage["input_tokens_details"]["cache_write_tokens"] = json!(0);
        } else if matches!(image_usage, ImageUsage::RequiredOnly) {
            usage["input_tokens_details"] = json!({});
            usage["output_tokens_details"] = json!({});
        }
        response["usage"] = usage;
    }
    response
}

#[derive(Clone, Copy)]
enum GenerationCall {
    Image,
    DeferredImage,
    Speech,
}

impl GenerationCall {
    fn function_call(self, index: usize) -> Value {
        let arguments = match self {
            Self::Image | Self::DeferredImage => json!({
                "type":"image", "model":"local-image-generation",
                "input":{"prompt":"A blue square", "aspect_ratio":"16:9", "resolution":"4K"}
            }),
            Self::Speech => json!({
                "type":"speech", "model":"local-speech", "input":{"text":"A blue square"}
            }),
        };
        let suffix = if index == 0 {
            String::new()
        } else {
            format!("_{index}")
        };
        json!({
            "type":"function_call", "id":format!("fc_generate{suffix}"),
            "call_id":format!("call_generate{suffix}"), "name":"StraviaGenerate",
            "arguments":arguments.to_string(), "status":"completed"
        })
    }
}

async fn generation_http_fixture(
    execute_generate: bool,
    generation_enabled: bool,
    transparent_injection_enabled: bool,
) -> GenerationHttpFixture {
    generation_http_fixture_with_usage(
        generation_enabled,
        transparent_injection_enabled,
        if execute_generate {
            &[GenerationCall::Image]
        } else {
            &[]
        },
        false,
        ImageUsage::RequiredOnly,
    )
    .await
}

async fn generation_http_fixture_with_usage(
    generation_enabled: bool,
    transparent_injection_enabled: bool,
    calls: &'static [GenerationCall],
    retry_first_image: bool,
    image_usage: ImageUsage,
) -> GenerationHttpFixture {
    let parent_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed_parent = Arc::clone(&parent_requests);
    let fail_first_parent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failing = fail_first_parent.clone();
    let parent = move |axum::Json(request): axum::Json<Value>| {
        let observed_parent = Arc::clone(&observed_parent);
        let fail_first = failing.load(Ordering::Relaxed);
        async move {
            let ordinal = {
                let mut requests = observed_parent.lock();
                let ordinal = requests.len();
                requests.push(request.clone());
                ordinal
            };
            if fail_first && ordinal == 0 {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({"error":{"message":"unavailable"}})),
                )
                    .into_response();
            }
            let reply = |body: Value| {
                if request["stream"] == true {
                    let mut created = body.clone();
                    created["status"] = "in_progress".into();
                    created["output"] = json!([]);
                    created["usage"] = Value::Null;
                    let events = [
                        json!({"type":"response.created","sequence_number":0,"response":created}),
                        json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":body["output"][0]}),
                        json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":body["output"][0]}),
                        json!({"type":"response.completed","sequence_number":3,"response":body}),
                    ];
                    let stream = events
                        .iter()
                        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                        .collect::<String>();
                    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
                } else {
                    axum::Json(body).into_response()
                }
            };
            if !calls.is_empty() && ordinal == usize::from(fail_first) {
                assert_eq!(generated_tools(&request).len(), 1, "{request}");
                let output = calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| call.function_call(index))
                    .collect();
                return reply(response_resource("resp_generate_call", output));
            }
            reply(response_resource(
                "resp_parent_final",
                vec![json!({
                    "type": "message",
                    "id": "msg_parent_final",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": "Image created by the platform.",
                        "annotations": []
                    }]
                })],
            ))
        }
    };

    let generation_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed_generation = Arc::clone(&generation_requests);
    let deferred = matches!(calls, [GenerationCall::DeferredImage])
        .then(|| Arc::new(GenerationBarrier::default()));
    let barrier = deferred.clone();
    let generation = move |axum::Json(request): axum::Json<Value>| {
        let observed_generation = Arc::clone(&observed_generation);
        let barrier = barrier.clone();
        async move {
            let ordinal = {
                let mut requests = observed_generation.lock();
                let ordinal = requests.len();
                requests.push(request);
                ordinal
            };
            if retry_first_image && ordinal == 0 {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(json!({"error":{"message":"local retry fixture","type":"rate_limit_error"}})),
                ).into_response();
            }
            if let Some(barrier) = barrier {
                barrier.entered.notify_one();
                barrier.release.notified().await;
            }
            axum::Json(image_generation_json(image_usage)).into_response()
        }
    };

    let app = axum::Router::new()
        .route("/v1/responses", axum::routing::post(parent.clone()))
        .route("/responses", axum::routing::post(parent))
        .route("/images/generations", axum::routing::post(generation));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local media generation upstream");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let upstream = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve local media generation upstream")
    });

    let directory = tempfile::tempdir().expect("temporary gateway directory");
    let gateway = Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .expect("Gateway");
    gateway
        .admin()
        .set_setting(
            "artifact_settings",
            r#"{"client_base_url":"http://localhost/client"}"#,
        )
        .await
        .expect("generated image download settings");
    let _parent_route_id = configure_route_with_protocol(
        &gateway,
        PARENT_MODEL,
        &[format!("{base_url}/v1")],
        "custom",
        "open-responses",
    )
    .await;

    let provider_id = crate::gateway::create_image_provider(&gateway, base_url.clone()).await;
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::ImageGeneration,
            model_id: "local-image-generation".into(),
            display_name: Some("Local image generation".into()),
            balance: None,
            targets: vec![CreateTarget {
                provider_id,
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-5.4".into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: deferred.as_ref().map(|_| 120_000),
                target_retry_budget: Some(if retry_first_image { 1 } else { 0 }),
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await
        .expect("image generation Route");
    gateway
        .admin()
        .update_media_generation_config(MediaGenerationConfig {
            image: ImageGenerationConfig {
                enabled: generation_enabled,
            },
            speech: Default::default(),
        })
        .await
        .expect("Media Generation configuration");

    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "media-generation-http-key".into(),
            project_id: None,
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("Media Generation HTTP API key");
    let headers = bearer_headers(&key.token);

    GenerationHttpFixture {
        gateway,
        fail_first_parent,
        base_url,
        _directory: directory,
        headers,
        key_id: key.id,
        parent_requests,
        generation_requests,
        deferred,
        upstream,
    }
}

async fn post_responses(fixture: &GenerationHttpFixture, body: Value) -> (StatusCode, Value) {
    let router = crate::proxy::server::create_router(fixture.gateway.clone());
    let mut request = Request::post("/v1/responses")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("public Responses request");
    request.headers_mut().extend(fixture.headers.clone());
    let response = router
        .oneshot(request)
        .await
        .expect("public Responses response");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("public Responses body");
    let body = serde_json::from_slice(&body).unwrap_or_else(|error| {
        panic!(
            "Responses JSON ({error}): {}",
            String::from_utf8_lossy(&body)
        )
    });
    (status, body)
}

async fn set_generation_injection(
    fixture: &GenerationHttpFixture,
    transparent_injection_enabled: bool,
) {
    fixture
        .gateway
        .admin()
        .update_api_key(
            &fixture.key_id,
            UpdateApiKey {
                key: None,
                name: None,
                project_id: None,
                rpm_limit: None,
                is_enabled: None,
                history_recall_enabled: None,
                transparent_injection_enabled: Some(transparent_injection_enabled),
                expires_at: None,
                spend_reset_policy: None,
                spend_limit: None,
            },
        )
        .await
        .expect("update Media Generation injection flags");
}

fn explicit_generate_tool() -> Value {
    json!({
        "type": "function",
        "name": "StraviaGenerate",
        "description": "Generate media",
        "parameters": {
            "type": "object",
            "properties": {
                "type": {"type": "string"},
                "input": {"type": "object"}
            },
            "required": ["type", "input"]
        },
        "strict": true
    })
}

fn generation_output(request: &Value, call_id: &str) -> Value {
    let output = request["input"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        })
        .and_then(|item| item["output"].as_str())
        .unwrap_or_else(|| panic!("missing {call_id}: {request}"));
    serde_json::from_str(output).unwrap_or_else(|error| panic!("{call_id} ({error}): {output}"))
}

fn generated_tools(request: &Value) -> Vec<&Value> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|name| name == "StraviaGenerate")
        })
        .collect()
}

#[tokio::test]
async fn explicit_and_transparent_generation_handoff_is_queryable_without_regeneration() {
    for transparent in [false, true] {
        let fixture = generation_http_fixture_with_usage(
            true,
            transparent,
            &[GenerationCall::DeferredImage],
            false,
            ImageUsage::Complete,
        )
        .await;
        let mut body = json!({"model": PARENT_MODEL, "input": "Create a blue square."});
        if !transparent {
            body["tools"] = json!([explicit_generate_tool()]);
        }
        let barrier = fixture.deferred.as_ref().unwrap();
        let response = post_responses(&fixture, body);
        tokio::pin!(response);
        tokio::select! {
            result = &mut response => panic!("generation did not start: {result:?}"),
            _ = barrier.entered.notified() => {}
        }
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        tokio::time::resume();
        let (status, response) = response.await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let delivery = {
            let parent = fixture.parent_requests.lock();
            let schema = &generated_tools(&parent[0])[0]["parameters"]["properties"];
            assert_eq!(schema["model"]["enum"], json!(["local-image-generation"]));
            assert_eq!(schema["type"]["enum"], json!(["image"]));
            generation_output(&parent[1], "call_generate")
        };
        assert_eq!(delivery["status"], "running", "{delivery}");
        let path = delivery["path"].as_str().unwrap();
        assert!(path.starts_with("stravia://tool-executions/"));
        barrier.release.notify_one();
        let tools = fixture
            .gateway
            .authorize_tools(
                crate::public_tools::ToolContext::new(fixture.key_id.clone()),
                "unified",
            )
            .await
            .unwrap();
        let result = tools
            .call(
                "StraviaRead",
                json!({"path":path,"body":{"wait":10}}),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.structured_content["status"], "completed",
            "{result:?}"
        );
        assert_eq!(
            result.structured_content["result"]["media"],
            json!({"width":1,"height":1})
        );
        assert_eq!(fixture.generation_requests.lock().len(), 1);
    }
}

#[tokio::test]
async fn response_usage_includes_confirmed_image_generation_and_both_parent_rounds() {
    for transparent in [false, true] {
        let fixture = generation_http_fixture_with_usage(
            true,
            transparent,
            &[GenerationCall::Image],
            false,
            ImageUsage::Complete,
        )
        .await;
        let mut body = json!({"model": PARENT_MODEL, "input": "Create a blue square."});
        if !transparent {
            body["tools"] = json!([explicit_generate_tool()]);
            body["tool_choice"] = json!({"type":"function","name":"StraviaGenerate"});
        }
        let (status, response) = post_responses(&fixture, body).await;

        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(fixture.parent_requests.lock().len(), 2);
        assert_eq!(fixture.generation_requests.lock().len(), 1);
        assert_eq!(response["usage"]["input_tokens"], 2028, "{response}");
        assert_eq!(response["usage"]["output_tokens"], 2943, "{response}");
        assert_eq!(response["usage"]["total_tokens"], 4971, "{response}");

        let (status, next) = post_responses(
            &fixture,
            json!({"model": PARENT_MODEL, "input": "Answer without generating."}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(next["usage"]["input_tokens"], 1393, "{next}");
        assert_eq!(next["usage"]["output_tokens"], 213, "{next}");
        assert_eq!(next["usage"]["total_tokens"], 1606, "{next}");
    }
}

#[tokio::test]
async fn response_usage_counts_parallel_image_calls_after_retry_without_inventing_unknown() {
    for image_usage in [
        ImageUsage::Complete,
        ImageUsage::RequiredOnly,
        ImageUsage::Unknown,
    ] {
        let fixture = generation_http_fixture_with_usage(
            true,
            false,
            &[GenerationCall::Image; 2],
            true,
            image_usage,
        )
        .await;
        let (status, response) = post_responses(
            &fixture,
            json!({
                "model": PARENT_MODEL,
                "input": "Create two blue squares.",
                "tools": [explicit_generate_tool()],
                "tool_choice": {"type":"function","name":"StraviaGenerate"}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(fixture.parent_requests.lock().len(), 2);
        assert_eq!(fixture.generation_requests.lock().len(), 3);
        if matches!(image_usage, ImageUsage::Unknown) {
            assert!(response["usage"].is_null(), "{response}");
        } else {
            assert_eq!(response["usage"]["input_tokens"], 2137, "{response}");
            assert_eq!(response["usage"]["output_tokens"], 5004, "{response}");
            assert_eq!(response["usage"]["total_tokens"], 7141, "{response}");
            if matches!(image_usage, ImageUsage::RequiredOnly) {
                assert_eq!(
                    response["usage"]["input_tokens_details"]["cached_tokens"], 0,
                    "{response}"
                );
                assert_eq!(
                    response["usage"]["output_tokens_details"]["reasoning_tokens"], 0,
                    "{response}"
                );
            }
        }
    }
}

#[tokio::test]
async fn response_usage_preserves_unknown_cache_creation_across_internal_calls() {
    for image_usage in [
        ImageUsage::RequiredOnly,
        ImageUsage::MissingCacheWrite,
        ImageUsage::Complete,
    ] {
        let fixture = generation_http_fixture_with_usage(
            true,
            false,
            &[GenerationCall::Image; 2],
            true,
            image_usage,
        )
        .await;
        let (status, response) = post_responses(
            &fixture,
            json!({
                "model": PARENT_MODEL,
                "input": "Create two blue squares.",
                "tools": [explicit_generate_tool()],
                "tool_choice": {"type":"function","name":"StraviaGenerate"}
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(fixture.parent_requests.lock().len(), 2);
        assert_eq!(fixture.generation_requests.lock().len(), 3);
        assert_eq!(response["usage"]["input_tokens"], 2137, "{response}");
        assert_eq!(response["usage"]["output_tokens"], 5004, "{response}");
        assert_eq!(response["usage"]["total_tokens"], 7141, "{response}");
        if matches!(image_usage, ImageUsage::Complete) {
            assert_eq!(
                response["usage"]["input_tokens_details"]["cache_write_tokens"], 14,
                "{response}"
            );
        } else {
            assert!(
                response["usage"]["input_tokens_details"]["cache_write_tokens"].is_null(),
                "{response}"
            );
        }
        let (expected_cached, expected_reasoning) =
            if matches!(image_usage, ImageUsage::RequiredOnly) {
                (0, 0)
            } else {
                (6, 10)
            };
        assert_eq!(
            response["usage"]["input_tokens_details"]["cached_tokens"], expected_cached,
            "{response}"
        );
        assert_eq!(
            response["usage"]["output_tokens_details"]["reasoning_tokens"], expected_reasoning,
            "{response}"
        );

        let (status, next) = post_responses(
            &fixture,
            json!({"model": PARENT_MODEL, "input": "Answer without generating."}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(
            next["usage"]["input_tokens_details"]["cache_write_tokens"], 7,
            "{next}"
        );
    }
}

#[tokio::test]
async fn explicit_generate_executes_without_injection_permission_and_stays_platform_owned() {
    let mut fixture = generation_http_fixture(true, true, false).await;
    fixture
        .headers
        .insert("x-stravia-skip-injection", HeaderValue::from_static("*"));
    let (status, response) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL,
            "input": "Create a blue square.",
            "tools": [explicit_generate_tool()],
            "tool_choice": {"type":"function","name":"StraviaGenerate"}
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(
        response
            .to_string()
            .contains("Image created by the platform.")
    );
    assert!(
        response["output"]
            .as_array()
            .expect("Responses output")
            .iter()
            .all(|item| item["type"] != "function_call"),
        "the generate call must not be handed back to the client: {response}"
    );

    let parent_requests = fixture.parent_requests.lock();
    assert_eq!(
        parent_requests.len(),
        2,
        "model must receive the generated result and continue"
    );
    let exposed = generated_tools(&parent_requests[0]);
    assert_eq!(exposed.len(), 1, "{}", parent_requests[0]);
    let exposed = exposed[0];
    assert_eq!(parent_requests[0]["tool_choice"]["name"], exposed["name"]);
    assert_eq!(
        parent_requests[1]["tool_choice"], "auto",
        "the forced image call is fulfilled before the answer turn"
    );
    assert_eq!(exposed["strict"], false);
    assert_eq!(
        exposed["parameters"]["properties"]["model"]["enum"],
        json!(["local-image-generation"])
    );
    assert!(
        exposed["description"]
            .as_str()
            .unwrap()
            .contains("local-image-generation")
    );
    let schema = jsonschema::validator_for(&exposed["parameters"]).unwrap();
    assert!(schema.is_valid(
        &json!({"type":"image","model":"local-image-generation","input":{"prompt":"A square"}})
    ));
    assert!(schema.is_valid(
        &json!({"type":"image","model":"local-image-generation","input":{
            "prompt":"Edit image 1","aspect_ratio":"16:9","resolution":"4K",
            "reference_images":["https://example.com/image.png"]
        }})
    ));
    assert!(!schema.is_valid(&json!({"type":"image","model":"local-image-generation","input":{"prompt":"A square","seed":42}})));
    let generated_result = generation_output(&parent_requests[1], "call_generate");
    assert!(
        generated_result["path"]
            .as_str()
            .is_some_and(|path| path.starts_with("stravia://artifacts/")),
        "the generated Artifact result must return to the model: {}",
        parent_requests[1]
    );
    drop(parent_requests);

    let generation_requests = fixture.generation_requests.lock();
    assert_eq!(generation_requests.len(), 1);
    assert_eq!(generation_requests[0]["model"], "gpt-5.4");
    assert_eq!(
        generation_requests[0]["prompt"],
        "A blue square\n\nAspect ratio: 16:9."
    );
    assert_eq!(generation_requests[0]["size"], "auto");
    assert_eq!(generation_requests[0]["quality"], "auto");
    assert_eq!(generation_requests[0]["background"], "opaque");
}

#[tokio::test]
async fn explicit_generate_and_native_image_survive_all_exclusions_together() {
    let mut fixture = generation_http_fixture(true, true, true).await;
    fixture
        .headers
        .insert("x-stravia-skip-injection", HeaderValue::from_static("*"));
    let (status, body) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL, "input":"Draw a square.",
            "tools":[{"type":"image_generation"}, explicit_generate_tool()],
            "tool_choice":{"type":"function","name":"StraviaGenerate"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["type"] == "image_generation")
        );
        assert_eq!(
            generated_tools(request)[0]["parameters"]["properties"]["model"]["enum"],
            json!(["local-image-generation"])
        );
    }
    assert_eq!(requests[1]["tool_choice"], "auto");
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("stravia://artifacts/")
    );
    assert_eq!(fixture.generation_requests.lock().len(), 1);
}

#[tokio::test]
async fn disabled_generation_rejects_explicit_use_without_automatic_exposure() {
    let fixture = generation_http_fixture(false, false, true).await;

    let (automatic_status, automatic) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "input": "Answer normally."}),
    )
    .await;
    assert_eq!(automatic_status, StatusCode::OK, "{automatic}");
    {
        let requests = fixture.parent_requests.lock();
        assert_eq!(requests.len(), 1);
        assert!(
            generated_tools(&requests[0]).is_empty(),
            "a disabled platform capability must not be injected: {}",
            requests[0]
        );
    }

    let (explicit_status, explicit) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL,
            "input": "Try explicit generation.",
            "tools": [explicit_generate_tool()]
        }),
    )
    .await;
    assert_eq!(explicit_status, StatusCode::FORBIDDEN, "{explicit}");
    assert_eq!(
        fixture.parent_requests.lock().len(),
        1,
        "rejected explicit generation must not call the parent model"
    );
    assert!(fixture.generation_requests.lock().is_empty());
}

#[tokio::test]
async fn transparent_exposure_respects_key_and_plugin_and_preserves_fixed_client_tools() {
    let mut fixture = generation_http_fixture(false, true, false).await;

    let (status, body) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "input": "Total switch is off."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    set_generation_injection(&fixture, true).await;
    fixture.headers.insert(
        "x-stravia-skip-injection",
        HeaderValue::from_static("media_generation"),
    );
    let (status, body) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "input": "Client supplies media generation."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    fixture.headers.remove("x-stravia-skip-injection");
    let fixed_client_tool = json!({
        "type": "function",
        "name": "client_generate",
        "description": "Client-owned fixed tool",
        "parameters": {
            "type": "object",
            "properties": {"client_value": {"type": "string"}},
            "required": ["client_value"],
            "additionalProperties": false
        },
        "strict": true
    });
    let fixed_choice = json!({"type": "function", "name": "client_generate"});
    let (status, body) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL,
            "input": "Keep the client tool fixed.",
            "tools": [fixed_client_tool],
            "tool_choice": fixed_choice
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 3);
    assert!(generated_tools(&requests[0]).is_empty(), "{}", requests[0]);
    assert!(generated_tools(&requests[1]).is_empty(), "{}", requests[1]);

    let tools = requests[2]["tools"].as_array().expect("outbound tools");
    let client = tools
        .iter()
        .find(|tool| tool["name"] == "client_generate")
        .expect("fixed client tool");
    assert_eq!(client["description"], "Client-owned fixed tool");
    assert_eq!(client["strict"], true);
    assert_eq!(client["parameters"]["required"], json!(["client_value"]));
    assert_eq!(requests[2]["tool_choice"], fixed_choice);

    let platform = tools
        .iter()
        .find(|tool| tool["name"] == "StraviaGenerate")
        .expect("transparent Media Generation tool");
    assert_eq!(platform["strict"], false);
    assert_eq!(
        platform["parameters"]["required"],
        json!(["type", "model", "input"])
    );
}

#[tokio::test]
async fn responses_does_not_inherit_automatic_bridge_instructions_after_image_exclusion() {
    let mut fixture = generation_http_fixture(false, false, true).await;
    media::enable_media_reader(&fixture.gateway, format!("{}/v1", fixture.base_url)).await;

    let (status, initial) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL, "store":true, "instructions":"Answer in English.",
            "input":[{"role":"user","content":[
                {"type":"input_text","text":"What color?"},
                {"type":"input_image","image_url":format!("data:image/png;base64,{PNG}")}
            ]}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    fixture.headers.insert(
        "x-stravia-skip-injection",
        HeaderValue::from_static("media_understanding.image"),
    );
    let (status, next) = post_responses(
        &fixture,
        json!({
            "model":PARENT_MODEL, "previous_response_id":initial["id"], "input":"Summarize."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    set_generation_injection(&fixture, false).await;
    let (status, last) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "previous_response_id": next["id"], "input":"Continue."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{last}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 3);
    let first = requests[0]["instructions"].as_str().unwrap();
    assert!(first.contains("Image inputs were replaced"));
    let resumed = requests[1]["instructions"].as_str().unwrap();
    assert!(resumed.starts_with("Answer in English."));
    assert!(!resumed.contains("Image inputs were replaced"));
    assert_eq!(resumed.matches("<stravia-upload-key>").count(), 1);
    assert!(requests[1].get("previous_response_id").is_none());
    assert_eq!(requests[2]["instructions"], "Answer in English.");
}

#[tokio::test]
async fn native_image_and_plugin_exclusions_follow_effective_responses_controls() {
    let mut fixture = generation_http_fixture(false, true, true).await;
    let (status, initial) = post_responses(&fixture, json!({
        "model": PARENT_MODEL, "input": "First", "store":true, "tools": [{"type":"image_generation"}]
    })).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    fixture
        .headers
        .insert("x-stravia-skip-injection", HeaderValue::from_static("*"));
    let (status, second) = post_responses(&fixture, json!({
        "model": PARENT_MODEL, "input": "Inherit", "store":true, "previous_response_id": initial["id"]
    })).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    fixture.headers.remove("x-stravia-skip-injection");
    let (status, third) = post_responses(&fixture, json!({
        "model": PARENT_MODEL, "input": "Reset", "store":true, "previous_response_id": second["id"], "tools": []
    })).await;
    assert_eq!(status, StatusCode::OK, "{third}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let tools = request["tools"].as_array().unwrap();
        assert_eq!(
            tools.iter().any(|t| t["type"] == "image_generation"),
            index != 2,
            "{request}"
        );
        assert_eq!(
            tools.iter().any(|t| t["name"] == "StraviaRead"),
            index != 1,
            "{request}"
        );
        assert_eq!(
            generated_tools(request).len(),
            usize::from(index == 2),
            "{request}"
        );
        assert!(request.get("previous_response_id").is_none(), "{request}");
    }
    assert!(fixture.generation_requests.lock().is_empty());
}

#[tokio::test]
async fn replacing_tools_drops_inherited_native_image_and_its_forced_choice() {
    let fixture = generation_http_fixture(false, true, true).await;
    let (status, first) = post_responses(
        &fixture,
        json!({
            "model":PARENT_MODEL, "input":"Initial", "store":true,
            "tools":[{"type":"image_generation"}], "tool_choice":{"type":"image_generation"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, second) = post_responses(
        &fixture,
        json!({
            "model":PARENT_MODEL, "input":"Replace", "previous_response_id": first["id"],
            "tools":[{"type":"function", "name":"lookup", "parameters":{"type":"object"}}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 2);
    let replaced = &requests[1];
    assert_ne!(replaced["tool_choice"]["type"], "image_generation");
    let tools = replaced["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "lookup"));
    assert!(!tools.iter().any(|t| t["type"] == "image_generation"));
    assert_eq!(generated_tools(replaced).len(), 1);
    assert!(replaced.get("previous_response_id").is_none());
}

#[tokio::test]
async fn only_native_tools_and_explicit_exclusions_suppress_automatic_image_generation() {
    let mut fixture = generation_http_fixture(false, true, true).await;
    for (skip, count) in [
        ("media_generation", 0),
        ("media_generation.image", 0),
        ("media_generation.speech", 1),
    ] {
        fixture
            .headers
            .insert("x-stravia-skip-injection", HeaderValue::from_static(skip));
        let (status, body) = post_responses(&fixture, json!({
            "model": PARENT_MODEL, "input": "ordinary function",
            "tools": [{"type":"function", "name":"image_generation", "parameters":{"type":"object"}}]
        })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = fixture.parent_requests.lock();
        let request = requests.last().unwrap();
        let tools = request["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "image_generation"));
        assert!(tools.iter().any(|t| t["name"] == "StraviaRead"));
        assert_eq!(generated_tools(request).len(), count, "{request}");
    }
}

impl GenerationHttpFixture {
    async fn targets(&self) -> (CreateTarget, CreateTarget) {
        let routes = self.gateway.storage.routes().list().await.unwrap();
        let target = |id: &str| {
            let route = routes.iter().find(|r| r.model_id == id).unwrap();
            CreateTarget {
                config_mode: None,
                ..CreateTarget::from_target_config(&route.targets[0])
            }
        };
        // The shared image fixture declares only a generation operation. Bind a
        // separate inference-capable model on the same real Codex provider.
        let mut codex = target("local-image-generation");
        codex.model = "gpt-5.4-mini".into();
        self.gateway.admin().create_manual_provider_model(
            &codex.provider_id, &codex.model,
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({"capabilities":["infer"], "tool_call":true, "modalities":{"input":["text","image"], "output":["text"]}}),
                template_id: None,
            },
        ).await.unwrap();
        (target(PARENT_MODEL), codex)
    }

    async fn use_targets(&self, mut targets: Vec<CreateTarget>) {
        for (i, target) in targets.iter_mut().enumerate() {
            target.priority = Some(100 - i as i32);
            target.target_retry_budget = Some(0);
        }
        self.gateway
            .admin()
            .update_model(
                PARENT_MODEL,
                crate::db::models::UpdateRoute {
                    targets: Some(targets),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    async fn enable_speech(&self) -> SpeechWorker {
        let worker = SpeechWorker::connect(&self.gateway, "tts").await.unwrap();
        let admin = self.gateway.admin();
        admin
            .create_model(CreateRoute {
                purpose: crate::db::models::RoutePurpose::AudioSpeech,
                model_id: "local-speech".into(),
                display_name: None,
                balance: None,
                targets: vec![CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker.worker_id.clone()),
                    worker_engine_id: Some(worker.engine_id.clone()),
                    model: "tts".into(),
                    enabled: true,
                    priority: Some(0),
                    first_token_timeout_ms: None,
                    target_retry_budget: Some(0),
                    target_cooldown_ms: None,
                    max_queue_wait_ms: None,
                    config_mode: None,
                    thinking_level_map: vec![],
                }],
                default_thinking_level: None,
                billing: None,
            })
            .await
            .unwrap();
        admin
            .update_media_generation_config(MediaGenerationConfig {
                image: ImageGenerationConfig { enabled: true },
                speech: crate::media_generation::SpeechGenerationConfig { enabled: true },
            })
            .await
            .unwrap();
        worker
    }
}

#[tokio::test]
async fn codex_and_standard_responses_failover_project_each_attempt_and_enforce_winning_scope() {
    for codex_first in [true, false] {
        let fixture = generation_http_fixture(true, true, true).await;
        let (standard, codex) = fixture.targets().await;
        let _worker = fixture.enable_speech().await;
        fixture
            .use_targets(if codex_first {
                vec![codex, standard]
            } else {
                vec![standard, codex]
            })
            .await;
        fixture.fail_first_parent.store(true, Ordering::Relaxed);
        let (status, body) = post_responses(
            &fixture,
            json!({
                "model":PARENT_MODEL, "input":"draw a square", "tools":[{"type":"image_generation"}]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = fixture.parent_requests.lock();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(requests[0]["model"] == "gpt-5.4-mini", codex_first);
        assert_eq!(requests[1]["model"] == "gpt-5.4-mini", !codex_first);
        // 工具结果跟进是独立选路的模型轮次，可能已回到恢复可用的高优先级目标。
        for request in requests.iter() {
            let codex = match request["model"].as_str() {
                Some("gpt-5.4-mini") => true,
                Some("provider-model") => false,
                _ => panic!("unexpected target: {request}"),
            };
            assert_eq!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["type"] == "image_generation"),
                !codex,
                "{request}"
            );
            let generate = generated_tools(request);
            assert_eq!(generate.len(), 1, "{request}");
            let properties = &generate[0]["parameters"]["properties"];
            let kinds = &properties["type"]["enum"];
            assert_eq!(
                properties["model"]["enum"],
                if codex {
                    json!(["local-image-generation", "local-speech"])
                } else {
                    json!(["local-speech"])
                },
                "{request}"
            );
            let schema = jsonschema::validator_for(&generate[0]["parameters"]).unwrap();
            assert!(
                schema.is_valid(&json!({
                    "type":"speech", "model":"local-speech", "input":{"text":"Hello"},
                    "activity_title":"Read the answer aloud"
                })),
                "{request}"
            );
            assert!(
                !schema.is_valid(&json!({
                    "type":"speech", "model":"local-image-generation", "input":{"text":"Hello"}
                })),
                "{request}"
            );
            let description = generate[0]["description"].as_str().unwrap();
            assert!(description.contains("local-speech"));
            assert_eq!(description.contains("local-image-generation"), codex);
            assert_eq!(
                *kinds,
                if codex {
                    json!(["image", "speech"])
                } else {
                    json!(["speech"])
                },
                "{request}"
            );
            assert_eq!(description.contains("input.prompt"), codex);
        }
        let followup = requests[2]["input"].to_string();
        assert!(
            followup.contains(if codex_first {
                "media_generation_unavailable"
            } else {
                "stravia://artifacts/"
            }),
            "{followup}"
        );
        assert_eq!(
            fixture.generation_requests.lock().len(),
            usize::from(!codex_first)
        );
    }
}

#[tokio::test]
async fn plugin_generation_exclusions_reject_guesses_and_deliver_the_other_artifact() {
    for (skip, allowed, route, allowed_id, denied_id) in [
        (
            "media_generation.image",
            "speech",
            "local-speech",
            "call_generate_1",
            "call_generate",
        ),
        (
            "media_generation.speech",
            "image",
            "local-image-generation",
            "call_generate",
            "call_generate_1",
        ),
    ] {
        let mut fixture = generation_http_fixture_with_usage(
            true,
            true,
            &[GenerationCall::Image, GenerationCall::Speech],
            false,
            ImageUsage::RequiredOnly,
        )
        .await;
        let mut worker = fixture.enable_speech().await;
        fixture
            .headers
            .insert("x-stravia-skip-injection", HeaderValue::from_static(skip));
        let (status, body) = tokio::select! {
            response = post_responses(&fixture, json!({"model":PARENT_MODEL,"input":"Draw and narrate."})) => response,
            result = worker.serve(&fixture.gateway) => panic!("speech worker exited: {result:?}"),
        };
        assert_eq!(status, StatusCode::OK, "{body}");
        let requests = fixture.parent_requests.lock();
        assert_eq!(requests.len(), 2, "{requests:?}");
        for request in requests.iter() {
            let tools = generated_tools(request);
            assert_eq!(tools.len(), 1, "{request}");
            let properties = &tools[0]["parameters"]["properties"];
            assert_eq!(properties["type"]["enum"], json!([allowed]));
            assert_eq!(properties["model"]["enum"], json!([route]));
            let description = tools[0]["description"].as_str().unwrap();
            assert_eq!(
                description.contains("local-image-generation"),
                allowed == "image"
            );
            assert_eq!(description.contains("local-speech"), allowed == "speech");
        }
        let denied = generation_output(&requests[1], denied_id);
        assert_eq!(
            denied["error"]["code"], "media_generation_unavailable",
            "{denied}"
        );
        let result = generation_output(&requests[1], allowed_id);
        assert!(
            result["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("stravia://artifacts/")),
            "{result}"
        );
        assert!(result["download_url"].is_string(), "{result}");
        let images = fixture.generation_requests.lock();
        if allowed == "speech" {
            assert!(images.is_empty());
            assert_eq!(worker.requests.len(), 1);
            assert_eq!(worker.requests[0].text, "A blue square");
            assert_eq!(result["mime_type"], "audio/mpeg");
            assert_eq!(result["media"]["duration_ms"], 1234);
            assert_eq!(result["voice_used"], "alloy");
        } else {
            assert!(worker.requests.is_empty());
            assert_eq!(images.len(), 1);
            assert_eq!(images[0]["model"], "gpt-5.4");
            assert_eq!(result["media"]["width"], 1, "{result}");
            assert_eq!(result["media"]["height"], 1, "{result}");
        }
    }
}

#[tokio::test]
async fn codex_filtering_does_not_restore_plugin_excluded_image_generation() {
    let mut fixture = generation_http_fixture(false, true, true).await;
    let (_, codex) = fixture.targets().await;
    let _worker = fixture.enable_speech().await;
    fixture.use_targets(vec![codex]).await;
    fixture.headers.insert(
        "x-stravia-skip-injection",
        HeaderValue::from_static("media_generation.image"),
    );
    let (status, body) = post_responses(
        &fixture,
        json!({
            "model": PARENT_MODEL, "input":"Explain.", "tools":[{"type":"image_generation"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 1);
    let tools = requests[0]["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|t| t["type"] == "image_generation"));
    assert_eq!(
        generated_tools(&requests[0])[0]["parameters"]["properties"]["model"]["enum"],
        json!(["local-speech"])
    );
    assert!(fixture.generation_requests.lock().is_empty());
}

#[tokio::test]
async fn unknown_and_forced_native_image_generation_never_use_platform_substitution() {
    let fixture = generation_http_fixture(false, true, true).await;
    let (standard, codex) = fixture.targets().await;
    let vendor = crate::plugin::test_support::install_test_fixture_vendor(
        &fixture.gateway,
        "capability-multi",
    )
    .await
    .unwrap();
    let provider = fixture
        .gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Undeclared encoder".into(),
            vendor: Some(vendor),
            protocol: "open-responses".into(),
            base_url: fixture.base_url.clone(),
            preset_key: None,
            channel: Some("default".into()),
            models_source: None,
            static_models: None,
            api_key: "fixture".into(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "apikey".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .unwrap();
    fixture.gateway.admin().create_manual_provider_model(&provider.id, "unknown", crate::provider_models::CreateManualProviderModel {
        metadata: json!({"capabilities":["infer","media_image"], "modalities":{"input":["text","image"], "output":["text","image"]}}),
        template_id: None,
    }).await.unwrap();
    let unknown = CreateTarget {
        provider_id: provider.id,
        model: "unknown".into(),
        ..codex.clone()
    };
    let mut native =
        json!({"model":PARENT_MODEL,"input":"draw", "tools":[{"type":"image_generation"}]});
    fixture.use_targets(vec![unknown.clone()]).await;
    let (status, error) = post_responses(&fixture, native.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(
        error["error"]["code"],
        "native_image_generation_unsupported"
    );
    fixture.use_targets(vec![codex.clone()]).await;
    for choice in [json!("required"), json!({"type":"image_generation"})] {
        native["tool_choice"] = choice;
        let (status, error) = post_responses(&fixture, native.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(
            error["error"]["code"],
            "native_image_generation_unsupported"
        );
    }
    assert!(fixture.parent_requests.lock().is_empty());
    fixture.use_targets(vec![unknown, codex, standard]).await;
    let (status, body) = post_responses(&fixture, native).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = fixture.parent_requests.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["tool_choice"]["type"], "image_generation");
    assert!(generated_tools(&requests[0]).is_empty());
    assert!(fixture.generation_requests.lock().is_empty());
}

#[tokio::test]
async fn incompatible_fallback_does_not_hide_native_image_upstream_failure() {
    let fixture = generation_http_fixture(false, true, true).await;
    let (standard, codex) = fixture.targets().await;
    fixture.use_targets(vec![standard, codex]).await;
    fixture.fail_first_parent.store(true, Ordering::Relaxed);
    let (status, body) = post_responses(
        &fixture,
        json!({
            "model":PARENT_MODEL, "input":"draw", "tools":[{"type":"image_generation"}],
            "tool_choice":{"type":"image_generation"}
        }),
    )
    .await;
    assert!(status.is_server_error(), "{status}: {body}");
    assert_eq!(fixture.parent_requests.lock().len(), 1);
    assert!(fixture.generation_requests.lock().is_empty());
}
