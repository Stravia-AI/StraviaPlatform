use super::*;
use stravia_admin::GatewayAdminExt;

use stravia_core::auth::types::{
    AuthSessionCandidate, OAuthCallbackMode, OAuthSessionStartOptions,
};

use stravia_core::db::models::{CreateProviderRecord, UpsertOAuthCredential};

use stravia_core::storage::MemoryStorage;

fn proto_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return out;
        }
    }
}

fn proto_key(field: u32, wire: u8) -> Vec<u8> {
    proto_varint(((field as u64) << 3) | u64::from(wire))
}

fn proto_len(field: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = proto_key(field, 2);
    out.extend(proto_varint(bytes.len() as u64));
    out.extend_from_slice(bytes);
    out
}

fn proto_string(field: u32, value: &str) -> Vec<u8> {
    proto_len(field, value.as_bytes())
}

fn proto_u64(field: u32, value: u64) -> Vec<u8> {
    let mut out = proto_key(field, 0);
    out.extend(proto_varint(value));
    out
}

fn proto_f64(field: u32, price: f64) -> Vec<u8> {
    let mut out = proto_key(field, 1);
    out.extend_from_slice(&price.to_le_bytes());
    out
}

fn devin_model_entry(selector: &str, label: &str, alias: &str, router: bool) -> Vec<u8> {
    let mut info = Vec::new();
    info.extend(proto_string(23, alias));
    if selector.ends_with("medium") {
        info.extend(proto_string(20, "opus48"));
    }
    if router {
        info.extend(proto_u64(25, 1));
    }
    let mut entry = Vec::new();
    entry.extend(proto_string(1, label));
    entry.extend(proto_u64(5, 1));
    entry.extend(proto_u64(10, 3));
    entry.extend(proto_u64(18, 200_000));
    entry.extend(proto_string(22, selector));
    entry.extend(proto_len(23, &info));
    for (component, price) in [("Input", 5.0), ("Cached input", 0.5), ("Output", 25.0)] {
        let mut row = proto_string(1, component);
        row.extend(proto_f64(2, price));
        entry.extend(proto_len(32, &row));
    }
    entry
}

fn devin_catalog_fixture() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(proto_len(
        1,
        &devin_model_entry(
            "claude-opus-4.8-medium",
            "Claude Opus 4.8 Medium",
            "claude-opus-4.8",
            true,
        ),
    ));
    out.extend(proto_len(
        1,
        &devin_model_entry(
            "claude-opus-4.8-high",
            "Claude Opus 4.8 High",
            "claude-opus-4.8",
            false,
        ),
    ));
    out
}

fn devin_assignment_fixture() -> Vec<u8> {
    let mut assignment = Vec::new();
    assignment.extend(proto_string(1, "assignment-jwt"));
    assignment.extend(proto_string(2, "resolved-model-uid"));
    proto_len(1, &assignment)
}

fn connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![flags];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn devin_chat_fixture() -> Vec<u8> {
    let mut metadata = Vec::new();
    metadata.extend(proto_u64(2, 13));
    metadata.extend(proto_u64(3, 5));
    metadata.extend(proto_string(9, "resolved-model-uid"));
    let mut payload = Vec::new();
    payload.extend(proto_string(3, "devin answer"));
    payload.extend(proto_len(7, &metadata));
    payload.extend(proto_u64(5, 2));
    let mut out = Vec::new();
    // 同时覆盖重复标识去重与宿主独立接收超过旧上限的有效元数据更新。
    for index in 0..64 {
        let model = proto_string(9, &format!("resolved-model-{index}"));
        let frame = connect_frame(0, &proto_len(7, &model));
        for _ in 0..4 {
            out.extend_from_slice(&frame);
        }
    }
    out.extend(connect_frame(0, &payload));
    out.extend(connect_frame(2, b"{}"));
    out
}

