use super::*;

// Construct an AWS EventStream response independently of the guest decoder.
fn event_frame(event: &str, payload: &str) -> Vec<u8> {
    let mut headers = Vec::new();
    for (name, value) in [(":message-type", "event"), (":event-type", event)] {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let mut frame = Vec::new();
    frame.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    frame.extend_from_slice(&crc32fast::hash(&frame).to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(payload.as_bytes());
    frame.extend_from_slice(&crc32fast::hash(&frame).to_be_bytes());
    frame
}

const PROFILE_ARN: &str = "arn:aws:codewhisperer:us-east-1:123456789012:profile/synthetic";

async fn kiro_route(gateway: &Gateway) -> anyhow::Result<String> {
    let provider = gateway
        .storage
        .providers()
        .create(stravia_core::db::models::CreateProviderRecord {
            name: "local Kiro".into(),
            vendor: Some("kiro".into()),
            protocol: "kiro-generate-assistant-response-oauth".into(),
            base_url: "https://runtime.us-east-1.kiro.dev".into(),
            preset_key: None,
            channel: Some("oauth".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            stravia_core::db::models::UpsertOAuthCredential {
                driver_key: "kiro".into(),
                scheme: "Bearer".into(),
                access_token: "synthetic-kiro-access".into(),
                expires_at: Some("2099-01-01T00:00:00Z".into()),
                meta: Some(json!({"profileArn": PROFILE_ARN}).to_string()),
                ..Default::default()
            },
        )
        .await?;
    route_key(gateway, &provider.id, "qwen3-coder-next", "kiro-wire").await
}

#[tokio::test]
async fn kiro_real_wasm_continues_anthropic_agent() -> anyhow::Result<()> {
    let server = local_tls_server(3, |request| {
        let input: Value = serde_json::from_slice(&request.body).unwrap();
        let current = &input["conversationState"]["currentMessage"]["userInputMessage"];
        let body = if current["userInputMessageContext"]["toolResults"].is_array() {
            [
                event_frame("assistantResponseEvent", r#"{"content":"Result received"}"#),
                event_frame("metadataEvent", r#"{"stopReason":"END_TURN"}"#),
            ].concat()
        } else {
            [
                event_frame("reasoningContentEvent", r#"{"text":"plan","signature":"signed"}"#),
                event_frame("toolUseEvent", r#"{"toolUseId":"toolu_agent","name":"Agent","input":"{\"prompt\":\"inspect\"}","stop":true}"#),
                event_frame("toolUseEvent", r#"{"toolUseId":"toolu_read","name":"Read","input":"{\"path\":\"sample\"}","stop":true}"#),
                event_frame("metadataEvent", r#"{"stopReason":"TOOL_USE"}"#),
            ].concat()
        };
        LocalResponse {
            status: "200 OK",
            content_type: "application/vnd.amazon.eventstream",
            body,
            release: None,
        }
    }).await?;
    let (_directory, gateway) = inference_gateway(&server, "kiro").await?;
    let key = kiro_route(&gateway).await?;
    let router = stravia_core::proxy::server::create_router(gateway);
    let send =
        async |path: &str, body: &Value| -> anyhow::Result<(axum::http::StatusCode, Value)> {
            let req = Request::post(path);
            let req = if path == "/v1/messages" {
                req.header("x-api-key", &key)
                    .header("anthropic-version", "2023-06-01")
            } else {
                req.header("authorization", format!("Bearer {key}"))
            };
            let response = with_real_time_limit(
                router.clone().oneshot(
                    req.header("content-type", "application/json")
                        .body(Body::from(body.to_string()))?,
                ),
            )
            .await??;
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
            Ok((status, serde_json::from_slice(&bytes)?))
        };
    let mut body = json!({
        "model":"kiro-wire", "max_tokens":4096,
        "thinking":{"type":"adaptive"},
        "messages":[{"role":"user","content":"Investigate"}],
        "tools":[
            {"name":"Agent","input_schema":{"type":"object","properties":{"prompt":{"type":"string"}}}},
            {"name":"Read","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}
        ]
    });
    let (status, first) = send("/v1/messages", &body).await?;
    assert!(status.is_success(), "{status}: {first}");
    assert_eq!(first["stop_reason"], "tool_use", "{first}");
    let calls: Vec<_> = first["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .collect();
    assert_eq!(calls.len(), 2, "{first}");
    assert_eq!(calls[0]["name"], "Agent");
    assert_eq!(calls[0]["input"], json!({"prompt":"inspect"}));
    assert_eq!(calls[1]["name"], "Read");
    assert_eq!(calls[1]["input"], json!({"path":"sample"}));
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":first["content"]}),
        json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":calls[1]["id"],"content":"read complete"},
            {"type":"tool_result","tool_use_id":calls[0]["id"],"content":[{"type":"text","text":"inspection complete"}],"cache_control":{"type":"ephemeral"}}
        ]}),
    ]);
    let (status, second) = send("/v1/messages", &body).await?;
    assert!(status.is_success(), "{status}: {second}");
    assert_eq!(second["stop_reason"], "end_turn");
    assert_eq!(second["content"][0]["text"], "Result received");
    // 不带历史标记时，让网关从客户端内容块重新构造调用，而非恢复原响应。
    body["messages"] = json!([
        {"role":"user","content":"Read one file"},
        {"role":"assistant","content":[calls[1]]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":calls[1]["id"],"content":"file content"}]}
    ]);
    let (status, replay) = send("/v1/messages", &body).await?;
    assert!(status.is_success(), "{status}: {replay}");
    assert_eq!(replay["content"][0]["text"], "Result received");
    let result = json!({"type":"tool_result","tool_use_id":calls[0]["id"],"content":"ok"});
    for (uses, results) in [
        (json!([calls[0], calls[0]]), json!([result])),
        (json!([calls[0], calls[1]]), json!([result])),
        (json!([calls[1]]), json!([result])),
        (json!([calls[0]]), json!([result, result])),
    ] {
        body["messages"] = json!([
            {"role":"user","content":"New task"},
            {"role":"assistant","content":uses},
            {"role":"user","content":results}
        ]);
        let (status, rejected) = send("/v1/messages", &body).await?;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{rejected}");
        assert_eq!(
            rejected["error"]["code"], "vendor_request_invalid",
            "{rejected}"
        );
    }
    let (status, error) = send(
        "/v1/responses",
        &json!({
            "model":"kiro-wire", "input":[{"type":"item_reference","id":"msg_missing"}]
        }),
    )
    .await?;
    assert!(status.is_client_error(), "{status}: {error}");
    assert_eq!(
        error["error"]["code"], "item_reference_not_found",
        "{error}"
    );
    let requests = with_real_time_limit(server.task).await???;
    let replayed: Value = serde_json::from_slice(&requests[2].body)?;
    assert_eq!(
        replayed["conversationState"]["history"][1]["assistantResponseMessage"]["toolUses"],
        json!([
            {"toolUseId":"toolu_read","name":"Read","input":{"path":"sample"}}
        ])
    );
    let continued: Value = serde_json::from_slice(&requests[1].body)?;
    let state = &continued["conversationState"];
    let assistant = &state["history"][1]["assistantResponseMessage"];
    assert_eq!(
        assistant["reasoningContent"],
        json!({"reasoningText":{"text":"plan","signature":"signed"}})
    );
    assert!(!continued.to_string().contains("__stravia_"));
    assert_eq!(
        state["history"][0]["userInputMessage"]["content"],
        "Investigate"
    );
    assert_eq!(
        state["history"][1]["assistantResponseMessage"]["toolUses"],
        json!([
            {"toolUseId":"toolu_agent","name":"Agent","input":{"prompt":"inspect"}},
            {"toolUseId":"toolu_read","name":"Read","input":{"path":"sample"}}
        ])
    );
    assert_eq!(
        state["currentMessage"]["userInputMessage"]["userInputMessageContext"]["toolResults"],
        json!([
            {"toolUseId":"toolu_read","status":"success","content":[{"text":"read complete"}]},
            {"toolUseId":"toolu_agent","status":"success","content":[{"text":"inspection complete"}]}
        ])
    );
    Ok(())
}

#[tokio::test]
async fn kiro_real_wasm_inference_matches_http_wire() -> anyhow::Result<()> {
    let mut body = event_frame(
        "assistantResponseEvent",
        r#"{"content":"local Kiro answer"}"#,
    );
    body.extend(event_frame("metadataEvent", r#"{"stopReason":"END_TURN"}"#));
    let (server, capture) = h1_capture_server(
        "runtime.us-east-1.kiro.dev",
        LocalResponse {
            status: "200 OK",
            content_type: "application/vnd.amazon.eventstream",
            body,
            release: None,
        },
    )
    .await?;
    let (_directory, gateway) = inference_gateway(&server, "kiro").await?;
    let key = kiro_route(&gateway).await?;
    let response = with_real_time_limit(
        stravia_core::proxy::server::create_router(gateway).oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "kiro-wire", "input": "Reply local Kiro answer",
                        "reasoning": {"summary": "auto"}, "store": false,
                        "prompt_cache_key": "synthetic-cache",
                        "tools": [{
                            "type": "function", "name": "lookup", "strict": true,
                            "parameters": {
                                "type": "object", "properties": {"store": {"type": "boolean"}},
                                "required": ["store"], "additionalProperties": false
                            }
                        }]
                    })
                    .to_string(),
                ))?,
        ),
    )
    .await??;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&body)
    );
    let result: Value = serde_json::from_slice(&body)?;
    assert!(
        result["output"].as_array().unwrap().iter().any(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"] == "local Kiro answer")
            })
        }),
        "{result}"
    );

    let captured = with_real_time_limit(capture).await??;
    stravia_core::plugin::network::shape::tests::assert_wire_server_name(
        &captured.hello,
        "runtime.us-east-1.kiro.dev",
    );
    let tui: Value = serde_json::from_str(include_str!(
        "../../../../stravia-vendor-kiro/kiro-cli-http-contract.json"
    ))?;
    let mut lines = captured.head.lines();
    assert_eq!(lines.next(), tui["requestLine"].as_str());
    let fields: Vec<_> = lines
        .filter(|line| !line.is_empty())
        .map(|line| line.split_once(": ").expect("HTTP field"))
        .collect();
    let length = captured.body.len().to_string();
    let tui_headers = tui["headers"].as_array().context("TUI headers")?;
    assert_eq!(fields.len(), tui_headers.len());
    for (&(name, value), expected) in fields.iter().zip(tui_headers) {
        assert_eq!(Some(name), expected[0].as_str());
        let expected_value = match name {
            "content-length" => &length,
            "host" => "runtime.us-east-1.kiro.dev",
            "amz-sdk-invocation-id" => {
                uuid::Uuid::parse_str(value)?;
                continue;
            }
            "Authorization" => "Bearer synthetic-kiro-access",
            _ => expected[1].as_str().context("fixed TUI field value")?,
        };
        assert_eq!(value, expected_value, "field {name}");
    }
    let request: Value = serde_json::from_slice(&captured.body)?;
    let state = &request["conversationState"];
    for (actual, expected) in [(&request, &tui["bodyKeys"]), (state, &tui["stateKeys"])] {
        let keys = actual.as_object().context("wire JSON object")?;
        let expected = expected.as_array().context("TUI JSON keys")?;
        assert_eq!(keys.len(), expected.len());
        for key in expected {
            let key = key.as_str().context("TUI JSON field name")?;
            assert!(keys.contains_key(key), "field {key}");
        }
    }
    assert_eq!(request["profileArn"], PROFILE_ARN);
    assert_eq!(request["agentMode"], tui["agentMode"]);
    assert_eq!(state["agentTaskType"], tui["agentTaskType"]);
    assert_eq!(state["chatTriggerType"], tui["chatTriggerType"]);
    assert_eq!(state["rootConversationId"], state["conversationId"]);
    let session = state["conversationId"]
        .as_str()
        .context("conversation ID")?;
    uuid::Uuid::parse_str(
        session
            .strip_prefix("sess_")
            .context("TUI session prefix")?,
    )?;
    uuid::Uuid::parse_str(
        state["agentContinuationId"]
            .as_str()
            .context("continuation ID")?,
    )?;
    let message = &state["currentMessage"]["userInputMessage"];
    assert_eq!(message["origin"], tui["origin"]);
    assert_eq!(message["modelId"], "qwen3-coder-next");
    assert_eq!(message["content"], "Reply local Kiro answer");
    assert_eq!(
        message["userInputMessageContext"]["tools"],
        json!([{
            "toolSpecification": {
                "name": "lookup", "description": "lookup",
                "inputSchema": {"json": {
                    "type": "object", "properties": {"store": {"type": "boolean"}},
                    "required": ["store"], "additionalProperties": false
                }}
            }
        }])
    );
    with_real_time_limit(server.task).await???;
    Ok(())
}
