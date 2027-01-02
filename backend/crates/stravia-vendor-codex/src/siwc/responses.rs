use super::*;
use stravia_vendor_sdk::net::{Coding, Request};

fn local_tool(tool: &Value) -> bool {
    matches!(tool["type"].as_str(), Some("function" | "custom"))
}

fn project_tools(fields: &mut serde_json::Map<String, Value>) -> Result<(), PluginError> {
    let mut choice = fields.remove("tool_choice");
    let tools = fields.get_mut("tools").and_then(Value::as_array_mut);
    let tools = match tools {
        Some(tools) => {
            // 保留命名空间以匹配历史调用；线上 SIWC 是否接纳仍待实测。
            tools.retain_mut(|tool| {
                if tool["type"] != "namespace" {
                    return local_tool(tool);
                }
                tool.get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .is_some_and(|members| {
                        members.retain(local_tool);
                        !members.is_empty()
                    })
            });
            tools.as_slice()
        }
        None => &[],
    };
    let available = |selected: &Value| {
        if !local_tool(selected) || !selected["name"].is_string() {
            return false;
        }
        let matches =
            |tool: &Value| tool["type"] == selected["type"] && tool["name"] == selected["name"];
        // 与 NamespaceToolProjection 一致：顶层优先，否则只允许唯一的同名成员。
        if tools.iter().any(matches) {
            return true;
        }
        tools
            .iter()
            .filter(|tool| tool["type"] == "namespace")
            .filter_map(|tool| tool["tools"].as_array())
            .flatten()
            .filter(|member| matches(member))
            .take(2)
            .count()
            == 1
    };
    let unavailable = || unsupported("Required tool is unavailable for Sign in with ChatGPT");
    if let Some(selected) = choice.as_mut() {
        if selected["type"] == "allowed_tools" {
            let required = selected["mode"] == "required";
            let allowed = selected["tools"].as_array_mut().ok_or_else(unavailable)?;
            allowed.retain(available);
            if allowed.is_empty() {
                if required {
                    return Err(unavailable());
                }
                // 空白名单不能退化成允许调用其他工具。
                *selected = "none".into();
            }
        } else if (selected == "required" && tools.is_empty())
            || (selected.is_object() && !available(selected))
        {
            return Err(unavailable());
        }
    }
    if let Some(choice) = choice {
        fields.insert("tool_choice".into(), choice);
    }
    Ok(())
}

fn project(body: &mut Value) -> Result<(), PluginError> {
    let fields = body
        .as_object_mut()
        .ok_or_else(|| invalid("Invalid Responses request"))?;
    fields.retain(|key, _| {
        matches!(
            key.as_str(),
            "model"
                | "instructions"
                | "input"
                | "tools"
                | "tool_choice"
                | "parallel_tool_calls"
                | "reasoning"
                | "text"
                | "include"
                | "prompt_cache_key"
        )
    });
    fields.insert("stream".into(), true.into());
    fields.insert("store".into(), false.into());
    // 工具参数是用户 JSON Schema，不能按顶层字段名递归过滤。
    project_tools(fields)?;
    if let Some(items) = body["input"].as_array_mut() {
        for item in items {
            match item["type"].as_str() {
                // SIWC 需要完整历史，不支持服务端引用或原生压缩。
                Some("item_reference" | "compaction" | "compaction_trigger") => {
                    return Err(unsupported("Unsupported Responses history item"));
                }
                None | Some("message") if item["role"] == "system" => {
                    item["role"] = "developer".into();
                }
                // 消息和工具结果由 Responses 编码器投影，保留媒体块及其顺序。
                _ => {}
            }
        }
    }
    Ok(())
}
fn project_history(request: &mut AiRequest) -> Result<(), PluginError> {
    request
        .items
        .retain(|item| item.tool_search_payload().is_none());
    for item in &mut request.items {
        item.project_agent_message().map_err(unsupported)?;
        item.join_custom_tool_text();
    }
    Ok(())
}

