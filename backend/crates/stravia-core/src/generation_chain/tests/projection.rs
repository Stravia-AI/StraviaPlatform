use super::*;

#[tokio::test]
async fn responses_continuation_never_adopts_reported_controls_into_request_controls() {
    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap();
    let explicit = serde_json::json!({
        "temperature": 0.25, "top_p": 0.75, "max_output_tokens": 128,
        "presence_penalty": 0.5, "frequency_penalty": 0.125,
        "parallel_tool_calls": false, "top_logprobs": 2,
        "truncation": "auto", "max_tool_calls": 3,
        "service_tier": "priority",
        "text": {"verbosity": "low"},
        "reasoning": {"effort": "low", "summary": "concise"}
    });
    let reported_defaults = serde_json::json!({
        "temperature": 1.0, "top_p": 1.0,
        "presence_penalty": 0.0, "frequency_penalty": 0.0,
        "top_logprobs": 0, "parallel_tool_calls": true,
        "truncation": "disabled", "tools": [], "tool_choice": "auto",
        "service_tier": "default",
        "text": {"format": {"type": "text"}, "verbosity": "medium"},
        "reasoning": {"effort": "medium", "summary": "detailed"}
    });
    let reported_non_defaults = serde_json::json!({
        "temperature": 1.5, "top_p": 0.5, "max_output_tokens": 42,
        "presence_penalty": 1.0, "frequency_penalty": 0.625,
        "top_logprobs": 7, "parallel_tool_calls": false,
        "truncation": "disabled", "max_tool_calls": 9,
        "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}],
        "tool_choice": "required",
        "service_tier": "flex",
        "text": {"format": {"type": "text"}, "verbosity": "high"},
        "reasoning": {"effort": "high", "summary": "detailed"}
    });
    let omitted_keys = [
        "temperature",
        "top_p",
        "max_output_tokens",
        "presence_penalty",
        "frequency_penalty",
        "top_logprobs",
        "parallel_tool_calls",
        "truncation",
        "max_tool_calls",
        "tools",
        "tool_choice",
        "text",
        "service_tier",
    ];
    for requested in [None, Some(&explicit)] {
        for reported in [&reported_defaults, &reported_non_defaults] {
            let chain = generation_chain().await;
            let owner = principal("reported-controls-owner");
            let mut body = serde_json::json!({
                "model": "model", "input": "question", "store": true
            });
            if let Some(controls) = requested {
                body.as_object_mut()
                    .unwrap()
                    .extend(controls.as_object().unwrap().clone());
            }
            let initial = pair.decode_request(body).unwrap();
            let mut root = chain.begin(owner.clone(), initial).await.unwrap();
            let mut response = AiResponse::new("upstream", "model");
            response.push_output_text("answer");
            response.vendor.egress.insert(
                "__open_responses_provider_effective".into(),
                reported.clone(),
            );
            assert!(root.stage(&mut response, &generation_source(), None));
            root.persist().await.unwrap();

            // The response display keeps reporting what the upstream actually ran.
            let public = pair.encode_response(&response).unwrap();
            for key in [
                "temperature",
                "frequency_penalty",
                "top_logprobs",
                "service_tier",
            ] {
                assert_eq!(public[key], reported[key], "{key}: {public}");
            }
            assert_eq!(public["reasoning"]["summary"], "detailed");
            if let Some(max) = reported.get("max_output_tokens") {
                assert_eq!(&public["max_output_tokens"], max, "{public}");
            }
            // An inherited next turn carries only the parent request's own controls.
            let mut follow_up = pair
                .decode_request(serde_json::json!({
                    "model": "model", "input": "continue", "store": true
                }))
                .unwrap();
            crate::router::stamp_previous_response_id(&mut follow_up, root.id());
            let resumed = chain.begin(owner.clone(), follow_up).await.unwrap();
            let wire = pair.encode_request(resumed.request().clone()).unwrap().body;
            match requested {
                None => {
                    for key in omitted_keys {
                        assert!(wire.get(key).is_none(), "{key} must remain omitted: {wire}");
                    }
                    assert!(wire["reasoning"].get("effort").is_none(), "{wire}");
                    assert_eq!(wire["reasoning"]["summary"], "auto");
                }
                Some(controls) => {
                    for key in omitted_keys {
                        assert_eq!(wire[key], controls[key], "{key} must be inherited: {wire}");
                    }
                    assert_eq!(wire["reasoning"], controls["reasoning"]);
                }
            }

            // Explicit next-turn settings and explicit resets beat inheritance.
            let mut overridden = pair
                .decode_request(serde_json::json!({
                    "model": "model", "input": "again", "store": true,
                    "temperature": 0.625, "frequency_penalty": null,
                    "service_tier": null,
                    "reasoning": {"effort": "high"}
                }))
                .unwrap();
            crate::router::stamp_previous_response_id(&mut overridden, root.id());
            let resumed = chain.begin(owner, overridden).await.unwrap();
            let wire = pair.encode_request(resumed.request().clone()).unwrap().body;
            assert_eq!(wire["temperature"], 0.625);
            assert!(wire.get("frequency_penalty").is_none(), "{wire}");
            assert!(wire.get("service_tier").is_none(), "{wire}");
            assert_eq!(wire["reasoning"]["effort"], "high");
            assert_eq!(wire.get("top_p"), requested.map(|c| &c["top_p"]));
        }
    }
}

#[tokio::test]
async fn responses_continuation_preserves_requested_service_tier() {
    use stravia_protocol_codec::transform::ProtocolTransform;
    use stravia_runtime_contract::protocol::ir::ServiceTier;

    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap();
    for (requested, reported, expected) in [
        (None, "auto", None),
        (
            Some(ServiceTier::Priority),
            "default",
            Some(serde_json::json!("priority")),
        ),
    ] {
        let chain = generation_chain().await;
        let owner = principal("service-tier-owner");
        let mut initial = responses_request(vec![user_message("question")]);
        initial.parameters.service_tier = requested;
        let mut root = chain.begin(owner.clone(), initial).await.unwrap();
        let mut response = AiResponse::new("upstream", "model");
        response.push_output_text("answer");
        response.vendor.egress.insert(
            "__open_responses_provider_effective".into(),
            serde_json::json!({"service_tier": reported}),
        );
        assert!(root.stage(&mut response, &generation_source(), None));
        root.persist().await.unwrap();

        let public = pair.encode_response(&response).unwrap();
        assert_eq!(public["service_tier"], reported);

        let mut follow_up = responses_request(vec![user_message("continue")]);
        crate::router::stamp_previous_response_id(&mut follow_up, root.id());
        let resumed = chain.begin(owner.clone(), follow_up).await.unwrap();
        let encoded = pair.encode_request(resumed.request().clone()).unwrap();
        assert_eq!(encoded.body.get("service_tier"), expected.as_ref());

        let mut overridden = responses_request(vec![user_message("new tier")]);
        overridden.parameters.service_tier = Some(ServiceTier::Flex);
        crate::router::stamp_previous_response_id(&mut overridden, root.id());
        let resumed = chain.begin(owner, overridden).await.unwrap();
        let encoded = pair.encode_request(resumed.request().clone()).unwrap();
        assert_eq!(encoded.body["service_tier"], "flex");
    }
}

#[tokio::test]
async fn candidate_projection_uses_client_controls_and_retained_items() {
    let chain = generation_chain().await;
    let mut request = responses_request(vec![user_message("client input")]);
    request.instructions = Some("client controls".into());
    let mut write = chain
        .begin(principal("projection-owner"), request.clone())
        .await
        .unwrap();
    write.request_mut().instructions = Some("effective-only controls".into());
    write.request_mut().items = vec![user_message("effective-only history")];
    let mut response = AiResponse::new("upstream", "model");
    response.push_output_text("client answer");

    for replacement in [None, Some(vec![user_message("retained replacement")])] {
        let parent = ActiveGenerationChain {
            parent_client_items: freeze_items(vec![user_message("old client history")]).into(),
            replacement_client_items: replacement.clone().map(freeze_items),
            ..Default::default()
        };
        let delta = write.request_delta();
        let projected = project_client_commit(&parent, delta, &response).unwrap();
        let projection = projected.client_history.reusable_projection();
        let mut expected = replacement.unwrap_or_else(|| {
            vec![
                user_message("old client history"),
                user_message("client input"),
            ]
        });
        expected.extend(owned_items(&projected.client_output));
        assert_eq!(
            projected.client_item_units,
            expected
                .iter()
                .map(|item| {
                    stravia_runtime_contract::protocol::ir::canonical::history_item_values(item)
                        .len()
                })
                .sum::<usize>(),
        );
        assert_eq!(
            projection.version,
            stravia_runtime_contract::turn_chain::REUSABLE_PREFIX_PROJECTION_VERSION,
        );
        assert_eq!(
            projection.context_fingerprint,
            history_context_fingerprint(&expected)
        );
        assert_eq!(
            projection.context_fingerprint,
            history_context_fingerprint(&projected.client_items)
        );
        assert_eq!(
            projection.controls_fingerprint,
            ClientHistoryState::from_request_with_count(&request, &expected)
                .0
                .controls_fingerprint,
        );
        assert_ne!(
            projection.controls_fingerprint,
            ClientHistoryState::from_request_with_count(write.request(), &expected)
                .0
                .controls_fingerprint,
        );
        assert_ne!(
            projection.context_fingerprint,
            history_context_fingerprint(&write.request().items)
        );
    }
}