#[tokio::test]
async fn manually_installed_devin_discovers_families_assigns_a_router_and_streams_real_protobuf()
-> anyhow::Result<()> {
    // These independent requests have no scoped transport affinity: each needs
    // its own cascade-bound assignment, even when the user text is identical.
    let (base_url, server) = local_upstream(7, |request| {
        if request.path.ends_with("/GetCliModelConfigs") {
            MockResponse::bytes("application/proto", devin_catalog_fixture())
        } else if request.path.ends_with("/AssignModel") {
            MockResponse::bytes("application/proto", devin_assignment_fixture())
        } else if request.path.ends_with("/GetChatMessage") {
            MockResponse::bytes("application/connect+proto", devin_chat_fixture())
        } else {
            MockResponse {
                status: "404 Not Found",
                content_type: "application/json",
                body: br#"{"error":"unexpected Devin path"}"#.to_vec(),
            }
        }
    })
    .await?;
    let (_directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    // 授权码兑换只发往固定的 server.codeium.com；这里不经过真实登录，直接写入已授权的凭据。
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Devin contract provider".into(),
            vendor: Some("devin".into()),
            protocol: "devin-connect".into(),
            base_url,
            preset_key: None,
            channel: Some("devin".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "devin".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "devin-test-token".into(),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    let summary = gateway.admin().sync_provider_models(&provider.id).await?;
    assert!(summary.added >= 1);
    let models = gateway.admin().list_provider_models(&provider.id).await?;
    assert!(
        models
            .models
            .iter()
            .any(|model| model.id == "claude-opus-4.8")
    );
    let family = gateway
        .admin()
        .get_provider_model(&provider.id, "claude-opus-4.8")
        .await?;
    assert_eq!(family.metadata.family.as_deref(), Some("claude-opus-4.8"));
    assert_eq!(
        family.metadata.extensions["selector"],
        "claude-opus-4.8-medium"
    );
    assert_eq!(
        family.metadata.extensions["devin"]["routers"],
        json!(["claude-opus-4.8-medium"])
    );
    assert_eq!(family.metadata.extensions["upstream_provider"], "anthropic");
    assert_eq!(family.metadata.extensions["context_window"], 200_000);
    // 渠道协议报价优先于目录与官方参考价，按美元／百万 Token 原样进入标准 cost。
    let cost = family.metadata.cost.as_ref().expect("Devin quote");
    assert_eq!(cost.prices.input, Some(rust_decimal::Decimal::from(5)));
    assert_eq!(cost.prices.output, Some(rust_decimal::Decimal::from(25)));
    assert_eq!(
        cost.prices.cache_read,
        Some(rust_decimal::Decimal::new(5, 1))
    );
    let modalities = family.metadata.modalities.as_ref().unwrap();
    assert_eq!(modalities.input, ["text", "image"]);
    assert_eq!(modalities.output, ["text"]);
    assert_eq!(
        serde_json::to_value(&family.metadata.reasoning_efforts)?,
        json!(["medium", "high"])
    );

    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "devin-contract-route".into(),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "claude-opus-4.8".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Devin contract project".into(),
            model_ids: vec![route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Devin contract key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?;
    let request = json!({
        "model": route.model_id,
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}],
        "tool_choice": "required",
        "parallel_tool_calls": false,
        "seed": 7,
        "presence_penalty": 0.5,
        "frequency_penalty": 0.5,
        "stop": ["END"],
        "response_format": {"type": "json_object"},
        "n": 2,
        "logprobs": true,
        "top_logprobs": 2,
        "logit_bias": {"1": 1},
        "prediction": {"type": "content", "content": "draft"},
        "prompt_cache_retention": "24h",
        "verbosity": "low"
    });
    let response = stravia_core::proxy::server::create_router(gateway.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", key.token))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "model": route.model_id,
                    "stream": false,
                    "input": [
                        {"role": "user", "content": "hello"},
                        {"type": "compaction", "encrypted_content": "opaque-compaction-state"}
                    ]
                }))?))?,
        )
        .await?;
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "devin answer");
    // Metadata provides known token totals without a UsageStats breakdown;
    // Responses fills required cached/reasoning details with 0.
    assert_eq!(
        body["usage"],
        json!({
            "input_tokens": 13,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 5,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 18
        })
    );
    let (status, response) = chat(gateway.clone(), &key.token, request).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["choices"][0]["message"]["content"], "devin answer");
    assert_eq!(
        response["usage"],
        json!({"prompt_tokens": 13, "completion_tokens": 5, "total_tokens": 18})
    );

    let response = stravia_core::proxy::server::create_router(gateway)
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {}", key.token))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({
                    "model": route.model_id,
                    "input": "hello",
                    "stream": false,
                    "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
                    "tool_choice": {
                        "type": "allowed_tools",
                        "mode": "required",
                        "tools": [{"type": "function", "name": "lookup"}]
                    },
                    "parallel_tool_calls": true,
                    "max_tool_calls": 1,
                    "truncation": "auto",
                    "context_management": [{"type": "compaction", "compact_threshold": 2000}],
                    "text": {"format": {"type": "json_schema", "name": "answer", "schema": {"type": "object"}}}
                }))?))?,
        )
        .await?;
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024 * 1024).await?)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["output"][0]["content"][0]["text"], "devin answer");
    assert_eq!(
        body["usage"],
        json!({
            "input_tokens": 13,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 5,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 18
        })
    );

    let requests = server.await??;
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.rsplit('/').next().unwrap())
            .collect::<Vec<_>>(),
        [
            "GetCliModelConfigs",
            "AssignModel",
            "GetChatMessage",
            "AssignModel",
            "GetChatMessage",
            "AssignModel",
            "GetChatMessage",
        ]
    );
    let mut cascades = Vec::new();
    let (pairs, rest) = requests[1..].as_chunks::<2>();
    assert!(rest.is_empty(), "unpaired Devin request");
    for [assignment, inference] in pairs {
        // AssignModel ends with field #3 (a 36-byte cascade UUID); the same
        // identity must be carried in GetChatMessage field #16.
        assert!(assignment.body.len() >= 38, "missing AssignModel cascade");
        let cascade = std::str::from_utf8(&assignment.body[assignment.body.len() - 36..])?;
        assert!(assignment.body.ends_with(&proto_string(3, cascade)));
        assert!(
            !cascades.contains(&cascade),
            "independent requests must not reuse a native cascade"
        );
        cascades.push(cascade);
        let cascade_field = proto_string(16, cascade);
        assert!(
            inference
                .body
                .windows(cascade_field.len())
                .any(|window| window == cascade_field),
            "each inference must use its own AssignModel cascade"
        );
        let jwt_field = proto_string(26, "assignment-jwt");
        assert!(
            inference
                .body
                .windows(jwt_field.len())
                .any(|window| window == jwt_field),
            "each inference must carry the assignment JWT"
        );
    }
    for request in requests
        .iter()
        .filter(|request| request.path.ends_with("/GetChatMessage"))
    {
        assert!(
            request
                .body
                .windows(b"hello".len())
                .any(|window| window == b"hello"),
            "omission must preserve the original user text"
        );
        assert!(
            !request
                .body
                .windows(b"opaque-compaction-state".len())
                .any(|window| window == b"opaque-compaction-state"),
            "unsupported compaction state must not be sent upstream"
        );
    }
    let catalog = requests
        .iter()
        .find(|request| request.path.ends_with("/GetCliModelConfigs"))
        .expect("catalog request");
    let assign = requests
        .iter()
        .find(|request| request.path.ends_with("/AssignModel"))
        .expect("AssignModel request");
    let chat = requests
        .iter()
        .find(|request| request.path.ends_with("/GetChatMessage"))
        .expect("GetChatMessage request");
    assert_eq!(
        catalog.headers.get("content-type").map(String::as_str),
        Some("application/proto")
    );
    assert!(
        catalog
            .body
            .windows("devin-test-token".len())
            .any(|window| window == b"devin-test-token")
    );
    assert!(
        assign
            .body
            .windows("claude-opus-4.8-medium".len())
            .any(|window| window == b"claude-opus-4.8-medium")
    );
    assert!(
        chat.body
            .windows("resolved-model-uid".len())
            .any(|window| window == b"resolved-model-uid")
    );
    assert!(
        chat.body
            .windows("assignment-jwt".len())
            .any(|window| window == b"assignment-jwt")
    );
    Ok(())
}