pub(super) fn infer(
    host: &GuestHost,
    p: &ProviderSnapshot,
    mut request: AiRequest,
) -> Result<OperationOutput, PluginError> {
    require_codex_protocol(p)?;
    if requests_previous_response(&request) {
        return Err(common::plugin_error(
            ErrorKind::ContinuationUnavailable,
            "Full history required",
        ));
    }
    stravia_vendor_common::ensure_native_platform();
    if request
        .parameters
        .continuation
        .as_ref()
        .and_then(|c| c.conversation_id())
        .is_some()
        || stravia_vendor_sdk::codec::native_compaction_requested(&request)
    {
        return Err(unsupported(
            "Server conversations and native compaction are unavailable",
        ));
    }
    project_history(&mut request)?;
    normalize_request(required_model(p)?, &mut request);
    let protocol = OPEN_RESPONSES_2026_04_24.to_string();
    let mut body = stravia_vendor_sdk::codec::encode_request(&protocol, &request)
        .map_err(|err| err.into_request_plugin_error())?
        .body;
    project(&mut body)?;
    let mut headers = authorization(p)?;
    // 宿主按主体、Target、对话与轨迹世代隔离 session_affinity（epoch==0 保持原值、epoch>=1 自动轮换）；
    // 始终经 Uuid::new_v5(&NAMESPACE_OID, ...) 映射为规范 UUIDv5，仅当 session_affinity 缺省时回退 execution_session_id。
    let session = derive_siwc_session_id(p);
    headers.append("session-id", session.as_bytes());
    headers.append("thread-id", session.into_bytes());
    headers.append(
        "x-client-request-id",
        uuid::Uuid::now_v7().to_string().into_bytes(),
    );
    headers.append("content-type", b"application/json".to_vec());
    headers.append("accept", b"text/event-stream".to_vec());
    headers.append("content-encoding", b"zstd".to_vec());
    headers.append("accept-encoding", b"zstd,gzip".to_vec());
    let mut opts = options()?;
    opts.request_encoding(Coding::Zstd)
        .map_err(|e| invalid(e.to_string()))?;
    opts.response_decoding(&[Coding::Zstd, Coding::Gzip])
        .map_err(|e| invalid(e.to_string()))?;
    let req = Request {
        method: "POST".into(),
        url: format!("{RESOURCE}/responses"),
        headers,
        body: serde_json::to_vec(&body).map_err(|_| invalid("Invalid Responses body"))?,
    };
    host.emit_started()?;
    let response = host.http_start(req, &opts)?;
    let headers = check_status(&response)?;
    common::decode_inference_with_error_classifier(
        host,
        &protocol,
        response,
        common::HttpResponseMode::Streaming,
        classify_frame,
    )
    .map_err(|mut error| {
        if let Some(kind) = error.kind.model_error_kind()
            && error.kind.retry_after().is_none()
            && let Some(delay) =
                common::upstream_error(error.upstream_status.unwrap_or(500), &headers, &[])
                    .kind
                    .retry_after()
        {
            error.kind = ErrorKind::upstream(Some(kind), Some(delay));
        }
        error
    })
}

fn derive_siwc_session_id(p: &ProviderSnapshot) -> String {
    common::session_affinity(p)
        .or_else(|| common::execution_session_id(p))
        .map(|key| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, key.as_bytes()).to_string())
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string())
}

pub(super) fn check_status(
    response: &stravia_vendor_sdk::HttpResponse,
) -> Result<Fields, PluginError> {
    let status = response.status()?;
    let headers = response.headers()?;
    if (200..300).contains(&status) {
        return Ok(headers);
    }
    let bytes = stravia_vendor_sdk::read_http_body(response, MAX_ERROR_BODY)?;
    if let Some(error) =
        stravia_vendor_common::account_hold::classify_openai_account_hold(status, &bytes)
    {
        return Err(error);
    }
    Err(serde_json::from_slice(&bytes)
        .ok()
        .and_then(|value| classify(&value, Some(status), Some(&headers)))
        .unwrap_or_else(|| common::upstream_error(status, &headers, &bytes)))
}