#[tokio::test]
async fn explicit_chat_reasoning_field_survives_persisted_client_history() {
    use stravia_protocol_codec::transform::ProtocolAdapter;
    use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

    for value in [serde_json::json!(""), serde_json::Value::Null] {
        let chain = generation_chain().await;
        let owner = principal("reasoning-field-owner");
        let mut root = chain
            .begin(
                owner.clone(),
                chat_request(serde_json::json!([
                    {"role": "user", "content": "question"}
                ])),
            )
            .await
            .unwrap();
        let mut response = AiResponse::new("upstream", "model");
        response.push_output_text("answer");
        response
            .vendor
            .ingress
            .insert(CHAT_REASONING_FIELD_META.into(), value.clone());
        assert!(root.stage(&mut response, &generation_source(), None));
        root.persist().await.unwrap();
        let resumed = chain
            .begin(
                owner,
                chat_request(serde_json::json!([
                    {"role": "user", "content": "question"},
                    {"role": "assistant", "content": "answer", "reasoning_content": value},
                    {"role": "user", "content": "follow-up"}
                ])),
            )
            .await
            .unwrap();
        assert_eq!(resumed.parent.parent_id.as_deref(), Some(root.id()));
        let assistant = resumed
            .parent
            .parent_client_items
            .iter()
            .find(|item| item.role == Role::Assistant)
            .expect("materialized assistant history");
        assert_eq!(
            assistant
                .meta
                .as_ref()
                .and_then(|meta| meta.get("reasoning_content")),
            Some(&value)
        );
        assert!(assistant.thinking_ref().is_none());
        assert!(assistant.reasoning_ref().is_none());
        let (wire, _) = stravia_protocol_codec::codec::openai::compatible::chat_completions::OpenAIChatCompletionsV1
            .encode_request(resumed.request.as_ref().clone())
            .unwrap();
        assert_eq!(wire["messages"][1].get("reasoning_content"), Some(&value));
    }
}

