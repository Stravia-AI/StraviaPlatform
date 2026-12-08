use super::*;
use crate::db::models::{
    CreateApiKey, CreateProviderRecord, CreateRoute, CreateTarget, UpdateApiKey,
    UpsertOAuthCredential,
};
use crate::media_generation::{ImageGenerationConfig, MediaGenerationConfig};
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
    parent_requests: Arc<parking_lot::Mutex<Vec<Value>>>,
    generation_requests: Arc<parking_lot::Mutex<Vec<Value>>>,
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

#[derive(Clone, Copy)]
enum ImageUsage {
    Unknown,
    RequiredOnly,
    MissingCacheWrite,
    Complete,
}

fn image_generation_sse(image_usage: ImageUsage) -> String {
    let image = json!({
        "type": "image_generation_call",
        "id": "ig_local",
        "status": "completed",
        "result": PNG,
        "output_format": "png"
    });
    let in_progress =
        stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
            "resp_image",
            "gpt-5.4",
            "in_progress",
            Vec::new(),
            Value::Null,
            Value::Null,
            Value::Null,
        );
    let completed =
        stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
            "resp_image",
            "gpt-5.4",
            "completed",
            vec![image.clone()],
            Value::Null,
            Value::Null,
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
                usage
            } else {
                Value::Null
            },
        );
    let events = [
        json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": in_progress
        }),
        json!({
            "type": "response.output_item.added",
            "sequence_number": 1,
            "output_index": 0,
            "item": {
                "type": "image_generation_call",
                "id": "ig_local",
                "status": "in_progress",
                "result": null
            }
        }),
        json!({
            "type": "response.output_item.done",
            "sequence_number": 2,
            "output_index": 0,
            "item": image
        }),
        json!({
            "type": "response.completed",
            "sequence_number": 3,
            "response": completed
        }),
    ];
    let mut stream = events
        .into_iter()
        .map(|event| {
            let event_type = event["type"].as_str().expect("event type");
            format!("event: {event_type}\ndata: {event}\n\n")
        })
        .collect::<String>();
    stream.push_str("data: [DONE]\n\n");
    stream
}

async fn generation_http_fixture(
    execute_generate: bool,
    generation_enabled: bool,
    transparent_injection_enabled: bool,
    media_generation_selected: bool,
) -> GenerationHttpFixture {
    generation_http_fixture_with_usage(
        execute_generate,
        generation_enabled,
        transparent_injection_enabled,
        media_generation_selected,
        1,
        false,
        ImageUsage::RequiredOnly,
    )
    .await
}

