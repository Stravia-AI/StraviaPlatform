use super::*;

fn assert_ordered_head_matches_fixture(head: &str, fixture: &Value) {
    let actual: Vec<_> = head
        .lines()
        .skip(1)
        .filter(|line| !line.is_empty())
        .map(|line| line.split_once(": ").expect("HTTP field"))
        .collect();
    let expected = fixture["h1"]["headers"]
        .as_array()
        .expect("ordered captured HTTP fields");
    assert_eq!(actual.len(), expected.len(), "{head}");
    for ((name, value), field) in actual.iter().zip(expected) {
        assert_eq!(*name, field["name"].as_str().unwrap(), "{head}");
        let expected_value = field["value"].as_str().unwrap();
        if expected_value != "<redacted>" {
            assert_eq!(*value, expected_value, "field {name}");
        }
    }
}

#[tokio::test]
async fn opencode_real_wasm_inference_matches_interactive_tls_and_http() -> anyhow::Result<()> {
    let sse = concat!(
        "data: {\"id\":\"local-cli\",\"object\":\"chat.completion.chunk\",\"model\":\"big-pickle\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"local CLI answer\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"local-cli\",\"object\":\"chat.completion.chunk\",\"model\":\"big-pickle\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    );
    let (server, capture) = h1_capture_server(
        "opencode.ai",
        LocalResponse {
            status: "200 OK",
            content_type: "text/event-stream",
            body: sse.as_bytes().to_vec(),
            release: None,
        },
    )
    .await?;
    let (_directory, gateway) = inference_gateway(&server, "opencode-free").await?;
    let provider = create_vendor_provider(
        &gateway,
        "interactive OpenCode",
        "opencode-free",
        "default",
        "openai-compatible/chat-completions/v1",
        "https://opencode.ai/inference/openai/v1",
        ProviderCredentialInput::None,
    )
    .await?;
    let key = route_key(&gateway, &provider.id, "big-pickle", "opencode-interactive").await?;
    let response = with_real_time_limit(stravia_core::proxy::server::create_router(gateway).oneshot(
        Request::post("/v1/responses").header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json").body(Body::from(json!({
                "model":"opencode-interactive", "input":"Reply with local CLI answer", "max_output_tokens":32000, "stream":true
            }).to_string()))?,
    )).await??;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    anyhow::ensure!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("local CLI answer"));
    let captured = with_real_time_limit(capture).await??;
    let fixture = include_str!(
        "../../../../stravia-vendor-opencode-free/tests/fixtures/opencode-interactive.json"
    );
    stravia_core::plugin::network::shape::tests::assert_wire_server_name(
        &captured.hello,
        "opencode.ai",
    );
    stravia_core::plugin::network::shape::tests::assert_wire_matches_fixture(
        "bun-1-4-4",
        &captured.hello,
        fixture,
        false,
    );
    let expected: Value = serde_json::from_str(fixture)?;
    assert_ordered_head_matches_fixture(&captured.head, &expected);
    assert!(
        captured
            .head
            .starts_with("POST /inference/openai/v1/chat/completions HTTP/1.1\r\n")
    );
    let request: Value =
        serde_json::from_reader(flate2::read::GzDecoder::new(captured.body.as_slice()))?;
    for field in ["model", "stream", "stream_options", "max_completion_tokens"] {
        assert_eq!(request[field], expected["request"][field], "{field}");
    }
    assert!(request.get("tool_choice").is_none(), "{request}");
    assert!(request.get("max_tokens").is_none(), "{request}");
    assert_eq!(request["messages"][0]["role"], "system");
    assert!(
        request["messages"][0]["content"]
            .as_str()
            .is_some_and(|text| text.starts_with("<env>Working directory:</env>")),
        "{request}"
    );
    with_real_time_limit(server.task).await???;
    Ok(())
}