#[tokio::test]
async fn anthropic_replay_tracks_visible_answer_without_responses_tool_search() {
    use serde_json::json;
    let pair = ProtocolTransform::global()
        .bind(ANTHROPIC_MESSAGES_2023_06_01, OPEN_RESPONSES_2026_04_24)
        .unwrap();
    let user = json!({"role":"user","content":"question"});
    let mut seed = json!({"model":"model","max_tokens":256,"messages":[user]});
    let chain = generation_chain().await;
    let owner = principal("anthropic-tool-search");
    let mut root = chain
        .begin(owner.clone(), pair.decode_request(seed.clone()).unwrap())
        .await
        .unwrap();
    let mut response = pair.decode_response(stravia_protocol_codec::codec::open_responses::formatter::response_resource_snapshot(
        "resp_search", "model", "completed", vec![
            json!({"type":"tool_search_call","id":"ts1","call_id":"pair","execution":"server"}),
            json!({"type":"tool_search_output","id":"ts2","call_id":"pair","tools":[]}),
            json!({"type":"message","id":"msg1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"answer","annotations":[]}]}),
        ], json!(null), json!(null), json!(null))).unwrap();
    assert!(root.stage(&mut response, &generation_source(), None));
    root.persist().await.unwrap();
    let public = pair.encode_response(&response).unwrap();
    assert_eq!(public["content"], json!([{"type":"text","text":"answer"}]));
    assert!(response.items[0].tool_search_payload().is_some());
    seed["messages"] = json!([user, {"role":"assistant","content":public["content"]}, {"role":"user","content":"again"}]);
    let resumed = chain
        .begin(owner, pair.decode_request(seed).unwrap())
        .await
        .unwrap();
    assert_eq!(resumed.parent_id(), Some(root.id()));
}

#[tokio::test]
async fn explicit_chat_reasoning_field_survives_effective_history_across_ingress_protocols() {
    use stravia_runtime_contract::protocol::ir::vendor_ext::CHAT_REASONING_FIELD_META;

    for ingress in [
        OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
        OPEN_RESPONSES_2026_04_24,
        ANTHROPIC_MESSAGES_2023_06_01,
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
    ] {
        for value in [
            None,
            Some(serde_json::json!("")),
            Some(serde_json::Value::Null),
        ] {
            let pair = ProtocolTransform::global()
                .bind(ingress, OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1)
                .unwrap();
            let user = serde_json::json!({"role": "user", "content": "question"});
            let seed = if ingress == OPEN_RESPONSES_2026_04_24 {
                serde_json::json!({"model": "model", "input": [user.clone()]})
            } else if ingress == GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA {
                serde_json::json!({"model": "model", "contents": [{"role": "user", "parts": [{"text": "question"}]}]})
            } else {
                serde_json::json!({"model": "model", "max_tokens": 256, "messages": [user.clone()]})
            };
            let chain = generation_chain().await;
            let owner = principal("cross-ingress-reasoning-field");
            let mut root = chain
                .begin(owner.clone(), pair.decode_request(seed.clone()).unwrap())
                .await
                .unwrap();
            let mut response = AiResponse::new("upstream", "model");
            response.push_output_text("answer");
            if let Some(value) = &value {
                response
                    .vendor
                    .ingress
                    .insert(CHAT_REASONING_FIELD_META.into(), value.clone());
            }
            assert!(root.stage(&mut response, &generation_source(), None));
            root.persist().await.unwrap();
            let public = pair.encode_response(&response).unwrap();
            let mut replay = seed;
            if ingress == OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1 {
                replay["messages"] = serde_json::json!([user, public["choices"][0]["message"], {"role": "user", "content": "follow-up"}]);
            } else if ingress == OPEN_RESPONSES_2026_04_24 {
                let mut input = vec![user];
                input.extend(public["output"].as_array().unwrap().iter().cloned());
                input.push(serde_json::json!({"role": "user", "content": "follow-up"}));
                replay["input"] = serde_json::Value::Array(input);
            } else if ingress == ANTHROPIC_MESSAGES_2023_06_01 {
                replay["messages"] = serde_json::json!([user, {"role": "assistant", "content": public["content"]}, {"role": "user", "content": "follow-up"}]);
            } else {
                replay["contents"] = serde_json::json!([
                    {"role": "user", "parts": [{"text": "question"}]},
                    public["candidates"][0]["content"],
                    {"role": "user", "parts": [{"text": "follow-up"}]}
                ]);
            }
            let resumed = chain
                .begin(owner, pair.decode_request(replay).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resumed.parent_id(),
                Some(root.id()),
                "ingress={ingress}, field={value:?}"
            );
            let wire = pair
                .encode_request(resumed.request.as_ref().clone())
                .unwrap()
                .body;
            assert_eq!(
                wire["messages"][1].get("reasoning_content"),
                value.as_ref(),
                "ingress={ingress}, field={value:?}"
            );
            assert!(!wire.to_string().contains(CHAT_REASONING_FIELD_META));
        }
    }
}

#[tokio::test]
async fn responses_thinking_tool_replay_discovers_immediate_parent() {
    use stravia_protocol_codec::codec::open_responses::decoder::ResponsesDecoder;
    use stravia_protocol_codec::codec::open_responses::formatter::ResponsesResponseFormatter;
    use stravia_protocol_codec::codec::open_responses::stream::ResponsesStreamFormatter;
    use stravia_runtime_contract::protocol::ir::AiStreamDelta;

    for streaming in [true, false] {
        for seed_without_thinking in [false, true] {
            let chain = generation_chain().await;
            let owner = principal("owner");
            let mut input = vec![serde_json::json!({
                "role": "user", "content": "investigate the project",
            })];
            let mut expected_parent = None;
            let mut expected_root = None;
            for turn in 0..4 {
                let request = ResponsesDecoder
                    .decode_request(serde_json::json!({
                        "model": "model", "input": input, "stream": streaming,
                    }))
                    .expect("decode client replay");
                let mut write = chain.begin(owner.clone(), request).await.expect("begin");
                assert_eq!(
                    write.parent_id(),
                    expected_parent.as_deref(),
                    "streaming={streaming}, seed_without_thinking={seed_without_thinking}, turn={turn}",
                );
                if let Some(root) = expected_root.as_deref() {
                    assert_eq!(write.root_id(), root);
                    assert!(write.has_matching_pending_tool_result());
                } else {
                    expected_root = Some(write.root_id().to_owned());
                }
                let call = ToolCall {
                    id: (format!("call_{turn}")).into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                    format: Default::default(),
                };
                let mut response = AiResponse::new(write.id(), "model");
                let mut deltas = vec![AiStreamDelta::MessageStart {
                    id: write.id().to_owned(),
                    model: "model".into(),
                }];
                if turn != 0 || !seed_without_thinking {
                    let thinking = format!("Inspect step {turn}.\n\nKeep the full reasoning.");
                    response.push_reasoning(thinking.clone(), None);
                    deltas.push(AiStreamDelta::ThinkingDelta(thinking));
                }
                response.items.push(AiItem::function_call(call.clone()));
                response.stop_reason = Some("tool_calls".into());
                deltas.extend([
                    AiStreamDelta::ToolCallStart {
                        index: 0,
                        id: call.id.to_string(),
                        name: call.name.clone(),
                        format: Default::default(),
                    },
                    AiStreamDelta::ToolCallDelta {
                        index: 0,
                        arguments: call.arguments.clone(),
                    },
                    AiStreamDelta::ToolCallComplete {
                        index: 0,
                        tool_call: call.clone(),
                    },
                    AiStreamDelta::Done {
                        stop_reason: "tool_calls".into(),
                    },
                ]);
                let wire_response = if streaming {
                    ResponsesStreamFormatter::new()
                        .format_deltas(&deltas)
                        .into_iter()
                        .find(|event| event.event.as_deref() == Some("response.completed"))
                        .map(|event| {
                            serde_json::from_str::<serde_json::Value>(&event.data)
                                .expect("terminal SSE")["response"]
                                .clone()
                        })
                        .expect("completed response")
                } else {
                    ResponsesResponseFormatter.format_response(&response)
                };
                assert!(write.stage(&mut response, &generation_source(), None));
                write.persist().await.expect("persist delivered response");
                expected_parent = Some(write.id().to_owned());
                input.extend(
                    wire_response["output"]
                        .as_array()
                        .expect("client-visible output")
                        .iter()
                        .cloned(),
                );
                input.push(serde_json::json!({
                    "type": "function_call_output", "call_id": call.id, "output": "file contents",
                }));
            }
        }
    }
}

#[tokio::test]
async fn generation_parent_prefers_its_target_without_native_continuation() {
    let chain = generation_chain().await;
    let owner = principal("owner");
    let mut root = chain
        .begin(
            owner.clone(),
            responses_request(vec![user_message("question")]),
        )
        .await
        .expect("begin root");
    let mut response = AiResponse::new("response", "model");
    response.items = vec![AiItem::output_text("answer")];
    root.stage(&mut response, &generation_source(), None);
    root.persist().await.expect("persist root");

    let mut continuation = responses_request(vec![user_message("follow-up")]);
    crate::router::stamp_previous_response_id(&mut continuation, root.id());

    assert_eq!(
        chain
            .continuation_lookup()
            .preferred_target(&owner, &continuation)
            .await
            .as_deref(),
        Some("provider:model")
    );
}

#[tokio::test]
async fn hook_completion_does_not_reuse_an_earlier_target_or_upstream_response() {
    let chain = generation_chain().await;
    let owner = principal("owner");
    let mut write = chain
        .begin(
            owner.clone(),
            responses_request(vec![user_message("question")]),
        )
        .await
        .expect("begin root");
    let mut intermediate = AiResponse::new("upstream", "model");
    intermediate.push_output_text("hidden answer");
    assert!(write.stage(
        &mut intermediate,
        &generation_source(),
        Some("upstream-response".into()),
    ));
    let mut response = AiResponse::new("hook-response", "model");
    response.push_output_text("Hook answer");
    assert!(write.stage(
        &mut response,
        &GenerationSource::Hook {
            protocol: OPEN_RESPONSES_2026_04_24
        },
        None,
    ));
    write.persist().await.expect("persist Hook completion");

    let mut request = responses_request(vec![user_message("follow-up")]);
    crate::router::stamp_previous_response_id(&mut request, write.id());
    let resumed = chain
        .begin(owner.clone(), request)
        .await
        .expect("Hook parent");
    assert_eq!(
        resumed
            .request()
            .items
            .iter()
            .map(|item| item.content.to_text())
            .collect::<Vec<_>>(),
        ["question", "Hook answer", "follow-up"],
    );
    let lookup = chain.continuation_lookup();
    assert_eq!(
        lookup.preferred_target(&owner, resumed.request()).await,
        None
    );
    let mut continued = Arc::new(resumed.request().clone());
    assert_eq!(
        lookup
            .prepare(
                &owner,
                crate::router::ContinuationTarget {
                    namespace: "provider:model",
                    protocol: Some(OPEN_RESPONSES_2026_04_24),
                    actual_model: "model",
                    prefix: resumed.effective_prefix_view(),
                    allow_ephemeral_response: true,
                },
                &resumed.parent_target(),
                &mut continued,
                &mut None,
            )
            .await,
        None,
    );
    assert_eq!(
        continued
            .items
            .iter()
            .map(|item| item.content.to_text())
            .collect::<Vec<_>>(),
        ["question", "Hook answer", "follow-up"],
    );
}

#[tokio::test]
async fn chat_reasoning_prefix_restores_encrypted_effective_history() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let mut root = chain
        .begin(
            owner.clone(),
            chat_request(serde_json::json!([
                {"role": "user", "content": "question"}
            ])),
        )
        .await
        .expect("begin root");
    let mut response = AiResponse::new("upstream", "model");
    response.items = vec![
        AiItem::reasoning(
            vec!["visible ".into()],
            vec!["reasoning".into()],
            Some("encrypted".into()),
        ),
        AiItem::output_text("answer"),
    ];
    root.stage(
        &mut response,
        &generation_source(),
        Some("upstream-response".into()),
    );
    root.persist().await.expect("persist root");

    let resumed = chain
        .begin(
            owner.clone(),
            chat_request(serde_json::json!([
                {"role": "user", "content": "question"},
                {
                    "role": "assistant",
                    "reasoning_content": "visible reasoning",
                    "content": "answer"
                },
                {"role": "user", "content": "follow-up"}
            ])),
        )
        .await
        .expect("discover matching Chat prefix");
    assert_eq!(resumed.parent.parent_id.as_deref(), Some(root.id()));
    assert_eq!(resumed.request_delta.items.len(), 1);

    let lookup = chain.continuation_lookup();
    let mut continued = Arc::new(resumed.request().clone());
    assert_eq!(
        lookup
            .prepare(
                &owner,
                crate::router::ContinuationTarget {
                    namespace: "provider:model",
                    protocol: Some(OPEN_RESPONSES_2026_04_24),
                    actual_model: "model",
                    prefix: resumed.effective_prefix_view(),
                    allow_ephemeral_response: true,
                },
                &resumed.parent_target(),
                &mut continued,
                &mut None,
            )
            .await
            .as_deref(),
        Some("upstream-response")
    );
    assert_eq!(continued.items.len(), 1);
    assert_eq!(continued.items[0].content.to_text(), "follow-up");

    let mut materialized = Arc::new(resumed.request().clone());
    assert_eq!(
        lookup
            .prepare(
                &owner,
                crate::router::ContinuationTarget {
                    namespace: "different-account",
                    protocol: Some(OPEN_RESPONSES_2026_04_24),
                    actual_model: "model",
                    prefix: resumed.effective_prefix_view(),
                    allow_ephemeral_response: true,
                },
                &resumed.parent_target(),
                &mut materialized,
                &mut None,
            )
            .await,
        None
    );
    assert!(materialized.items.iter().any(|item| {
        item.reasoning_ref()
            .is_some_and(|(_, _, encrypted)| encrypted == Some("encrypted"))
    }));
    let encoded = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(
            OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1,
            OPEN_RESPONSES_2026_04_24,
        )
        .expect("registered protocol pair")
        .encode_request(Arc::unwrap_or_clone(materialized))
        .expect("materialized encrypted reasoning remains representable");
    assert_eq!(encoded.body["input"][1]["encrypted_content"], "encrypted");

    let mismatched = chain
        .begin(
            owner,
            chat_request(serde_json::json!([
                {"role": "user", "content": "question"},
                {
                    "role": "assistant",
                    "reasoning_content": "different reasoning",
                    "content": "answer"
                },
                {"role": "user", "content": "follow-up"}
            ])),
        )
        .await
        .expect("begin unmatched Chat request");
    assert!(mismatched.parent.parent_id.is_none());
}

#[tokio::test]
async fn native_responses_replay_uses_whitelisted_provider_context_for_continuation() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let question = user_message("question");
    let mut initial = responses_request(vec![question.clone()]);
    initial.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    initial.parameters.session.id = Some("native-session".into());
    initial.parameters.store = Some(false);
    let mut root = chain
        .begin(owner.clone(), initial)
        .await
        .expect("begin root");
    let mut provider_effective = root.request().clone();
    provider_effective.generation.top_p = Some(0.98);
    root.observe_effective(provider_effective);
    let response_items = vec![
        AiItem::reasoning(vec!["summary".into()], Vec::new(), Some("encrypted".into()))
            .with_graph_metadata(
                Some("rs_provider".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            ),
        AiItem::output_text("answer").with_graph_metadata(
            Some("msg_provider".into()),
            Some(AiItemStatus::Completed),
            AiItemProvenance::Provider,
            AiItemAudience::Client,
        ),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        })
        .with_graph_metadata(
            Some("fc_provider".into()),
            Some(AiItemStatus::Completed),
            AiItemProvenance::Provider,
            AiItemAudience::Client,
        ),
    ];
    let mut response = AiResponse::new("upstream", "model");
    response.items = response_items;
    root.stage(
        &mut response,
        &generation_source(),
        Some("upstream-response".into()),
    );
    root.persist().await.expect("persist root");

    let mut distractor_request = responses_request(vec![user_message("title question")]);
    distractor_request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    distractor_request.parameters.session.id = Some("native-session".into());
    let mut distractor = chain
        .begin(owner.clone(), distractor_request)
        .await
        .expect("begin same-session distractor");
    let mut distractor_response = AiResponse::new("title", "model");
    distractor_response.items = vec![
        AiItem::reasoning(
            vec!["title summary".into()],
            Vec::new(),
            Some("title encrypted".into()),
        ),
        AiItem::output_text("title answer"),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "title_call".into(),
            name: "lookup".into(),
            arguments: "{\"title\":true}".into(),
            format: Default::default(),
        }),
    ];
    distractor.stage(
        &mut distractor_response,
        &generation_source(),
        Some("title-upstream-response".into()),
    );
    distractor
        .persist()
        .await
        .expect("persist same-session distractor");

    let replay_items = |encrypted: &str, text: &str, call_id: &str, arguments: &str| {
        vec![
            question.clone(),
            AiItem::reasoning(vec!["summary".into()], Vec::new(), Some(encrypted.into())),
            AiItem::output_text(text),
            AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
                id: call_id.into(),
                name: "lookup".into(),
                arguments: arguments.into(),
                format: Default::default(),
            }),
            user_message("follow-up"),
        ]
    };
    let request_for = |items| {
        let mut request = responses_request(items);
        request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        request.parameters.session.id = Some("native-session".into());
        request.parameters.store = Some(false);
        request
    };

    let resumed = chain
        .begin(
            owner.clone(),
            request_for(replay_items(
                "encrypted",
                "answer",
                "call_1",
                "{\"value\":1}",
            )),
        )
        .await
        .expect("discover semantically identical replay");
    assert_eq!(resumed.request_delta.items.len(), 1);
    let mut provider_request = Arc::new(resumed.request().clone());
    assert_eq!(
        chain
            .continuation_lookup()
            .prepare(
                &owner,
                crate::router::ContinuationTarget {
                    namespace: "provider:model",
                    protocol: Some(OPEN_RESPONSES_2026_04_24),
                    actual_model: "model",
                    prefix: resumed.effective_prefix_view(),
                    allow_ephemeral_response: true,
                },
                &resumed.parent_target(),
                &mut provider_request,
                &mut None,
            )
            .await
            .as_deref(),
        Some("upstream-response")
    );
    assert_eq!(provider_request.items.len(), 1);
    assert_eq!(provider_request.items[0].content.to_text(), "follow-up");

    for changed in [
        replay_items("different", "answer", "call_1", "{\"value\":1}"),
        replay_items("encrypted", "different", "call_1", "{\"value\":1}"),
        replay_items("encrypted", "answer", "call_2", "{\"value\":1}"),
        replay_items("encrypted", "answer", "call_1", "{\"value\":2}"),
    ] {
        let rejected = chain
            .begin(owner.clone(), request_for(changed))
            .await
            .expect("begin changed replay");
        assert!(rejected.parent.parent_id.is_none());
    }
}