async fn generation_http_fixture_with_usage(
    execute_generate: bool,
    generation_enabled: bool,
    transparent_injection_enabled: bool,
    media_generation_selected: bool,
    image_calls: usize,
    retry_first_image: bool,
    image_usage: ImageUsage,
) -> GenerationHttpFixture {
    let parent_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let observed_parent = Arc::clone(&parent_requests);
    let parent = move |axum::Json(request): axum::Json<Value>| {
        let observed_parent = Arc::clone(&observed_parent);
        async move {
            let ordinal = {
                let mut requests = observed_parent.lock();
                let ordinal = requests.len();
                requests.push(request.clone());
                ordinal
            };
            if execute_generate && ordinal == 0 {
                let platform_name = request["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(|tool| {
                        tool["name"]
                            .as_str()
                            .filter(|name| *name == "StraviaGenerate")
                    })
                    .expect("Media Generation tool in parent request");
                let mut response = response_resource(
                    "resp_generate_call",
                    vec![json!({
                        "type": "function_call",
                        "id": "fc_generate",
                        "call_id": "call_generate",
                        "name": platform_name,
                        "arguments": json!({
                            "type": "image",
                            "input": {
                                "prompt": "A blue square",
                                "aspect_ratio": "16:9",
                                "resolution": "4K"
                            }
                        }).to_string(),
                        "status": "completed"
                    })],
                );
                for index in 1..image_calls {
                    let mut call = response["output"][0].clone();
                    call["id"] = json!(format!("fc_generate_{index}"));
                    call["call_id"] = json!(format!("call_generate_{index}"));
                    response["output"].as_array_mut().unwrap().push(call);
                }
                return axum::Json(response);
            }
            axum::Json(response_resource(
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
    let generation = move |axum::Json(request): axum::Json<Value>| {
        let observed_generation = Arc::clone(&observed_generation);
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
            let stream = image_generation_sse(image_usage);
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                stream,
            )
                .into_response()
        }
    };

    let app = axum::Router::new()
        .route("/v1/responses", axum::routing::post(parent))
        .route("/responses", axum::routing::post(generation));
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
    crate::plugin::test_support::install_distributed_vendor(&gateway, "openai-codex")
        .await
        .expect("Codex vendor plugin");
    let parent_route_id = configure_route_with_protocol(
        &gateway,
        PARENT_MODEL,
        &[format!("{base_url}/v1")],
        "custom",
        "open-responses",
    )
    .await;

    let generation_provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Local Codex image fixture".into(),
            vendor: Some("openai-codex".into()),
            protocol: "open-responses".into(),
            base_url: base_url.clone(),
            preset_key: Some("openai".into()),
            channel: Some("codex".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            proxy_mode: "none".into(),
        })
        .await
        .expect("local Codex Provider");
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &generation_provider.id,
            UpsertOAuthCredential {
                driver_key: "openai-codex".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "local-test-not-a-production-credential".into(),
                resource_url: Some(base_url),
                ..Default::default()
            },
        )
        .await
        .expect("local Codex credential");
    gateway
        .admin()
        .create_manual_provider_model(
            &generation_provider.id,
            "gpt-5.4",
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": "gpt-5.4",
                    "name": "Local GPT",
                    "attachment": true,
                    "tool_call": true,
                    "capabilities": ["media_image"],
                    "modalities": {"input": ["text", "image"], "output": ["text", "image"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("local Codex model");
    let generation_route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: crate::db::models::RoutePurpose::ImageGeneration,
            model_id: "local-image-generation".into(),
            display_name: Some("Local image generation".into()),
            balance: None,
            targets: vec![CreateTarget {
                provider_id: generation_provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-5.4".into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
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
                route_id: Some(generation_route.model_id.into()),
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
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled,
            transparent_injections: if media_generation_selected {
                crate::db::models::TransparentInjectionSet::from_items([
                    crate::db::models::TransparentInjection::MediaGeneration,
                ])
            } else {
                Default::default()
            },
            allow_all_models: None,
            model_ids: vec![parent_route_id],
            spend_limit: None,
        })
        .await
        .expect("Media Generation HTTP API key");
    let headers = bearer_headers(&key.token);

    GenerationHttpFixture {
        gateway,
        _directory: directory,
        headers,
        key_id: key.id,
        parent_requests,
        generation_requests,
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
    media_generation_selected: bool,
) {
    fixture
        .gateway
        .admin()
        .update_api_key(
            &fixture.key_id,
            UpdateApiKey {
                key: None,
                name: None,
                rpm_limit: None,
                is_enabled: None,
                mcp_access_enabled: None,
                transparent_injection_enabled: Some(transparent_injection_enabled),
                transparent_injections: Some(if media_generation_selected {
                    crate::db::models::TransparentInjectionSet::from_items([
                        crate::db::models::TransparentInjection::MediaGeneration,
                    ])
                } else {
                    Default::default()
                }),
                expires_at: None,
                allow_all_models: None,
                model_ids: None,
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
async fn response_usage_includes_confirmed_image_generation_and_both_parent_rounds() {
    let fixture = generation_http_fixture_with_usage(
        true,
        true,
        false,
        false,
        1,
        false,
        ImageUsage::Complete,
    )
    .await;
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

#[tokio::test]
async fn response_usage_counts_parallel_image_calls_after_retry_without_inventing_unknown() {
    for image_usage in [
        ImageUsage::Complete,
        ImageUsage::RequiredOnly,
        ImageUsage::Unknown,
    ] {
        let fixture =
            generation_http_fixture_with_usage(true, true, false, false, 2, true, image_usage)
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
        let fixture =
            generation_http_fixture_with_usage(true, true, false, false, 2, true, image_usage)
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
    let fixture = generation_http_fixture(true, true, false, false).await;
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
    let schema = jsonschema::validator_for(&exposed["parameters"]).unwrap();
    assert!(schema.is_valid(&json!({"type":"image","input":{"prompt":"A square"}})));
    assert!(schema.is_valid(&json!({"type":"image","input":{
        "prompt":"Edit image 1","aspect_ratio":"16:9","resolution":"4K",
        "reference_images":["https://example.com/image.png"]
    }})));
    assert!(!schema.is_valid(&json!({"type":"image","input":{"prompt":"A square","seed":42}})));
    let generated_result = parent_requests[1]["input"]
        .as_array()
        .and_then(|items| {
            items.iter().find(|item| {
                item["type"] == "function_call_output" && item["call_id"] == "call_generate"
            })
        })
        .and_then(|item| item["output"].as_str())
        .and_then(|output| serde_json::from_str::<Value>(output).ok())
        .expect("generated function output");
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
    assert_eq!(
        generation_requests[0]["tool_choice"],
        json!({"type": "image_generation"})
    );
    assert_eq!(generation_requests[0]["tools"][0]["action"], "generate");
    assert_eq!(generation_requests[0]["tools"][0]["size"], "1536x1024");
}

#[tokio::test]
async fn disabled_generation_rejects_explicit_use_without_automatic_exposure() {
    let fixture = generation_http_fixture(false, false, true, true).await;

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
async fn transparent_exposure_requires_both_switches_and_preserves_fixed_client_tools() {
    let fixture = generation_http_fixture(false, true, false, true).await;

    let (status, body) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "input": "Total switch is off."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    set_generation_injection(&fixture, true, false).await;
    let (status, body) = post_responses(
        &fixture,
        json!({"model": PARENT_MODEL, "input": "Capability switch is off."}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    set_generation_injection(&fixture, true, true).await;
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
    assert_eq!(platform["parameters"]["required"], json!(["type", "input"]));
}