struct ParsedDevinRequest {
    compressed: bool,
    images: Vec<(String, Vec<u8>)>,
    assistant_thoughts: Vec<String>,
}

fn parse_devin_request(body: &[u8]) -> anyhow::Result<ParsedDevinRequest> {
    use base64::Engine as _;
    use std::io::Read as _;

    anyhow::ensure!(body.len() >= 5, "Connect frame shorter than 5 bytes");
    let flags = body[0];
    let declared_len = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
    let payload = &body[5..];
    anyhow::ensure!(
        declared_len == payload.len(),
        "Connect frame length mismatch: header={declared_len}, actual={}",
        payload.len()
    );
    let compressed = (flags & 0x01) != 0;
    let proto_bytes = if compressed {
        let mut decoder = flate2::read::GzDecoder::new(payload);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        out
    } else {
        payload.to_vec()
    };

    fn read_varint(buf: &[u8], pos: &mut usize) -> anyhow::Result<u64> {
        let mut shift = 0u32;
        let mut val = 0u64;
        loop {
            let byte = *buf
                .get(*pos)
                .ok_or_else(|| anyhow::anyhow!("truncated protobuf varint"))?;
            *pos += 1;
            val |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
            anyhow::ensure!(shift < 64, "protobuf varint overflow");
        }
    }

    fn parse_fields(buf: &[u8]) -> anyhow::Result<Vec<(u32, u8, &[u8])>> {
        let mut out: Vec<(u32, u8, &[u8])> = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let tag = read_varint(buf, &mut pos)?;
            let number = (tag >> 3) as u32;
            let wire = (tag & 0x07) as u8;
            anyhow::ensure!(number > 0, "invalid protobuf field 0");
            match wire {
                0 => {
                    let start = pos;
                    read_varint(buf, &mut pos)?;
                    out.push((number, wire, &buf[start..pos]));
                }
                1 => {
                    anyhow::ensure!(pos + 8 <= buf.len(), "truncated fixed64");
                    pos += 8;
                    out.push((number, wire, &[]));
                }
                2 => {
                    let len = usize::try_from(read_varint(buf, &mut pos)?)?;
                    let slice = buf
                        .get(pos..pos + len)
                        .ok_or_else(|| anyhow::anyhow!("truncated length-delimited field"))?;
                    pos += len;
                    out.push((number, wire, slice));
                }
                5 => {
                    anyhow::ensure!(pos + 4 <= buf.len(), "truncated fixed32");
                    pos += 4;
                    out.push((number, wire, &[]));
                }
                other => anyhow::bail!("unsupported wire type {other}"),
            }
        }
        Ok(out)
    }

    let mut images = Vec::new();
    let mut assistant_thoughts = Vec::new();
    for (num, wire, bytes) in parse_fields(&proto_bytes)? {
        if num == 3 && wire == 2 {
            let message = parse_fields(bytes)?;
            // ChatMessagePrompt #2 is the source enum (2 = assistant).
            let assistant = message.contains(&(2, 0, &[2][..]));
            for (mnum, mwire, mbytes) in message {
                if mnum == 11 && mwire == 2 {
                    anyhow::ensure!(assistant, "unexpected thinking on a non-assistant message");
                    assistant_thoughts.push(std::str::from_utf8(mbytes)?.to_owned());
                }
                if mnum == 10 && mwire == 2 {
                    let mut b64 = None;
                    let mut mime = None;
                    for (inum, iwire, ibytes) in parse_fields(mbytes)? {
                        if inum == 1 && iwire == 2 {
                            b64 = Some(std::str::from_utf8(ibytes)?.to_owned());
                        } else if inum == 2 && iwire == 2 {
                            mime = Some(std::str::from_utf8(ibytes)?.to_owned());
                        }
                    }
                    let b64 = b64.ok_or_else(|| anyhow::anyhow!("ImageData missing #1 base64"))?;
                    anyhow::ensure!(
                        !b64.starts_with("stravia_b64_"),
                        "unexpanded deferred media token leaked into protobuf: {b64}"
                    );
                    let decoded = base64::engine::general_purpose::STANDARD.decode(&b64)?;
                    images.push((mime.unwrap_or_default(), decoded));
                }
            }
        }
    }
    Ok(ParsedDevinRequest {
        compressed,
        images,
        assistant_thoughts,
    })
}