#[tokio::test]
async fn encrypted_reasoning_replay_omits_gateway_projected_item_id() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let mut initial = responses_request(vec![user_message("question")]);
    initial.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    let mut root = chain
        .begin(owner.clone(), initial)
        .await
        .expect("begin root");
    let mut response = AiResponse::new("resp_gateway", "model");
    response.items = vec![
        AiItem::reasoning(vec!["summary".into()], Vec::new(), Some("encrypted".into()))
            .with_graph_metadata(
                Some("rs_gateway_0".into()),
                Some(AiItemStatus::Completed),
                AiItemProvenance::Provider,
                AiItemAudience::Client,
            ),
        AiItem::output_text("answer"),
    ];
    root.stage(
        &mut response,
        &generation_source(),
        Some("upstream-response".into()),
    );
    root.persist().await.expect("persist root");

    let mut continuation = responses_request(vec![user_message("follow-up")]);
    continuation.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    crate::router::stamp_previous_response_id(&mut continuation, root.id());
    let resumed = chain
        .begin(owner.clone(), continuation)
        .await
        .expect("materialize response history");
    let mut replay = Arc::new(resumed.request().clone());
    assert_eq!(
        chain
            .continuation_lookup()
            .prepare(
                &owner,
                crate::router::ContinuationTarget {
                    namespace: "different-account",
                    protocol: Some(OPEN_RESPONSES_2026_04_24),
                    actual_model: "model",
                    prefix: resumed.effective_prefix_view(),
                    allow_ephemeral_response: true,
                },
                &resumed.parent_target(),
                &mut replay,
                &mut None,
            )
            .await,
        None
    );

    let encoded = stravia_protocol_codec::transform::ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .expect("registered protocol pair")
        .encode_request(Arc::unwrap_or_clone(replay))
        .expect("encrypted reasoning replay remains representable");
    assert_eq!(encoded.body["input"][1]["encrypted_content"], "encrypted");
    assert!(
        encoded.body["input"][1].get("id").is_none(),
        "gateway-projected item IDs are not valid identities for provider-encrypted reasoning"
    );
}

#[tokio::test]
async fn automatic_parent_matches_anthropic_opaque_reasoning_replay() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let question = user_message("question");
    let mut initial = responses_request(vec![question.clone()]);
    initial.instructions = Some("shared instructions".into());
    initial.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01);
    let mut root = chain
        .begin(owner.clone(), initial)
        .await
        .expect("begin root");
    let mut response = AiResponse::new("upstream", "model");
    response.items = vec![
        AiItem::thinking(String::new(), Some("opaque".into())),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }),
    ];
    let mut source = generation_source();
    if let GenerationSource::Target(source) = &mut source {
        source.protocol = Some(ANTHROPIC_MESSAGES_2023_06_01.into());
    }
    root.stage(&mut response, &source, Some("upstream-response".into()));
    root.persist().await.expect("persist root");
    let root_id = root.id().to_owned();

    let mut resumed_request = responses_request(vec![
        AiItem {
            role: Role::Developer,
            content: MessageContent::Text("shared instructions".to_owned().into()),
            tool_calls: None,
            tool_call_id: None,
            meta: None,
        },
        question,
        AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: Some("opaque".into()),
                },
                stravia_runtime_contract::protocol::ir::ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "lookup".into(),
                    input: serde_json::json!({"value": 1}),
                    cache_control: None,
                },
            ]),
            tool_calls: Some(vec![stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_1".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem::function_call_output("call_1", serde_json::Value::String("result".into())),
    ]);
    resumed_request.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::ANTHROPIC_MESSAGES_2023_06_01);
    let resumed = chain
        .begin(owner, resumed_request)
        .await
        .expect("begin resumed request");

    assert_eq!(resumed.parent.parent_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(resumed.request_delta.items.len(), 1);
}

