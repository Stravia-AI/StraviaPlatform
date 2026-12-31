use super::*;
use stravia_admin::GatewayAdminExt;

use crate::vendor_observation::{
    finished_observation, observation_bundle_records, wire_payload_bytes,
};

#[tokio::test]
async fn command_code_discovery_returns_subscription_models_with_native_efforts()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(3, |request| {
        MockResponse::json(match request.path.as_str() {
            "/v1/whoami" => json!({"org":{"id":"org-local"}}),
            "/v1/billing/subscriptions?orgId=org-local" => {
                assert_eq!(request.headers.get("x-cli-surface").map(String::as_str), Some("cli"));
                json!({"success":true,"data":{"planId":"individual-go","status":"active"}})
            }
            "/provider/v1/models?view=client" => {
                assert!(!request.headers.contains_key("authorization"));
                assert_eq!(request.headers.get("user-agent").map(String::as_str), Some("node"));
                json!({"schemaVersion":1,"data":[
                {
                    "id":"deepseek/deepseek-v4.1-flash",
                    "name":"DeepSeek V4.1 Flash (latest)",
                    "category":"opensource",
                    "minimumPlan":"individual-go",
                    "context_length":1000000,
                    "inputModalities":["text","image"],
                    "reasoningEfforts":["off","low","high","max"]
                },
                {"id":"claude-sonnet-5-5","category":"opensource","minimumPlan":"individual-goat"},
                {"id":"claude-opus-5-5","category":"premium","minimumPlan":"individual-provider"}
            ]})},
            _ => json!({"data":[
                {"id":"deepseek/deepseek-v4.1-flash"},
                {"id":"claude-sonnet-5-5"},
                {"id":"claude-opus-5-5"}
            ]}),
        })
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let provider = gateway
        .admin()
        .create_provider(CreateProvider {
            name: Some("Local Command Code discovery".into()),
            source: ProviderSourceInput::Custom {
                vendor: "command-code".into(),
                channel: "default".into(),
                protocol: Some("command-code".into()),
                base_url,
                models_source: Some("catalog".into()),
                static_models: None,
            },
            credential: ProviderCredentialInput::Fields {
                values: BTreeMap::from([("apiKey".into(), json!("local-command-key"))]),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;
    let models = gateway.admin().list_provider_models(&provider.id).await?;
    assert_eq!(
        models
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["deepseek/deepseek-v4.1-flash"]
    );
    let model = gateway
        .admin()
        .get_provider_model(&provider.id, "deepseek/deepseek-v4.1-flash")
        .await?;
    assert_eq!(
        serde_json::to_value(&model.metadata.reasoning_efforts)?,
        json!(["none", "low", "high", "max"])
    );
    assert_eq!(
        model.metadata.limit.and_then(|limit| limit.context),
        Some(1000000)
    );
    let modalities = model
        .metadata
        .modalities
        .expect("declared model modalities");
    assert_eq!(modalities.input, ["text", "image"]);
    assert_eq!(modalities.output, ["text"]);
    server.await??;
    Ok(())
}

#[tokio::test]
async fn command_code_replays_unmatched_responses_reasoning_before_tool_continuation()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(3, |request| {
        if request.path == "/v1/generate" {
            MockResponse::bytes(
                "text/event-stream",
                b"{\"type\":\"text-delta\",\"text\":\"continued\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\"}\n".to_vec(),
            )
        } else {
            MockResponse::json(json!({"ok": true}))
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let (route, token) = provider_route_and_key(
        &gateway,
        "command-code-replay",
        ProviderSourceInput::Custom {
            vendor: "command-code".into(),
            channel: "default".into(),
            protocol: Some("command-code".into()),
            base_url,
            models_source: None,
            static_models: None,
        },
        "deepseek/deepseek-v4.1-flash",
        ProviderCredentialInput::Fields {
            values: BTreeMap::from([("apiKey".into(), json!("local-replay-key"))]),
        },
        Default::default(),
        json!({"id": "deepseek/deepseek-v4.1-flash", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}),
    )
    .await?;
    // 压缩或编辑后的历史没有可复用父链；可读思考仍须以原生推理进入后续工具轮的上下文。
    let request = json!({
        "model": route,
        "stream": false,
        "store": false,
        "input": [
            {"role": "user", "content": "Continue the repository investigation."},
            {"type": "reasoning",
             "summary": [{"type": "summary_text", "text": "Check the selected branch."}],
             "content": [{"type": "reasoning_text", "text": "Read its build configuration first."}],
             "encrypted_content": "foreign-reasoning-state"},
            {"type": "function_call", "call_id": "call_read", "name": "read",
             "arguments": "{\"path\":\"build.conf\"}"},
            {"type": "function_call_output", "call_id": "call_read", "output": "KERNEL_BRANCH=6.18"}
        ],
        "tools": [{"type": "function", "name": "read", "parameters": {
            "type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]
        }}]
    });
    let response = stravia_core::proxy::server::create_router(gateway)
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request)?))?,
        )
        .await?;
    let status = response.status();
    let response: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["output"][0]["content"][0]["text"], "continued");

    let requests = server.await??;
    let generated = requests
        .iter()
        .find(|request| request.path == "/v1/generate")
        .expect("continuation reached the local upstream");
    let body: Value = serde_json::from_slice(&generated.body)?;
    let messages = body["params"]["messages"].as_array().expect("messages");
    let parts = messages
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .collect::<Vec<_>>();
    for text in [
        "Check the selected branch.",
        "Read its build configuration first.",
    ] {
        assert!(
            parts
                .iter()
                .any(|part| part["type"] == "reasoning" && part["text"] == text)
        );
        assert!(
            !parts
                .iter()
                .any(|part| part["type"] == "text" && part["text"] == text)
        );
    }
    assert!(
        parts
            .iter()
            .any(|part| part["type"] == "tool-call" && part["toolCallId"] == "call_read")
    );
    assert!(parts.iter().any(|part| part["type"] == "tool-result"
        && part["toolCallId"] == "call_read"
        && part["output"]["value"] == "KERNEL_BRANCH=6.18"));
    assert!(!String::from_utf8_lossy(&generated.body).contains("foreign-reasoning-state"));
    Ok(())
}

#[tokio::test]
async fn command_code_admin_option_reaches_initialization_and_inference_headers()
-> anyhow::Result<()> {
    let (base_url, server) = local_upstream(6, |request| {
        if request.path.contains("generate") {
            // The real upstream labels its NDJSON stream `text/event-stream`.
            MockResponse::bytes(
                "text/event-stream",
                b"{\"type\":\"reasoning-delta\",\"text\":\"because\"}\n{\"type\":\"text-delta\",\"text\":\"done\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\",\"totalUsage\":{\"inputTokens\":7,\"outputTokens\":3}}\n".to_vec(),
            )
        } else {
            MockResponse::bytes(
                "application/json; charset=utf-8",
                b"{\n  \"ok\": true\n}\n".to_vec(),
            )
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "command-code").await?;
    let (route, token) = provider_route_and_key(&gateway, "command-code", ProviderSourceInput::Custom { vendor: "command-code".to_string(), channel: "default".to_string(), protocol: Some("command-code".to_string()), base_url, models_source: None, static_models: None }, "command-r-plus", ProviderCredentialInput::Fields {
        values: BTreeMap::from([("apiKey".into(), json!("command-test-key"))]),
    }, serde_json::Map::from_iter([("zdr".into(), json!(true))]), json!({"id": "command-r-plus", "name": "command-r-plus", "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]}))
    .await?;
    let provider = gateway
        .admin()
        .list_providers()
        .await?
        .into_iter()
        .find(|provider| provider.name == "command-code provider")
        .expect("Command Code provider");
    assert_eq!(provider.vendor_options, r#"{"zdr":true}"#);

    let mut observations = gateway.admin().observation_subscribe(0);
    let (status, response) = chat(
        gateway.clone(),
        &token,
        json!({"model": route, "stream": false, "messages": [{"role": "user", "content": "work"}]}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "done");
    assert!(
        response["choices"][0]["message"]["reasoning_content"]
            .as_str()
            .is_some_and(|text| text.contains("because"))
    );

    let (status, response) = chat(
        gateway.clone(),
        &token,
        json!({"model": route, "messages": [{"role": "user", "content": "work"}],
            "response_format": {"type":"json_object"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "done");

    let requests = server.await??;
    assert_eq!(requests.len(), 6);
    for path in [
        "/v1/fingerprint/record",
        "/v1/lifecycle-events",
        "/v1/generate",
    ] {
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == path)
                .count(),
            2,
            "{path}"
        );
    }
    for request in requests
        .iter()
        .filter(|request| request.path.contains("generate"))
    {
        let body: Value = serde_json::from_slice(&request.body)?;
        assert!(body["params"].get("response_format").is_none());
        assert_eq!(body["params"]["messages"][0]["content"][0]["text"], "work");
    }
    assert!(
        requests
            .iter()
            .all(|request| request.headers.get("x-cmd-zdr").map(String::as_str) == Some("1"))
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path == "/v1/fingerprint/record")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path == "/v1/lifecycle-events")
    );
    assert!(
        requests
            .iter()
            .any(|request| request.path.contains("generate"))
    );
    let (interaction_id, _) = finished_observation(&gateway, &mut observations).await?;
    let records = observation_bundle_records(&gateway, &interaction_id).await?;
    let generated_records = records
        .iter()
        .filter(|record| {
            record["direction"] == "upstream_response"
                && record["message_type"] == "body_chunk"
                && record["url"]
                    .as_str()
                    .is_some_and(|url| url.contains("generate"))
        })
        .collect::<Vec<_>>();
    assert!(
        !generated_records.is_empty(),
        "builtin Wasm response Wire is missing"
    );
    assert!(generated_records.iter().all(|record| {
        record["layer"] == "wire"
            && record["stage"].is_null()
            && record["model_turn_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && record["attempt_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
    }));
    let generated = generated_records
        .iter()
        .try_fold(Vec::new(), |mut body, record| {
            body.extend(wire_payload_bytes(record)?);
            Ok::<_, anyhow::Error>(body)
        })?;
    assert_eq!(
        generated.as_slice(),
        b"{\"type\":\"reasoning-delta\",\"text\":\"because\"}\n{\"type\":\"text-delta\",\"text\":\"done\"}\n{\"type\":\"finish\",\"finishReason\":\"stop\",\"totalUsage\":{\"inputTokens\":7,\"outputTokens\":3}}\n",
        "the actual builtin Wasm transport must retain raw NDJSON response bytes"
    );
    for path in ["/v1/fingerprint/record", "/v1/lifecycle-events"] {
        let response = records
            .iter()
            .filter(|record| {
                record["direction"] == "upstream_response"
                    && record["message_type"] == "body_chunk"
                    && record["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with(path))
            })
            .try_fold(Vec::new(), |mut body, record| {
                body.extend(wire_payload_bytes(record)?);
                Ok::<_, anyhow::Error>(body)
            })?;
        let payload: Value = serde_json::from_slice(&response)?;
        assert_eq!(payload, json!({"ok": true}), "{path}");
    }
    Ok(())
}