async fn devin_mock_route(
    base_url: String,
) -> anyhow::Result<(tempfile::TempDir, Gateway, String, String)> {
    let (directory, gateway) = gateway().await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    let provider = gateway
        .storage
        .providers()
        .create(CreateProviderRecord {
            name: "Devin mock provider".into(),
            vendor: Some("devin".into()),
            protocol: "devin-connect".into(),
            base_url,
            preset_key: None,
            channel: Some("devin".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".to_string(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            UpsertOAuthCredential {
                driver_key: "devin".into(),
                scheme: "oauth_auth_code_pkce".into(),
                access_token: "devin-test-token".into(),
                ..UpsertOAuthCredential::default()
            },
        )
        .await?;
    gateway.admin().sync_provider_models(&provider.id).await?;
    let route = gateway
        .admin()
        .create_model(CreateRoute {
            purpose: stravia_core::db::models::RoutePurpose::Inference,
            model_id: "devin-mock-route".into(),
            display_name: None,
            balance: None,
            targets: vec![stravia_core::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "claude-opus-4.8".into(),
                enabled: true,
                priority: None,
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: Vec::new(),
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;
    let project = gateway
        .admin()
        .create_project(stravia_core::db::models::CreateProject {
            name: "Devin mock project".into(),
            model_ids: vec![route.id.clone().into()],
            ..Default::default()
        })
        .await?;
    let key = gateway
        .admin()
        .create_api_key(CreateApiKey {
            key: None,
            name: "Devin mock key".into(),
            project_id: Some(project.id),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: false,
            spend_limit: None,
            spend_reset_policy: None,
        })
        .await?;
    Ok((directory, gateway, route.model_id.into(), key.token))
}

#[tokio::test]
async fn devin_reasoning_fork_replays_only_the_selected_branch() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let turn = AtomicUsize::new(0);
    let (base_url, server) = local_upstream(5, move |request| {
        if request.path.ends_with("/GetCliModelConfigs") {
            return MockResponse::bytes("application/proto", devin_catalog_fixture());
        }
        assert!(
            request.path.ends_with("/GetChatMessage"),
            "{}",
            request.path
        );
        let index = turn.fetch_add(1, Ordering::Relaxed);
        let mut out = connect_frame(0, &proto_string(9, &format!("thought-{index}")));
        out.extend(connect_frame(
            0,
            &proto_string(3, &format!("reply-{index}")),
        ));
        out.extend(connect_frame(0, &proto_u64(5, 2)));
        out.extend(connect_frame(2, b"{}"));
        MockResponse::bytes("application/connect+proto", out)
    })
    .await?;
    let (_directory, gateway, model, token) = devin_mock_route(base_url).await?;
    // Chat replays full histories. Branch from the delivered first reply, then
    // resume the parent after the fork has already received its own answer.
    let mut parent = Vec::new();
    for (index, prompt) in ["checkpoint", "parent-only", "child-only", "parent-resume"]
        .into_iter()
        .enumerate()
    {
        let mut fork;
        let history = if index == 2 {
            fork = parent[..2].to_vec();
            &mut fork
        } else {
            &mut parent
        };
        history.push(json!({"role":"user", "content":prompt}));
        let (status, response) = chat(
            gateway.clone(),
            &token,
            json!({"model":model, "reasoning_effort":"high", "messages":history}),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{response}");
        let message = &response["choices"][0]["message"];
        // Chat 在可见文本外附加历史引用；原样回传，下一轮在 protobuf 边界验证还原结果。
        for (field, prefix) in [("reasoning_content", "thought"), ("content", "reply")] {
            let text = message[field].as_str().expect("Chat text");
            assert!(
                text.contains(&format!("{prefix}-{index}")),
                "{field}: {text}"
            );
        }
        history.push(message.clone());
    }

    let requests = server.await??;
    let expected_thoughts: [&[&str]; 4] = [
        &[],
        &["thought-0"],
        &["thought-0"],
        &["thought-0", "thought-1"],
    ];
    for (index, request) in requests[1..].iter().enumerate() {
        let parsed = parse_devin_request(&request.body)?;
        assert_eq!(parsed.assistant_thoughts, expected_thoughts[index]);
        let has = |text: &str| {
            request
                .body
                .windows(text.len())
                .any(|bytes| bytes == text.as_bytes())
        };
        assert!(has("claude-opus-4.8-high"));
        assert!(has("checkpoint"));
        assert_eq!(has("reply-0"), index > 0);
        assert_eq!(has("parent-only"), matches!(index, 1 | 3));
        assert_eq!(has("reply-1"), index == 3);
        assert_eq!(has("child-only"), index == 2);
        assert_eq!(has("parent-resume"), index == 3);
        assert!(!has("reply-2") && !has("thought-2"));
        if index == 2 {
            assert!(!has("thought-1"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn manually_installed_devin_sends_valid_connect_protobuf_images_uncompressed_and_gzipped()
-> anyhow::Result<()> {
    use base64::Engine as _;

    // 1x1 PNG (< 8 KiB -> uncompressed Connect frame) and 10 KiB synthetic PNG payload
    // (>= 8 KiB -> gzip-compressed Connect frame).
    let small_png: Vec<u8> = vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let mut large_png = small_png.clone();
    large_png.extend((0..10_000usize).map(|i| (i.wrapping_mul(31) & 0xff) as u8));
    let small_data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&small_png)
    );
    let large_data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&large_png)
    );

    let (base_url, server) = local_upstream(5, |request| {
        if request.path.ends_with("/GetCliModelConfigs") {
            MockResponse::bytes("application/proto", devin_catalog_fixture())
        } else if request.path.ends_with("/AssignModel") {
            MockResponse::bytes("application/proto", devin_assignment_fixture())
        } else if request.path.ends_with("/GetChatMessage") {
            match parse_devin_request(&request.body) {
                Ok(_) => MockResponse::bytes("application/connect+proto", devin_chat_fixture()),
                Err(error) => MockResponse {
                    status: "400 Bad Request",
                    content_type: "application/json",
                    body: serde_json::to_vec(&json!({ "error": error.to_string() })).unwrap(),
                },
            }
        } else {
            MockResponse {
                status: "404 Not Found",
                content_type: "application/json",
                body: br#"{"error":"unexpected Devin path"}"#.to_vec(),
            }
        }
    })
    .await?;

    let (_directory, gateway, model, token) = devin_mock_route(base_url).await?;
    for data_url in [&small_data_url, &large_data_url] {
        let (status, response) = chat(
            gateway.clone(),
            &token,
            json!({
                "model": model,
                "stream": false,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "describe image"},
                        {"type": "image_url", "image_url": {"url": data_url}}
                    ]
                }]
            }),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["choices"][0]["message"]["content"], "devin answer");
    }

    let requests = server.await??;
    let chat_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.path.ends_with("/GetChatMessage"))
        .collect();
    assert_eq!(chat_requests.len(), 2);

    let small = parse_devin_request(&chat_requests[0].body)?;
    assert!(
        !small.compressed,
        "small image frame should stay uncompressed"
    );
    assert_eq!(small.images, vec![("image/png".to_string(), small_png)]);

    let large = parse_devin_request(&chat_requests[1].body)?;
    assert!(
        large.compressed,
        "large image frame (>= 8KiB) should be gzip-compressed"
    );
    assert_eq!(large.images, vec![("image/png".to_string(), large_png)]);
    Ok(())
}