fn gemini_stream_parts(events: Vec<stravia_protocol_codec::SseEvent>) -> Vec<serde_json::Value> {
    events
        .into_iter()
        .flat_map(|event| {
            let mut chunk: serde_json::Value = serde_json::from_str(&event.data).unwrap();
            std::mem::take(
                chunk["candidates"][0]["content"]["parts"]
                    .as_array_mut()
                    .unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn gemini_stream_history_accepts_only_ordered_signed_thought_replay() {
    use serde_json::{Value, json};
    use stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder;
    use stravia_runtime_contract::protocol::ir::AiStreamDelta;

    let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = ProtocolTransform::global()
        .bind(protocol, protocol)
        .unwrap();
    let (_, mut encoder) = pair.stream().unwrap().into_parts();
    encoder.capture_gemini_history();
    let wire = encoder
        .encode_deltas(&[
            AiStreamDelta::ThinkingDelta("first ".into()),
            AiStreamDelta::ThinkingDelta("thought".into()),
            AiStreamDelta::ThinkingSignature("signed-1".into()),
            // 无 text 的扩展 part 走 GooglePart::Other，仍是独立签名边界。
            AiStreamDelta::Unknown {
                raw: json!({"thought":true,"thoughtSignature":"signed-2"}).to_string(),
            },
            AiStreamDelta::TextDelta("answer".into()),
            AiStreamDelta::Done {
                stop_reason: "stop".into(),
            },
        ])
        .unwrap();
    let parts = gemini_stream_parts(wire);
    let chain = generation_chain().await;
    let owner = principal("gemini-split");
    let user = json!({"role":"user","parts":[{"text":"question"}]});
    let decode = |contents: Value| {
        GoogleDecoder
            .decode_with_model(json!({"contents":contents}), "model", true)
            .unwrap()
    };
    let mut root = chain
        .begin(owner.clone(), decode(json!([user])))
        .await
        .unwrap();
    let mut response = AiResponse::new("upstream", "model");
    response.items = vec![
        AiItem::thinking("first thought", Some("signed-1".into())),
        AiItem::thinking("", Some("signed-2".into())),
        AiItem::output_text("answer"),
    ];
    let mut source = generation_source();
    if let GenerationSource::Target(source) = &mut source {
        source.protocol = Some(protocol.into());
    }
    assert!(root.stage(&mut response, &source, None));
    root.stage_gemini_delivery(encoder.take_gemini_history().unwrap())
        .unwrap();
    root.persist().await.unwrap();
    let replay = |parts: &[Value]| {
        decode(
            json!([user, {"role":"model","parts":parts}, {"role":"user","parts":[{"text":"next"}]}]),
        )
    };
    let mut merged = parts.clone();
    merged.splice(
        ..3,
        [json!({"thought":true,"text":"first thought","thoughtSignature":"signed-1"})],
    );
    for valid in [&parts, &merged] {
        let resumed = chain.begin(owner.clone(), replay(valid)).await.unwrap();
        assert_eq!(resumed.parent_id(), Some(root.id()));
        assert_eq!(resumed.request_delta().items.len(), 1);
    }
    // 相邻非空带签段有自己的签名归属，不能把前面的无签文本并入它。
    let mut separate = parts.clone();
    separate[1]["thoughtSignature"] = separate.remove(2)["thoughtSignature"].take();
    assert!(
        chain
            .begin(owner.clone(), replay(&separate))
            .await
            .unwrap()
            .parent_id()
            .is_none()
    );
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        let mut edited = parts.clone();
        edited.swap(a, b);
        assert!(
            chain
                .begin(owner.clone(), replay(&edited))
                .await
                .unwrap()
                .parent_id()
                .is_none()
        );
    }
    assert!(
        chain
            .begin(principal("other-owner"), replay(&merged))
            .await
            .unwrap()
            .parent_id()
            .is_none()
    );
}

#[tokio::test]
async fn gemini_split_thought_preserves_parent_and_signature_owner() {
    use serde_json::{Value, json};
    use stravia_protocol_codec::accumulator::StreamResponseAccumulator;
    use stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder;

    let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = ProtocolTransform::global()
        .bind(protocol, protocol)
        .unwrap();
    let question = json!({"role":"user","parts":[{"text":"question"}]});
    let decode = |contents: Value| {
        GoogleDecoder
            .decode_with_model(json!({"contents":contents}), "model", true)
            .unwrap()
    };
    let call = json!({"functionCall":{"id":"c1","name":"lookup","args":{}}});
    let signed_call =
        json!({"functionCall":call["functionCall"],"thoughtSignature":"same-signature"});
    let signed_tail = json!({"text":"","thought":true,"thoughtSignature":"same-signature"});
    let result = json!({"functionResponse":{"id":"c1","name":"lookup","response":{"result":"ok"}}});
    let next = json!({"text":"continue"});
    for (tail, reply) in [
        (vec![signed_call.clone()], &result),
        (vec![signed_tail.clone(), call.clone()], &result),
        (vec![json!({"text":"answer"})], &next),
        (vec![], &next),
    ] {
        let mut upstream = vec![
            json!({"text":"first ","thought":true}),
            json!({"text":"second","thought":true}),
        ];
        upstream.extend(tail);
        let chunk = json!({"candidates":[{"content":{"role":"model","parts":upstream},"finishReason":"STOP"}]});
        let (mut parser, mut encoder) = pair.stream().unwrap().into_parts();
        encoder.capture_gemini_history();
        let mut deltas = parser
            .decode_chunk(format!("data: {chunk}\n\n").as_bytes())
            .unwrap();
        deltas.extend(parser.finish().unwrap());
        let mut accumulator = StreamResponseAccumulator::default();
        accumulator.apply_all(&deltas);
        let mut response = accumulator.into_ai_response();
        let mut events = encoder.encode_deltas(&deltas).unwrap();
        events.extend(encoder.finish().unwrap());
        let raw = gemini_stream_parts(events);
        assert_eq!(raw, upstream);
        let chain = generation_chain().await;
        let owner = principal("gemini-client-call");
        let mut root = chain
            .begin(owner.clone(), decode(json!([question])))
            .await
            .unwrap();
        let mut source = generation_source();
        if let GenerationSource::Target(source) = &mut source {
            source.protocol = Some(protocol.into());
        }
        assert!(root.stage(&mut response, &source, None));
        root.stage_gemini_delivery(encoder.take_gemini_history().unwrap())
            .unwrap();
        root.persist().await.unwrap();
        let replay = |parts: &[Value]| {
            decode(
                json!([question, {"role":"model","parts":parts}, {"role":"user","parts":[reply]}]),
            )
        };
        let mut merged = raw.clone();
        let mut thought = json!({"text":"first second","thought":true});
        if merged.get(2) == Some(&signed_tail) {
            thought["thoughtSignature"] = merged.remove(2)["thoughtSignature"].take();
        }
        merged.splice(..2, [thought]);
        let has_call = reply.get("functionResponse").is_some();
        for valid in [&raw, &merged] {
            let resumed = chain.begin(owner.clone(), replay(valid)).await.unwrap();
            assert_eq!(resumed.parent_id(), Some(root.id()));
            assert_eq!(resumed.has_matching_pending_tool_result(), has_call);
        }
        if has_call {
            let mut moved = raw[..2].to_vec();
            if raw.last() == Some(&signed_call) {
                moved.extend([signed_tail.clone(), call.clone()]);
            } else {
                moved.push(signed_call.clone());
            }
            assert!(
                chain
                    .begin(owner.clone(), replay(&moved))
                    .await
                    .unwrap()
                    .parent_id()
                    .is_none()
            );
        }
        merged[0]["text"] = json!("edited");
        assert!(
            chain
                .begin(owner, replay(&merged))
                .await
                .unwrap()
                .parent_id()
                .is_none()
        );
    }
}

#[tokio::test]
async fn gemini_restored_call_signature_keeps_its_own_source_history_unit() {
    use serde_json::json;
    use stravia_protocol_codec::codec::google::gemini::decoder::{
        GoogleDecoder, decode_model_parts,
    };

    let chain = generation_chain().await;
    let owner = principal("gemini-source-proof");
    let question = json!({"role":"user","parts":[{"text":"question"}]});
    let call = json!({"functionCall":{"id":"c1","name":"lookup","args":{}},"thoughtSignature":"call-signature"});
    let raw = vec![
        json!({"text":"first ","thought":true}),
        json!({"text":"second","thought":true}),
        call.clone(),
    ];
    let merged = vec![json!({"text":"first second","thought":true}), call];
    let decode = |contents: serde_json::Value| {
        GoogleDecoder
            .decode_with_model(json!({"contents":contents}), "model", true)
            .unwrap()
    };
    let mut root = chain
        .begin(owner.clone(), decode(json!([question])))
        .await
        .unwrap();
    let mut response = AiResponse::new("upstream", "model");
    // 有效历史内同一条模型消息依次含完整思考、空签名载体与调用；客户端收到两片思考。
    response.items = decode(json!([{"role":"model","parts":merged}])).items;
    let mut source = generation_source();
    if let GenerationSource::Target(source) = &mut source {
        source.protocol = Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA.into());
    }
    assert!(root.stage(&mut response, &source, None));
    root.stage_gemini_delivery(decode_model_parts(raw.clone()))
        .unwrap();
    root.persist().await.unwrap();
    let replay = |parts: &[serde_json::Value]| {
        decode(json!([question, {"role":"model","parts":parts},
        {"role":"user","parts":[{"functionResponse":{"id":"c1","name":"lookup","response":{"result":"ok"}}}]}]))
    };
    let original = chain.begin(owner.clone(), replay(&raw)).await.unwrap();
    let sdk = chain.begin(owner, replay(&merged)).await.unwrap();
    for write in [&original, &sdk] {
        assert_eq!(write.parent_id(), Some(root.id()));
        assert!(write.has_matching_pending_tool_result());
        let MessageContent::Blocks(blocks) = &write.request().items[1].content else {
            panic!("model blocks")
        };
        assert!(
            matches!(&blocks[..], [ContentBlock::Thinking { thinking, signature: None }, ContentBlock::Thinking { thinking: carrier, signature: Some(sig) }, ..] if thinking == "first second" && carrier.is_empty() && sig == "call-signature")
        );
    }
    let proof = source_history_proof(original.request());
    assert_eq!(proof.units, 5);
    assert_eq!(proof, source_history_proof(sdk.request()));
    assert!(
        window::source_prefix_before_boundary(
            sdk.admission_input(),
            sdk.admission_input().items.len(),
            proof
        )
        .is_some()
    );
    assert!(
        window::source_prefix_before_boundary(
            original.admission_input(),
            original.admission_input().items.len(),
            proof
        )
        .is_some()
    );
}

#[tokio::test]
async fn gemini_wire_thought_and_marker_replay_preserves_parent_prefix() {
    use stravia_protocol_codec::codec::google::gemini::decoder::GoogleDecoder;
    use stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;

    let protocol = GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA;
    let pair = ProtocolTransform::global()
        .bind(protocol, protocol)
        .expect("Gemini pair");
    for marker_carrier in [false, true] {
        let chain = generation_chain().await;
        let owner = principal("gemini-wire-owner");
        let question = serde_json::json!({"role": "user", "parts": [{"text": "question"}]});
        let initial = GoogleDecoder
            .decode_with_model(
                serde_json::json!({"contents": [question.clone()]}),
                "model",
                false,
            )
            .expect("decode initial Gemini request");
        let mut root = chain
            .begin(owner.clone(), initial)
            .await
            .expect("begin Gemini root");
        let marker = crate::history_marker::reserve_thinking_marker();
        let thought = if marker_carrier {
            crate::history_marker::render_history_marker(&marker)
        } else {
            "native thought".to_owned()
        };
        let mut response = AiResponse::new("upstream", "model");
        response.items = vec![
            AiItem::thinking(
                thought.clone(),
                (!marker_carrier).then(|| "native-signature".into()),
            ),
            AiItem::function_call(ToolCall {
                id: "provider-call".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }),
        ];
        let wire = pair
            .encode_response(&response)
            .expect("encode actual Gemini delivery");
        let mut source = generation_source();
        if let GenerationSource::Target(source) = &mut source {
            source.protocol = Some(protocol.into());
        }
        assert!(root.stage(&mut response, &source, None));
        root.persist().await.expect("persist Gemini delivery");
        let replay = GoogleDecoder
            .decode_with_model(
                serde_json::json!({
                    "contents": [question, wire["candidates"][0]["content"].clone(), {
                        "role": "user", "parts": [{"functionResponse": {
                            "id": "provider-call", "name": "lookup", "response": {"result": "found"}
                        }}]
                    }]
                }),
                "model",
                false,
            )
            .expect("decode real Gemini client replay");
        let resumed = chain
            .begin(owner, replay)
            .await
            .expect("discover Gemini parent");
        assert_eq!(
            resumed.parent_id(),
            Some(root.id()),
            "thought/marker must participate in the same client prefix"
        );
        assert!(resumed.has_matching_pending_tool_result());
        assert_eq!(resumed.request_delta.items.len(), 1);
        let call = resumed
            .request()
            .items
            .iter()
            .find_map(AiItem::function_call_ref)
            .expect("effective parent tool call");
        let result = resumed
            .request()
            .items
            .iter()
            .rev()
            .find_map(AiItem::function_call_output_ref)
            .expect("effective continuation tool result");
        assert_eq!(call.name, "lookup");
        assert_eq!(call.id.as_str(), "provider-call");
        assert_eq!(
            result.0,
            call.id.as_str(),
            "canonical client aliases must restore the provider call/result association"
        );
        let restored_item = resumed
            .request()
            .items
            .iter()
            .find(|item| item.thinking_ref().is_some())
            .expect("effective parent keeps thought carrier");
        assert_eq!(
            restored_item.thinking_ref().unwrap(),
            (
                thought.as_str(),
                (!marker_carrier).then_some("native-signature")
            )
        );
        if !marker_carrier {
            let mut expected = restored_item.clone();
            source.thinking_source().unwrap().stamp_item(&mut expected);
            assert_eq!(
                stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(
                    restored_item
                ),
                stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(&expected),
                "native replay must retain source rather than becoming Unknown"
            );
        }
    }
}

#[tokio::test]
async fn automatic_parent_matches_gemini_reasoning_and_tool_id_replay() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let question = user_message("question");
    let mut initial = responses_request(vec![question.clone()]);
    initial.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);
    let mut root = chain
        .begin(owner.clone(), initial)
        .await
        .expect("begin root");
    let mut response = AiResponse::new("upstream", "model");
    response.items = vec![
        AiItem::thinking("summary", Some("opaque".into())),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }),
    ];
    root.stage(
        &mut response,
        &generation_source(),
        Some("upstream-response".into()),
    );
    root.persist().await.expect("persist root");
    let root_id = root.id().to_owned();

    let mut resumed_request = responses_request(vec![
        question,
        AiItem {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                    thinking: "summary".into(),
                    signature: Some("opaque".into()),
                },
                stravia_runtime_contract::protocol::ir::ContentBlock::ToolUse {
                    id: "call_client_random".into(),
                    name: "lookup".into(),
                    input: serde_json::json!({"value": 1}),
                    cache_control: None,
                },
            ]),
            tool_calls: Some(vec![stravia_runtime_contract::protocol::ir::ToolCall {
                id: "call_client_random".into(),
                name: "lookup".into(),
                arguments: "{\"value\":1}".into(),
                format: Default::default(),
            }]),
            tool_call_id: None,
            meta: None,
        },
        AiItem {
            role: Role::Tool,
            content: MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                    content_kind: Some(
                        stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                    ),
                    tool_use_id: "lookup".into(),
                    content: serde_json::Value::String("result".into()),
                    is_error: None,
                    cache_control: None,
                },
            ]),
            tool_calls: None,
            tool_call_id: Some("lookup".into()),
            meta: None,
        },
    ]);
    resumed_request.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);
    let mut resumed = chain
        .begin(owner, resumed_request)
        .await
        .expect("begin resumed request");

    assert_eq!(resumed.parent.parent_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(resumed.request_delta.items.len(), 1);
    assert_eq!(
        resumed
            .request
            .items
            .last()
            .and_then(|item| item.tool_call_id.as_deref()),
        Some("call_1")
    );

    let mut second_response = AiResponse::new("upstream-2", "model");
    second_response.items = vec![
        AiItem::thinking("second summary", Some("opaque-2".into())),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_2".into(),
            name: "lookup".into(),
            arguments: "{\"value\":2}".into(),
            format: Default::default(),
        }),
    ];
    resumed.stage(
        &mut second_response,
        &generation_source(),
        Some("upstream-response-2".into()),
    );
    resumed.persist().await.expect("persist second turn");
    let second_id = resumed.id().to_owned();

    let assistant_turn = |thinking: &str, signature: &str, id: &str, value: i64| AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::Thinking {
                thinking: thinking.into(),
                signature: Some(signature.into()),
            },
            stravia_runtime_contract::protocol::ir::ContentBlock::ToolUse {
                id: id.into(),
                name: "lookup".into(),
                input: serde_json::json!({"value": value}),
                cache_control: None,
            },
        ]),
        tool_calls: Some(vec![stravia_runtime_contract::protocol::ir::ToolCall {
            id: id.into(),
            name: "lookup".into(),
            arguments: format!(r#"{{"value":{value}}}"#),
            format: Default::default(),
        }]),
        tool_call_id: None,
        meta: None,
    };
    let tool_result = |value: &str| AiItem {
        role: Role::Tool,
        content: MessageContent::Blocks(vec![
            stravia_runtime_contract::protocol::ir::ContentBlock::ToolResult {
                content_kind: Some(
                    stravia_runtime_contract::protocol::ir::ToolResultContentKind::Json,
                ),
                tool_use_id: "lookup".into(),
                content: serde_json::Value::String(value.into()),
                is_error: None,
                cache_control: None,
            },
        ]),
        tool_calls: None,
        tool_call_id: Some("lookup".into()),
        meta: None,
    };
    let mut third_request = responses_request(vec![
        user_message("question"),
        assistant_turn("summary", "opaque", "random-1", 1),
        tool_result("result"),
        assistant_turn("second summary", "opaque-2", "random-2", 2),
        tool_result("result-2"),
    ]);
    third_request.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);
    let third = chain
        .begin(principal("owner"), third_request)
        .await
        .expect("begin third request");

    assert_eq!(third.parent.parent_id.as_deref(), Some(second_id.as_str()));
    assert_eq!(third.request_delta.items.len(), 1);
    assert!(third.has_matching_pending_tool_result());
    assert_eq!(
        third
            .request
            .items
            .last()
            .and_then(|item| item.tool_call_id.as_deref()),
        Some("call_2")
    );
}