fn classify_frame(value: &Value, _saw_response: bool) -> Option<PluginError> {
    let headers = wrapped_response_headers(value);
    classify(value, None, headers.as_ref()).or_else(|| {
        // 通用流解码器会丢弃帧内的等待时间。只补充带该证据的错误，
        // 不覆盖没有结构化状态的流错误或 HTTP 层的兜底延迟。
        let headers = headers?;
        let error = AiError::upstream_error_object(value).unwrap_or(value);
        let status = AiError::upstream_error_status(value, error)?;
        let classified = common::upstream_error(status, &headers, &serde_json::to_vec(value).ok()?);
        classified.kind.retry_after()?;
        Some(classified)
    })
}

fn classify(value: &Value, status: Option<u16>, headers: Option<&Fields>) -> Option<PluginError> {
    let obj = AiError::upstream_error_object(value).unwrap_or(value);
    let status = status.or_else(|| AiError::upstream_error_status(value, obj));
    AiError::upstream_error_discriminators(obj).find_map(|code| {
        let (expected, kind) = match code {
            "subscription_sharing_usage_limit_exceeded"
            | "subscription_sharing_workplace_individual_usage_limit_exceeded" => {
                (429, AiErrorKind::QuotaExceeded)
            }
            "subscription_sharing_user_not_eligible"
            | "subscription_sharing_route_not_supported"
            | "chatpass_v2_scope_not_authorized"
            | "chatpass_v2_invalid_authorization_context" => (403, AiErrorKind::AuthorizationError),
            "subscription_sharing_unsupported_capability" => (400, AiErrorKind::InvalidRequest),
            "subscription_sharing_invalid_user" => (401, AiErrorKind::AuthenticationError),
            "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
                (503, AiErrorKind::ServiceUnavailable)
            }
            _ => return None,
        };
        if status.is_some_and(|s| s != expected) {
            return None;
        }
        let retry = headers.and_then(|headers| {
            common::upstream_error(expected, headers, &[])
                .kind
                .retry_after()
        });
        Some(PluginError {
            kind: ErrorKind::upstream(Some(kind), retry),
            message: code.to_owned(),
            upstream_status: Some(expected),
        })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn agent_message_and_segmented_custom_output_fit_siwc_history() {
        use stravia_protocol_codec::codec::open_responses::{
            decoder::ResponsesDecoder, encoder::ResponsesEncoder,
        };
        assert!(!crate::siwc::channel().supports_native_agent_message);
        assert!(crate::descriptor().providers[0].channels[0].supports_native_agent_message);
        let request = ResponsesDecoder.decode_request(json!({"model":"test","input":[
            {"type":"agent_message","id":"amsg_test","author":"a","recipient":"b","content":[{"type":"input_text","text":"hello"}]},
            {"type":"tool_search_call","call_id":"search"},
            {"type":"tool_search_output","call_id":"search","tools":[]},
            {"type":"custom_tool_call","call_id":"call_1","name":"test","input":"text"},
            {"type":"custom_tool_call_output","call_id":"call_1","output":[{"type":"input_text","text":"abc"},{"type":"input_text","text":"def"}]}
        ]})).unwrap();
        let payload = stravia_vendor_runtime::encode_request_payload(&request, "open-responses");
        let mut guest: AiRequest = serde_json::from_slice(&payload.body).unwrap();
        project_history(&mut guest).unwrap();
        let (mut body, _) = ResponsesEncoder.encode_request(guest).unwrap();
        project(&mut body).unwrap();
        assert_eq!(
            body["input"][0],
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"[agent_message from=a to=b]\nhello"}]})
        );
        assert_eq!(body["input"][2]["output"], "abcdef");
    }

    #[test]
    fn tool_outputs_preserve_responses_content_and_call_ids() {
        let first = json!({"type":"input_image","image_url":"https://example.org/first.png"});
        let second = json!({"type":"input_image","image_url":"https://example.org/second.png"});
        let before = json!({"type":"input_text","text":"before"});
        let after = json!({"type":"input_text","text":"after"});
        let mixed = json!([before, first, second, after]);
        for (function, custom) in [
            (json!("ok"), json!([first])),
            (json!([before]), json!([second])),
            (json!([before, after]), mixed.clone()),
            (json!([second]), json!([first])),
            (mixed.clone(), mixed),
        ] {
            let input = json!([
                {"type":"function_call","name":"lookup","arguments":"{}","call_id":"a"},
                {"type":"custom_tool_call","name":"edit","input":"patch","call_id":"b"},
                {"type":"function_call_output","call_id":"a","output":function},
                {"type":"custom_tool_call_output","call_id":"b","output":custom}
            ]);
            let mut body = json!({"input":input,"parallel_tool_calls":true});
            project(&mut body).unwrap();
            assert_eq!(body["parallel_tool_calls"], true);
            assert_eq!(body["input"], input);
        }
    }

    #[test]
    fn history_preserves_encoded_media_but_requires_self_contained_input() {
        let input = json!([{"type":"message","role":"user","content":[
            {"type":"input_text","text":"inspect"},
            {"type":"input_image","image_url":"https://example.org/image.png"},
            {"type":"input_file","file_url":"https://example.org/document.pdf"},
            {"type":"input_audio","file_id":"file-synthetic"}
        ]}]);
        let mut body = json!({"input":input});
        project(&mut body).unwrap();
        assert_eq!(body["input"], input);

        for kind in ["item_reference", "compaction", "compaction_trigger"] {
            let mut body = json!({"input":[{"type":kind}]});
            assert!(matches!(
                project(&mut body).unwrap_err().kind,
                ErrorKind::Unsupported
            ));
        }
    }

    #[test]
    fn outbound_namespace_matches_history_and_uses_plain_parameters() {
        use stravia_protocol_codec::codec::open_responses::{
            decoder::ResponsesDecoder, encoder::ResponsesEncoder,
        };
        let schema = json!({
            "type":"object", "additionalProperties":false, "required":["message","encrypted"],
            "properties":{"message":{"type":"string","description":"Task"},"encrypted":{"type":"boolean"}}
        });
        let mut annotated = schema.clone();
        annotated["properties"]["message"]["encrypted"] = true.into();
        let names = ["spawn_agent", "send_message", "followup_task"];
        let members =
            names.map(|name| json!({"type":"function","name":name,"parameters":annotated}));
        let request = ResponsesDecoder.decode_request(json!({
            "model":"test", "input":[
                {"type":"function_call","call_id":"call_1","namespace":"collaboration","name":"spawn_agent","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_1","output":"ok"}
            ],
            "tools":[{"type":"namespace","name":"collaboration","tools":members}]
        })).unwrap();
        let payload = stravia_vendor_runtime::encode_request_payload(&request, "open-responses");
        let guest: AiRequest = serde_json::from_slice(&payload.body).unwrap();
        let codex = crate::codex::encode_tools(&guest, crate::codex::BodyOperation::Http);
        let (mut body, _) = ResponsesEncoder.encode_request(guest).unwrap();
        let check = |tools: &Value| {
            assert_eq!(tools[0]["name"], "collaboration");
            assert_eq!(
                tools[0]["tools"],
                json!(names.map(|name| json!({"type":"function","name":name,"parameters":schema})))
            );
        };
        check(&body["tools"]);
        check(&json!(codex));
        project(&mut body).unwrap();
        check(&body["tools"]);
        assert_eq!(body["input"][0]["namespace"], "collaboration");
        let (original, _) = ResponsesEncoder.encode_request(request).unwrap();
        assert_eq!(original["tools"][0]["tools"], json!(members));
        let mut empty = json!({"tools":[{"type":"namespace","name":"empty","tools":[]}],"tool_choice":"required"});
        assert!(project(&mut empty).is_err());
    }

    #[test]
    fn top_level_tool_choice_takes_precedence_over_namespaced_member() {
        let member = json!({"type":"function","name":"search"});
        let tools = json!([{"type":"namespace","name":"github","tools":[member]}, member]);
        for choice in [
            json!({"type":"allowed_tools","mode":"auto","tools":[member]}),
            member,
        ] {
            let mut body = json!({"tools":tools,"tool_choice":choice});
            project(&mut body).unwrap();
            assert_eq!(body["tool_choice"], choice);
        }
    }

    #[test]
    fn namespace_filters_nonlocal_members_and_only_selects_unique_local_tools() {
        let member = json!({"type":"function","name":"lookup"});
        let custom = json!({"type":"custom","name":"patch"});
        let namespace = json!({"type":"namespace","name":"local","tools":[
            member, custom, {"type":"web_search"}, {"type":"namespace","name":"nested"}
        ]});
        let mut body = json!({"tools":[namespace, {"type":"namespace","name":"remote","tools":[{"type":"web_search"}]}], "tool_choice":member});
        project(&mut body).unwrap();
        assert_eq!(
            body["tools"],
            json!([{"type":"namespace","name":"local","tools":[member, custom]}])
        );
        assert_eq!(body["tool_choice"], member);
        let mut allowed = json!({"tools":[namespace], "tool_choice":{"type":"allowed_tools","mode":"required","tools":[custom,{"type":"namespace","name":"local"}]}});
        project(&mut allowed).unwrap();
        assert_eq!(allowed["tool_choice"]["tools"], json!([custom]));
        assert!(
            project(
                &mut json!({"tools":[namespace],"tool_choice":{"type":"namespace","name":"local"}})
            )
            .is_err()
        );
        assert!(project(&mut json!({"tools":[namespace,{"type":"namespace","name":"other","tools":[member]}],"tool_choice":member})).is_err());
    }

    #[test]
    fn outbound_whitelist_preserves_function_schema() {
        let mut body = json!({"input":[{"type":"message","role":"system","content":"instructions"}],"tools":[{"type":"function","parameters":{"properties":{"temperature":{"type":"string"},"metadata":{}}}}]});
        let schema = body["tools"].clone();
        for key in "service_tier background client_metadata conversation max_output_tokens max_tool_calls metadata moderation multi_agent prompt prompt_cache_retention safety_identifier temperature top_logprobs top_p truncation user previous_response_id programmatic_tool_calling".split_whitespace(){body[key]=true.into();}
        project(&mut body).unwrap();
        assert_eq!(
            body,
            json!({"input":[{"type":"message","role":"developer","content":"instructions"}],"tools":schema,"store":false,"stream":true})
        );
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"input":[{"content":"instructions","role":"developer","type":"message"}],"store":false,"stream":true,"tools":[{"parameters":{"properties":{"metadata":{},"temperature":{"type":"string"}}},"type":"function"}]}"#
        );
        for kind in [
            "file_search",
            "image_generation",
            "code_interpreter",
            "computer_use",
            "mcp",
            "tool_search",
        ] {
            let mut optional = json!({"tools":[{"type":kind}],"tool_choice":"auto"});
            project(&mut optional).unwrap();
            assert_eq!(optional["tools"], json!([]));
            assert!(
                project(&mut json!({"tools":[{"type":kind}],"tool_choice":"required"})).is_err()
            );
            assert!(
                project(&mut json!({"tools":[{"type":kind}],"tool_choice":{"type":kind}})).is_err()
            );
        }
    }
    #[test]
    fn exact_errors() {
        let mut h = Fields::new();
        h.append("retry-after", b"3".to_vec());
        for (code, status) in [
            ("subscription_sharing_usage_limit_exceeded", 429),
            (
                "subscription_sharing_workplace_individual_usage_limit_exceeded",
                429,
            ),
            ("subscription_sharing_user_not_eligible", 403),
            ("subscription_sharing_unsupported_capability", 400),
            ("subscription_sharing_invalid_user", 401),
            ("subscription_sharing_route_not_supported", 403),
            ("chatpass_v2_scope_not_authorized", 403),
            ("chatpass_v2_invalid_authorization_context", 403),
            ("subscription_sharing_usage_unavailable", 503),
            ("subscription_sharing_user_unavailable", 503),
        ] {
            for v in [
                json!({"error":{"code":code}}),
                json!({"response":{"error":{"type":code}}}),
            ] {
                let err = classify(&v, None, Some(&h)).unwrap();
                assert_eq!(err.upstream_status, Some(status));

                assert!(!err.kind.is_vendor_invalid_request());
                if status == 429 {
                    assert_eq!(err.kind.retry_after(), Some(Duration::from_secs(3)));
                    assert_eq!(
                        err.kind.model_error_kind(),
                        Some(AiErrorKind::QuotaExceeded)
                    );
                }
                if status == 503 {
                    assert!(err.kind.model_error_kind().unwrap().is_retryable())
                }
            }
        }
        assert!(
            classify(
                &json!({"message":"subscription_sharing_usage_limit_exceeded"}),
                Some(429),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn siwc_session_id_is_always_v5_and_preserves_epoch_zero() {
        let mut provider = ProviderSnapshot {
            provider_id: "codex-siwc".into(),
            channel: "siwc".into(),
            base_url: RESOURCE.into(),
            protocol: OPEN_RESPONSES_2026_04_24.to_string(),
            options: Default::default(),
            credentials: Default::default(),
            model: Some("gpt-5.4".into()),
            model_metadata: None,
            client_headers: Vec::new(),
            operation_metadata: Default::default(),
        };
        let base_affinity = "principal-a:target-a:conv-1";
        let expected_epoch0 =
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, base_affinity.as_bytes()).to_string();
        provider
            .operation_metadata
            .insert("session_affinity".into(), json!(base_affinity));
        // epoch == 0 且同时携带宿主 execution_session_id：与原实现字节级完全一致，恒为 UUIDv5。
        let seed_epoch0 = "0195c8a0-0000-4000-8000-000000000080";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(0));
        provider
            .operation_metadata
            .insert("execution_session_id".into(), json!(seed_epoch0));
        let epoch0 = derive_siwc_session_id(&provider);
        assert_eq!(epoch0, expected_epoch0);
        assert_eq!(uuid::Uuid::parse_str(&epoch0).unwrap().get_version_num(), 5);

        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(1));
        provider.operation_metadata.remove("session_affinity");
        let epoch1 = derive_siwc_session_id(&provider);
        assert_ne!(epoch1, seed_epoch0);
        assert_eq!(uuid::Uuid::parse_str(&epoch1).unwrap().get_version_num(), 5);

        // epoch == 2（宿主已轮换 session_affinity）：自动轮换且恒为 UUIDv5。
        let rotated_affinity = "rotated-epoch-2-affinity-hex";
        provider
            .operation_metadata
            .insert("trajectory_epoch".into(), json!(2));
        provider
            .operation_metadata
            .insert("session_affinity".into(), json!(rotated_affinity));
        let epoch2 = derive_siwc_session_id(&provider);
        assert_eq!(
            epoch2,
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, rotated_affinity.as_bytes()).to_string()
        );
        assert_ne!(epoch2, epoch0);
        assert_eq!(uuid::Uuid::parse_str(&epoch2).unwrap().get_version_num(), 5);

        // 兜底分支：session_affinity 缺省时回退 execution_session_id，也必须喂回 Uuid::new_v5，绝不直出裸 UUIDv4。
        provider.operation_metadata.remove("session_affinity");
        let seed_epoch2 = "0195c8a0-0000-4000-8000-000000000082";
        provider
            .operation_metadata
            .insert("execution_session_id".into(), json!(seed_epoch2));
        let fallback = derive_siwc_session_id(&provider);
        assert_eq!(
            fallback,
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, seed_epoch2.as_bytes()).to_string()
        );
        assert_ne!(fallback, seed_epoch2);
        assert_eq!(
            uuid::Uuid::parse_str(&fallback).unwrap().get_version_num(),
            5
        );
    }
}