#[tokio::test]
async fn devin_oauth_start_is_owned_by_the_manually_installed_component_without_contacting_production()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::from_storage(
        GatewayConfig {
            data_dir: directory.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(MemoryStorage::new(Vec::new(), Vec::new(), Vec::new())),
    )
    .await?;
    install_distributed_vendor_plugin(&gateway, "devin").await?;
    let started = gateway
        .admin()
        .init_oauth_session(
            AuthSessionCandidate {
                vendor_id: "devin".into(),
                channel: "devin".into(),
                provider_id: None,
                base_url: "http://127.0.0.1:9".into(),
                protocol: Some("devin-connect".into()),
                options: Default::default(),
                credentials: Default::default(),
                proxy_mode: "none".to_string(),
            },
            OAuthSessionStartOptions {
                callback_mode: OAuthCallbackMode::Manual,
                redirect_uri: "http://127.0.0.1/callback".into(),
                listener_port: None,
                fallback_reason: Some("contract test uses manual callback capture".into()),
            },
        )
        .await?;
    assert_eq!(started.vendor_id, "devin");
    assert_eq!(started.channel, "devin");
    assert_eq!(started.redirect_uri, "http://127.0.0.1/callback");
    let auth_url = started.auth_url.expect("Devin authorization URL");
    assert!(auth_url.starts_with("https://app.devin.ai/auth/cli/continue?"));
    assert!(auth_url.contains("state="));
    assert!(auth_url.contains("code_challenge="));
    gateway
        .admin()
        .cancel_oauth_session(&started.session_id)
        .await?;
    Ok(())
}