#[tokio::test]
async fn automatic_parent_matches_anthropic_output_replayed_as_responses_items() {
    let chain = GenerationChain::from_turn_chain(
        Arc::new(crate::turn_chain::test_store().await),
        None,
        crate::runtime_cache::RuntimeCache::local(16 * 1024 * 1024),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("owner");
    let question = user_message("question");
    let mut initial = responses_request(vec![question.clone()]);
    // The client receives Responses OUTPUT throughout this leg; Anthropic is
    // the provider source, not the client ingress protocol.
    initial.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    let mut root = chain
        .begin(owner.clone(), initial)
        .await
        .expect("begin Responses client root with Anthropic source");
    let mut response = AiResponse::new("upstream", "model");
    response.items = vec![
        AiItem::thinking("reasoning", Some("opaque".into())),
        AiItem::output_text("answer"),
        AiItem::function_call(stravia_runtime_contract::protocol::ir::ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }),
    ];
    let mut source = generation_source();
    if let GenerationSource::Target(source) = &mut source {
        source.protocol = Some(ANTHROPIC_MESSAGES_2023_06_01.into());
    }
    root.stage(&mut response, &source, Some("upstream-response".into()));
    root.persist().await.expect("persist Anthropic root");
    let root_id = root.id().to_owned();

    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .expect("Responses pair");
    let wire = pair
        .encode_response(&response)
        .expect("format actual Responses OUTPUT");
    assert!(wire["output"].as_array().unwrap().iter().any(|item| {
        item["type"] == "reasoning"
            && item["content"][0]["text"] == "reasoning"
            && item.get("encrypted_content").is_none()
    }));
    let mut input = vec![serde_json::json!({"role": "user", "content": "question"})];
    input.extend(wire["output"].as_array().unwrap().iter().cloned());
    input.push(serde_json::json!({"role": "user", "content": "follow-up"}));
    let mut resumed_request = pair
        .decode_request(serde_json::json!({
            "model": "model", "input": input,
        }))
        .expect("decode real Responses client replay");
    resumed_request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
    resumed_request.parameters.session.id = Some("responses-session".into());
    let resumed = chain
        .begin(owner, resumed_request)
        .await
        .expect("begin Responses replay");

    assert_eq!(resumed.parent.parent_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(resumed.request_delta.items.len(), 1);
    let original_thought = resumed
        .request()
        .items
        .iter()
        .find(|item| item.thinking_ref().is_some())
        .expect("verified client prefix restores original provider Thinking");
    assert_eq!(
        original_thought.thinking_ref(),
        Some(("reasoning", Some("opaque")))
    );
    let mut expected = original_thought.clone();
    source.thinking_source().unwrap().stamp_item(&mut expected);
    assert_eq!(
        stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(original_thought),
        stravia_runtime_contract::thinking_provenance::ThinkingSource::from_item(&expected)
    );
}

#[test]
fn open_responses_projects_stamped_graph_ids_and_resolves_them() {
    let mut response = AiResponse::new("resp_saved", "model");
    response.items = vec![AiItem::output_text("saved answer")];
    let output = freeze_items(
        project_client_history(OPEN_RESPONSES_2026_04_24, &response, &mut []).expect("project"),
    );
    let id = output[0].id_ref().expect("stamped id").to_owned();
    assert_eq!(
        stravia_protocol_codec::codec::open_responses::formatter::response_id_from_gateway_item_id(
            &id
        ),
        Some(response.id.clone())
    );

    let mut request_items = vec![AiItem {
        role: Role::User,
        content: MessageContent::Text(String::new().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"__open_responses_item_reference": id}),
            ),
        ),
    }];
    resolve_protocol_item_references(OPEN_RESPONSES_2026_04_24, &mut request_items, &output)
        .expect("resolve");
    assert_eq!(request_items[0].content.to_text(), "saved answer");
    assert_eq!(
        request_items[0].id_ref().map(str::to_owned),
        output[0].id_ref().map(str::to_owned)
    );
}

#[test]
fn requested_item_reference_rejects_semantic_conflicts_but_accepts_identical_history() {
    let saved = AiItem::output_text("saved answer").with_graph_metadata(
        Some("msg_saved".into()),
        None,
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let reference = || AiItem {
        role: Role::User,
        content: MessageContent::Text(std::sync::Arc::new(String::new())),
        tool_calls: None,
        tool_call_id: None,
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"__open_responses_item_reference": "msg_saved"}),
            ),
        ),
    };
    let mut conflicting = AiItem::output_text("different answer");
    conflicting.set_graph_metadata(
        Some("msg_saved".into()),
        None,
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let mut requested = vec![reference()];
    assert_eq!(
        resolve_protocol_item_references(
            OPEN_RESPONSES_2026_04_24,
            &mut requested,
            &[saved.clone().into(), conflicting.into()]
        )
        .expect_err("conflicting interpretations are ambiguous"),
        "item_reference_ambiguous",
    );
    let mut requested = vec![reference()];
    resolve_protocol_item_references(
        OPEN_RESPONSES_2026_04_24,
        &mut requested,
        &[saved.clone().into(), saved.clone().into()],
    )
    .expect("identical history can repeat");
    assert_eq!(requested[0].content.to_text(), "saved answer");

    let mut commentary = saved.clone();
    commentary
        .meta
        .as_mut()
        .expect("graph metadata")
        .insert_extension("phase", serde_json::json!("commentary"))
        .expect("phase extension");
    let mut final_answer = saved.clone();
    final_answer
        .meta
        .as_mut()
        .expect("graph metadata")
        .insert_extension("phase", serde_json::json!("final_answer"))
        .expect("phase extension");
    let mut requested = vec![reference()];
    assert_eq!(
        resolve_protocol_item_references(
            OPEN_RESPONSES_2026_04_24,
            &mut requested,
            &[commentary.into(), final_answer.into()]
        )
        .expect_err("phase changes model-visible meaning"),
        "item_reference_ambiguous",
    );

    let mut unrelated = AiItem::output_text("unrelated");
    unrelated.set_graph_metadata(
        Some("msg_unrequested".into()),
        None,
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let mut other = AiItem::output_text("conflict");
    other.set_graph_metadata(
        Some("msg_unrequested".into()),
        None,
        stravia_runtime_contract::protocol::ir::AiItemProvenance::Provider,
        stravia_runtime_contract::protocol::ir::AiItemAudience::Client,
    );
    let mut requested = vec![reference()];
    resolve_protocol_item_references(
        OPEN_RESPONSES_2026_04_24,
        &mut requested,
        &[saved.into(), unrelated.into(), other.into()],
    )
    .expect("unrequested identities must not affect resolution");
}

#[test]
fn shared_windows_compare_canonical_units_across_item_grouping() {
    let grouped: AiItem = serde_json::from_value(serde_json::json!({
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "reason", "signature": null},
            {"type": "text", "text": "answer"}
        ]
    }))
    .unwrap();
    let grouped = freeze_items(vec![grouped]);
    let split = vec![
        AiItem::thinking("reason", None),
        AiItem::output_text("answer"),
    ];
    assert!(items_equal(&grouped, &split));
    assert!(items_equal(&split, &grouped));
    let different = vec![
        AiItem::thinking("reason", None),
        AiItem::output_text("different"),
    ];
    assert!(!items_equal(&grouped, &different));
}

#[test]
fn chat_projects_flattened_assistant_history() {
    let mut response = AiResponse::new("chat", "model");
    response.items = vec![
        AiItem::thinking("scratch", None),
        AiItem::output_text("answer"),
    ];
    let output = project_client_history(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, &response, &mut [])
        .expect("project");
    assert_eq!(output.len(), 1);
    assert_eq!(output[0].role, Role::Assistant);
    assert!(matches!(
        &output[0].content,
        MessageContent::Blocks(blocks)
            if blocks.iter().any(|block| matches!(block, ContentBlock::Thinking { .. }))
            && blocks.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if text.as_str() == "answer"))
    ));
}

#[test]
fn anthropic_projects_reasoning_as_unsigned_thinking_and_keeps_native_signature() {
    let mut response = AiResponse::new("ant", "model");
    response.items = vec![
        AiItem::reasoning(
            vec!["summary".into()],
            vec!["readable content".into()],
            Some("responses-cipher".into()),
        ),
        AiItem::thinking("native thought", Some("native-signature".into())),
        AiItem::function_call(ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }),
    ];
    let output =
        project_client_history(ANTHROPIC_MESSAGES_2023_06_01, &response, &mut []).expect("project");
    assert_eq!(output.len(), 1);
    let MessageContent::Blocks(blocks) = &output[0].content else {
        panic!("expected blocks");
    };
    let thoughts = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking {
                thinking,
                signature,
            } => Some((thinking.as_str(), signature.as_deref())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        thoughts,
        vec![
            ("summary\nreadable content", None),
            ("native thought", Some("native-signature"))
        ]
    );
    assert!(
        !serde_json::to_string(&output)
            .unwrap()
            .contains("responses-cipher")
    );
}

#[test]
fn gemini_rewrites_tool_ids_across_the_client_prefix() {
    let mut prefix = vec![AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "lookup".into(),
            input: serde_json::json!({"value": 1}),
            cache_control: None,
        }]),
        tool_calls: Some(vec![ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }]),
        tool_call_id: None,
        meta: None,
    }];
    let parent = ActiveGenerationChain {
        parent_client_context: Some(history_context_hash_with_count(&prefix)),
        parent_client_items: freeze_slice(&prefix).into(),
        ..Default::default()
    };
    let mut response = AiResponse::new("gemini", "model");
    response.items = vec![AiItem::output_text("done")];
    let output = project_client_history(
        GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA,
        &response,
        &mut prefix,
    )
    .expect("project");
    let MessageContent::Blocks(blocks) = &prefix[0].content else {
        panic!("expected blocks");
    };
    let ContentBlock::ToolUse { id, .. } = &blocks[0] else {
        panic!("expected tool use");
    };
    assert!(stravia_runtime_contract::identifier::valid_digest_id(id));
    assert_eq!(prefix[0].tool_calls.as_ref().unwrap()[0].id, *id);
    assert_eq!(output.len(), 1);

    let mut delta = responses_request(vec![user_message("next")]);
    delta.meta.source_protocol = Some(GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);
    let projected = project_client_commit(&parent, &delta, &response).unwrap();
    assert!(items_equal(&projected.client_items[..1], &prefix));
    assert!(!items_equal(&parent.parent_client_items, &prefix));
    assert_eq!(
        projected.client_history.context_fingerprint,
        history_context_fingerprint(&projected.client_items)
    );
}

#[test]
fn projection_uses_longer_verified_admission_and_falls_back_on_edits() {
    let mut admitted = vec![
        user_message("parent"),
        AiItem::output_text("answer"),
        user_message("delta"),
    ];
    let input = freeze_slice(&admitted);
    let (hash, units) = history_context_hash_with_count(&input[..2]);
    let inherited = Some((2, hash, units));
    let (hash, units) = history_context_hash_with_count(&admitted);
    let cache = AdmissionHashCache {
        controls_hash: [0; 32],
        hash,
        units,
    };
    assert_eq!(
        projection_prefix(inherited, &input, &admitted, cache),
        Some((3, hash, units))
    );
    admitted[2] = user_message("different");
    assert_eq!(
        projection_prefix(inherited, &input, &admitted, cache),
        inherited
    );
    assert_eq!(projection_prefix(None, &input, &admitted, cache), None);
}

#[test]
fn chat_rejects_item_references() {
    let mut items = vec![AiItem {
        role: Role::User,
        content: MessageContent::Text(String::new().into()),
        tool_calls: None,
        tool_call_id: None,
        meta: Some(
            stravia_runtime_contract::protocol::ir::AiItemMetadata::boxed(
                serde_json::json!({"__open_responses_item_reference": "msg_saved"}),
            ),
        ),
    }];
    let error =
        resolve_protocol_item_references(OPENAI_COMPATIBLE_CHAT_COMPLETIONS_V1, &mut items, &[])
            .expect_err("item references are Open Responses only");
    assert_eq!(error, "item_reference_not_found");
}

#[test]
fn inherited_digest_is_not_reused_after_an_effective_prefix_edit() {
    let history = vec![user_message("original"), AiItem::output_text("answer")];
    let parent = ActiveGenerationChain {
        parent_client_context: Some(history_context_hash_with_count(&history)),
        parent_client_items: freeze_slice(&history).into(),
        ..Default::default()
    };
    let mut items = history;
    items.push(user_message("next"));
    let full = stravia_runtime_contract::protocol::ir::canonical::history_context_hash;
    assert_eq!(parent.request_context_hash(&items), full(&items));
    let original = full(&items);
    items[0] = user_message("rewritten by hook");
    assert_ne!(full(&items), original);
    assert_eq!(parent.request_context_hash(&items), full(&items));
    assert_eq!(parent.request_context_hash(&items[..1]), full(&items[..1]));
}

#[test]
fn shared_history_detaches_only_mutated_items() {
    let parent = ActiveGenerationChain {
        parent_client_items: freeze_items(vec![
            user_message("parent"),
            AiItem::output_text("parent answer"),
        ])
        .into(),
        ..Default::default()
    };
    let parent_snapshot = serde_json::to_value(owned_items(&parent.parent_client_items)).unwrap();
    let delta = Arc::new(responses_request(vec![user_message("next")]));
    let mut response = AiResponse::new("upstream", "model");
    response.push_output_text("answer");
    let mut projected = project_client_commit(&parent, &delta, &response).unwrap();
    assert!(
        projected.client_items[..2]
            .iter()
            .zip(parent.parent_client_items.iter())
            .all(|(left, right)| left.shares_allocation(right)),
        "an unchanged parent prefix must stay shared, not be copied"
    );
    assert!(
        projected.client_delta_items[0].shares_allocation(&projected.client_items[2]),
        "the persisted delta and the client window must share item handles"
    );
    *projected.client_items[0].make_mut() = user_message("edited");
    assert_eq!(
        serde_json::to_value(owned_items(&parent.parent_client_items)).unwrap(),
        parent_snapshot,
        "detaching a projected item must not mutate the parent window"
    );
}

#[test]
fn shared_gemini_projection_keeps_unchanged_items_shared() {
    let mut parent_item = AiItem {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: "lookup".into(),
            input: serde_json::json!({"value": 1}),
            cache_control: None,
        }]),
        tool_calls: Some(vec![ToolCall {
            id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"value\":1}".into(),
            format: Default::default(),
        }]),
        tool_call_id: None,
        meta: None,
    };
    crate::generation_chain::project::normalize_gemini_client_tool_ids(std::iter::once(
        &mut parent_item,
    ));
    let parent = ActiveGenerationChain {
        parent_client_items: freeze_items(vec![parent_item]).into(),
        ..Default::default()
    };
    let mut request = responses_request(vec![user_message("next")]);
    request.meta.source_protocol =
        Some(stravia_runtime_contract::protocol::ids::GOOGLE_GEMINI_GENERATE_CONTENT_V1BETA);
    let delta = Arc::new(request);
    let mut response = AiResponse::new("gemini", "model");
    response.push_output_text("answer");
    let projected = project_client_commit(&parent, &delta, &response).unwrap();
    assert!(
        projected.client_items[0].shares_allocation(&parent.parent_client_items[0]),
        "an already-normalized Gemini item must keep its shared allocation",
    );
    assert!(
        projected.client_delta_items[0].shares_allocation(&projected.client_items[1]),
        "an unchanged Gemini delta must keep its shared allocation",
    );
}

#[test]
fn frozen_history_keeps_the_public_wire_shape() {
    let mut response = AiResponse::new("response", "model");
    response.push_output_text("hello");
    response
        .vendor
        .ingress
        .insert("vendor_field".into(), serde_json::json!({"n": 1}));
    assert_eq!(
        serde_json::to_value(FrozenResponse::new(response.clone())).unwrap(),
        serde_json::to_value(&response).unwrap(),
    );
    let item = AiItem::output_text("hello");
    assert_eq!(
        serde_json::to_value(FrozenItem::new(item.clone())).unwrap(),
        serde_json::to_value(&item).unwrap(),
    );
}

#[test]
fn persisted_mutations_share_one_wire_shape_for_borrowed_and_frozen_items() {
    let items = vec![user_message("history body")];
    let borrowed = EffectiveHistoryMutation::Replace {
        items: HistoryItems::borrowed(&items),
    };
    let frozen = EffectiveHistoryMutation::Replace {
        items: freeze_items(items.clone()).into(),
    };
    let wire = serde_json::to_value(&borrowed).expect("borrowed mutation");
    assert_eq!(wire, serde_json::to_value(&frozen).unwrap());
    let EffectiveHistoryMutation::Replace {
        items: borrowed_items,
    } = &borrowed
    else {
        panic!("replace mutation");
    };
    let HistoryItems::Borrowed(slice) = borrowed_items else {
        panic!("borrowed mutation items");
    };
    assert_eq!(
        slice.as_ptr(),
        items.as_ptr(),
        "persisting an owned request must borrow its items instead of freezing a copy",
    );
    let decoded: EffectiveHistoryMutation<'static> =
        serde_json::from_value(wire).expect("decode mutation");
    let EffectiveHistoryMutation::Replace { items } = decoded else {
        panic!("replace mutation");
    };
    assert!(matches!(&items, HistoryItems::Frozen(_)));
    assert_eq!(items.as_shared()[0].content.to_text(), "history body");
}

#[tokio::test]
async fn responses_continuation_preserves_configuration_update_across_turns() {
    let pair = ProtocolTransform::global()
        .bind(OPEN_RESPONSES_2026_04_24, OPEN_RESPONSES_2026_04_24)
        .unwrap();
    let chain = test_chain().await;
    let principal = principal("a");

    // Turn 1: base effort = low
    let turn1_req = pair
        .decode_request(serde_json::json!({
            "model": "gpt-6.3-astra",
            "reasoning": { "effort": "low", "summary": "auto" },
            "input": [
                { "role": "user", "content": [{ "type": "input_text", "text": "turn 1" }] }
            ]
        }))
        .expect("decode turn 1");
    let mut turn1 = chain
        .begin(principal.clone(), turn1_req)
        .await
        .expect("begin turn 1");
    turn1.admit_user_prompt().await.expect("admit turn 1");
    let mut turn1_resp = AiResponse::new("resp_t1", "gpt-6.3-astra");
    turn1_resp.push_output_text("reply 1");
    assert!(turn1.stage(
        &mut turn1_resp,
        &GenerationSource::Hook {
            protocol: OPEN_RESPONSES_2026_04_24,
        },
        None,
    ));
    let turn1_id = turn1.id().to_owned();
    turn1.persist().await.expect("persist turn 1");

    // Turn 2: previous_response_id + inline configuration_update(xhigh), top-level stays low
    let turn2_req = pair
        .decode_request(serde_json::json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": turn1_id,
            "reasoning": { "effort": "low", "summary": "auto" },
            "input": [
                { "type": "configuration_update", "reasoning": { "effort": "xhigh" } },
                { "role": "user", "content": [{ "type": "input_text", "text": "turn 2" }] }
            ]
        }))
        .expect("decode turn 2");
    let mut turn2 = chain
        .begin(principal.clone(), turn2_req)
        .await
        .expect("begin turn 2");
    turn2.admit_user_prompt().await.expect("admit turn 2");
    assert_eq!(
        turn2.request().reasoning.level,
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Low)
    );
    assert_eq!(turn2.request().items.len(), 4);
    assert!(turn2.request().items[2].is_configuration_update());
    assert_eq!(
        turn2.request().items[2]
            .configuration_update_ref()
            .and_then(|u| u.reasoning.as_ref())
            .and_then(|r| r.level),
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Xhigh)
    );
    let mut turn2_resp = AiResponse::new("resp_t2", "gpt-6.3-astra");
    turn2_resp.push_output_text("reply 2");
    assert!(turn2.stage(
        &mut turn2_resp,
        &GenerationSource::Hook {
            protocol: OPEN_RESPONSES_2026_04_24,
        },
        None,
    ));
    let turn2_id = turn2.id().to_owned();
    turn2.persist().await.expect("persist turn 2");

    // Turn 3: continuation without another configuration_update inherits turn 2's inline update
    let turn3_req = pair
        .decode_request(serde_json::json!({
            "model": "gpt-6.3-astra",
            "previous_response_id": turn2_id,
            "reasoning": { "effort": "low", "summary": "auto" },
            "input": [
                { "role": "user", "content": [{ "type": "input_text", "text": "turn 3" }] }
            ]
        }))
        .expect("decode turn 3");
    let turn3 = chain
        .begin(principal, turn3_req)
        .await
        .expect("begin turn 3");
    assert_eq!(
        turn3.request().reasoning.level,
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Low)
    );
    assert_eq!(turn3.request().items.len(), 6);
    assert!(turn3.request().items[2].is_configuration_update());
    assert_eq!(
        turn3
            .request()
            .effective_configuration_update()
            .and_then(|u| u.reasoning)
            .and_then(|r| r.level),
        Some(stravia_runtime_contract::thinking::ThinkingLevel::Xhigh)
    );
}
