use super::*;
use stravia_admin::GatewayAdminExt;

#[tokio::test]
async fn minimax_profiles_generate_and_edit_owned_images_through_base() -> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    let upstream = LocalUpstream::start().await?;
    let client = harness.connect().await;
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());
    let response = |encoded: &str| json!({"data":[{"b64_json":encoded}],"output_format":"png"});
    let mut first_reference = None;

    for profile in [
        "minimax",
        "minimax-cn",
        "minimax-coding-plan",
        "minimax-cn-coding-plan",
    ] {
        let model = "future-image-model-not-h3";
        let provider = create_provider(
            &harness.gateway,
            profile,
            profile,
            &format!("{}/gateway/anthropic/v1", upstream.url),
            "anthropic-messages",
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id":model,
                        "capabilities":["media_image"],
                        "modalities":{"input":["text","image"],"output":["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;
        upstream
            .push_json(
                "/gateway/v1/images/generations",
                StatusCode::OK,
                response(PNG_BASE64),
            )
            .await;
        let generated = call_generate(
            &client,
            &route.model_id,
            json!({
                "type":"image",
                "input":{"prompt":"a controlled image","aspect_ratio":"16:9","resolution":"4K"}
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width":1,"height":1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        assert_eq!(reader.artifact.mime_type, "image/png");
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        let stored = tokio::fs::read(path).await?;
        assert_eq!(stored, expected_bytes);
        assert!(
            store
                .open(&Principal::new("another-principal"), &artifact_id)
                .await
                .is_err()
        );
        if first_reference.is_none() {
            first_reference = Some(reference);
            upstream
                .push_json(
                    "/gateway/v1/images/generations",
                    StatusCode::OK,
                    response(&second_base64),
                )
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type":"image","input":{"prompt":"second image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();
            upstream
                .push_json(
                    "/gateway/v1/images/edits",
                    StatusCode::OK,
                    response(PNG_BASE64),
                )
                .await;
            let edited = call_generate(&client,
                &route.model_id, json!({
                "type":"image",
                "input":{"prompt":"edit both images","reference_images":[first_reference.as_ref().unwrap(),second_reference],"aspect_ratio":"16:9","resolution":"4K"}
            })).await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let requests = upstream.requests().await;
    assert_eq!(requests.len(), 6);
    for request in &requests {
        assert_eq!(
            request.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert_eq!(request.body["model"], "future-image-model-not-h3");
        assert_eq!(request.body["n"], 1);
        assert_eq!(request.body["stream"], false);
        assert_eq!(request.body["response_format"], "b64_json");
        assert_eq!(request.body["output_format"], "jpeg");
        assert!(!request.body.to_string().contains("stravia://"));
        if request.body["prompt"] != "second image" {
            assert_eq!(request.body["aspect_ratio"], "16:9");
            assert_eq!(request.body["area"], "4K");
        }
    }
    assert_eq!(requests[0].path, "/gateway/v1/images/generations");
    assert_eq!(requests[1].path, "/gateway/v1/images/generations");
    assert_eq!(requests[2].path, "/gateway/v1/images/edits");
    assert_eq!(
        requests[2].body["images"],
        json!([
            {"image_url":format!("data:image/png;base64,{PNG_BASE64}")},
            {"image_url":format!("data:image/png;base64,{second_base64}")}
        ])
    );
    assert!(
        requests[3..]
            .iter()
            .all(|request| request.path == "/gateway/v1/images/generations")
    );
    Ok(())
}

#[tokio::test]
async fn volcengine_profiles_discover_generate_and_edit_owned_images_through_base()
-> anyhow::Result<()> {
    let upstream = LocalUpstream::start().await?;
    let text_catalog_models = json!({
        "doubao-seed-2-0-pro": {
            "id": "doubao-seed-2-0-pro",
            "name": "Doubao Seed 2.0 Pro",
            "tool_call": true,
            "temperature": true,
            "modalities": { "input": ["text"], "output": ["text"] },
            "limit": { "context": 256000, "output": 8192 },
            "cost": { "input": 1.0, "output": 2.0 }
        }
    });
    let providers_index = json!({
        "volcengine": {
            "id": "volcengine",
            "name": "Volcengine Ark",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/v3", upstream.url)
        },
        "volcengine-coding-plan": {
            "id": "volcengine-coding-plan",
            "name": "Volcengine Coding Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/coding/v3", upstream.url)
        },
        "volcengine-agent-plan": {
            "id": "volcengine-agent-plan",
            "name": "Volcengine Agent Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/plan/v3", upstream.url)
        },
        "volcengine-token-plan": {
            "id": "volcengine-token-plan",
            "name": "Volcengine Token Plan",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/api/plan/v3", upstream.url)
        },
        "byteplus": {
            "id": "byteplus",
            "name": "BytePlus ModelArk",
            "npm": "@ai-sdk/openai-compatible",
            "api": format!("{}/byteplus/api/v3", upstream.url)
        }
    });
    let catalog_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let catalog_url = format!("http://{}", catalog_listener.local_addr()?);
    let catalog_app = Router::new()
        .route(
            "/version.json",
            axum::routing::get(|| async {
                Json(json!({"revision": "rev-1", "generated_at": "2026-11-21T00:00:00Z"}))
            }),
        )
        .route(
            "/models.json",
            axum::routing::get(|| async {
                Json(json!({
                    "bytedance/doubao-seed-2-0-pro": {
                        "id": "bytedance/doubao-seed-2-0-pro",
                        "name": "Doubao Seed 2.0 Pro",
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "limit": { "context": 256000, "output": 8192 },
                        "cost": { "input": 1.0, "output": 2.0 }
                    }
                }))
            }),
        )
        .route(
            "/providers.json",
            axum::routing::get({
                let providers_index = providers_index.clone();
                move || {
                    let body = providers_index.clone();
                    async move { Json(body) }
                }
            }),
        )
        .route(
            "/providers/{profile}/models.json",
            axum::routing::get({
                let text_catalog_models = text_catalog_models.clone();
                move || {
                    let body = text_catalog_models.clone();
                    async move { Json(body) }
                }
            }),
        );
    let _catalog_server = tokio::spawn(async move {
        axum::serve(catalog_listener, catalog_app)
            .await
            .expect("serve controlled volcengine catalog");
    });

    let harness = TestHarness::new_with_catalog(Some(catalog_url)).await?;
    harness.gateway.catalog_sync.refresh().await?;
    let client = harness.connect().await;

    // 1) Standard Volcengine Ark discovery merges dynamic /api/v3/models image models
    //    with existing catalog text models and preserves image_to_image input support.
    let ark_provider = create_provider(
        &harness.gateway,
        "volcengine-ark",
        "volcengine",
        &format!("{}/api/v3", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/api/v3/models",
            StatusCode::OK,
            json!({
                "object": "list",
                "data": [
                    {
                        "id": "doubao-seedream-5-5-261028",
                        "domain": "ImageGeneration",
                        "api_supported": {"images/generations": true},
                        "modalities": {
                            "input_modalities": ["text", "image"],
                            "output_modalities": ["image"]
                        },
                        "task_type": ["text_to_image", "image_to_image"]
                    },
                    {
                        "id": "doubao-seedream-4-0-20260415",
                        "domain": "ImageGeneration"
                    }
                ]
            }),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&ark_provider.id)
        .await?;
    let seedream_55 = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seedream-5-5-261028")
        .await?;
    assert_eq!(
        seedream_55.metadata.modalities.as_ref().unwrap().input,
        vec!["text".to_string(), "image".to_string()]
    );
    assert_eq!(
        seedream_55.metadata.modalities.as_ref().unwrap().output,
        vec!["image".to_string()]
    );
    let seedream_40 = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seedream-4-0-20260415")
        .await?;
    assert_eq!(
        seedream_40.metadata.modalities.as_ref().unwrap().input,
        vec!["text".to_string()]
    );
    assert_eq!(
        seedream_40.metadata.modalities.as_ref().unwrap().output,
        vec!["image".to_string()]
    );
    let text_model = harness
        .gateway
        .admin()
        .get_provider_model(&ark_provider.id, "doubao-seed-2-0-pro")
        .await?;
    assert_eq!(
        text_model.metadata.modalities.as_ref().unwrap().output,
        vec!["text".to_string()]
    );

    // 2) Coding Plan (/api/coding/v3) does not expose /images/generations, so discovery
    //    must not advertise uncallable image models.
    let coding_provider = create_provider(
        &harness.gateway,
        "volcengine-coding",
        "volcengine-coding-plan",
        &format!("{}/api/coding/v3", upstream.url),
        "openai-compatible",
    )
    .await?;
    harness
        .gateway
        .admin()
        .sync_provider_models(&coding_provider.id)
        .await?;
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&coding_provider.id, "doubao-seed-2-0-pro")
            .await
            .is_ok()
    );
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&coding_provider.id, "doubao-seedream-5-5-261028")
            .await
            .is_err()
    );

    // 3) Agent Plan (/api/plan) tolerates 404 on /api/plan/v3/models without failing sync.
    let agent_plan_provider = create_provider(
        &harness.gateway,
        "volcengine-agent",
        "volcengine-agent-plan",
        &format!("{}/api/plan", upstream.url),
        "anthropic-messages",
    )
    .await?;
    upstream
        .push_json(
            "/api/plan/v3/models",
            StatusCode::NOT_FOUND,
            json!({"error": {"code": "NotFound", "message": "not found"}}),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&agent_plan_provider.id)
        .await?;
    assert!(
        harness
            .gateway
            .admin()
            .get_provider_model(&agent_plan_provider.id, "doubao-seed-2-0-pro")
            .await
            .is_ok()
    );

    // 4) End-to-end image generation + single/multi-reference editing across profiles.
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());

    let cases = [
        (
            "volcengine",
            format!("{}/api/v3", upstream.url),
            "openai-compatible",
            "doubao-seedream-5-5-261028",
            "/api/v3/images/generations",
            true,
        ),
        (
            "volcengine-agent-plan",
            format!("{}/api/plan", upstream.url),
            "anthropic-messages",
            "doubao-seedream-5.5",
            "/api/plan/v3/images/generations",
            false,
        ),
        (
            "volcengine-token-plan",
            format!("{}/api/plan/v3", upstream.url),
            "openai-compatible",
            "doubao-seedream-5.0-pro",
            "/api/plan/v3/images/generations",
            true,
        ),
        (
            "byteplus",
            format!("{}/byteplus/api/v3", upstream.url),
            "openai-compatible",
            "dola-seedream-5-0-pro-260628",
            "/byteplus/api/v3/images/generations",
            false,
        ),
    ];

    let mut first_reference = None;
    for (profile, base_url, protocol, model, expected_path, include_output_format) in cases {
        let provider = create_provider(
            &harness.gateway,
            &format!("{profile}-gen"),
            profile,
            &base_url,
            protocol,
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "capabilities": ["media_image"],
                        "modalities": {"input": ["text", "image"], "output": ["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-volc-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;

        let response = |encoded: &str| {
            if include_output_format {
                json!({
                    "data": [{"b64_json": encoded, "output_format": "png"}],
                    "usage": {"generated_images": 1, "output_tokens": 16384, "total_tokens": 16384}
                })
            } else {
                json!({"data": [{"b64_json": encoded}]})
            }
        };

        upstream
            .push_json(expected_path, StatusCode::OK, response(PNG_BASE64))
            .await;
        let generated = call_generate(
            &client,
                &route.model_id,
            json!({
                "type": "image",
                "input": {"prompt": "a controlled volc image", "aspect_ratio": "16:9", "resolution": "4K"}
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width": 1, "height": 1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        assert_eq!(reader.artifact.mime_type, "image/png");
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        assert_eq!(tokio::fs::read(path).await?, expected_bytes);
        assert!(
            store
                .open(&Principal::new("another-principal"), &artifact_id)
                .await
                .is_err()
        );

        if first_reference.is_none() {
            first_reference = Some(reference);
            upstream
                .push_json(expected_path, StatusCode::OK, response(&second_base64))
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type": "image", "input": {"prompt": "second volc image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();

            // Multi-image editing uses the same /images/generations endpoint with image array.
            upstream
                .push_json(expected_path, StatusCode::OK, response(PNG_BASE64))
                .await;
            let edited = call_generate(
                &client,
                &route.model_id,
                json!({
                    "type": "image",
                    "input": {
                        "prompt": "edit both volc images",
                        "reference_images": [first_reference.as_ref().unwrap(), second_reference],
                        "aspect_ratio": "16:9",
                        "resolution": "4K"
                    }
                }),
            )
            .await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let post_requests: Vec<_> = upstream
        .requests()
        .await
        .into_iter()
        .filter(|request| request.path.ends_with("/images/generations"))
        .collect();
    assert_eq!(post_requests.len(), 6);
    for request in &post_requests {
        assert_eq!(
            request.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert_eq!(request.body["response_format"], "b64_json");
        assert!(request.body.get("stream").is_none());
        assert!(request.body.get("output_format").is_none());
        assert!(!request.body.to_string().contains("stravia://"));
        if request.body["prompt"] == "second volc image" {
            assert!(request.body.get("size").is_none());
        } else {
            assert_eq!(request.body["size"], "2816x1584");
        }
    }
    assert_eq!(post_requests[0].path, "/api/v3/images/generations");
    assert_eq!(post_requests[1].path, "/api/v3/images/generations");
    assert_eq!(post_requests[2].path, "/api/v3/images/generations");
    assert_eq!(
        post_requests[2].body["image"],
        json!([
            format!("data:image/png;base64,{PNG_BASE64}"),
            format!("data:image/png;base64,{second_base64}")
        ])
    );
    assert_eq!(post_requests[3].path, "/api/plan/v3/images/generations");
    assert_eq!(post_requests[4].path, "/api/plan/v3/images/generations");
    assert_eq!(post_requests[5].path, "/byteplus/api/v3/images/generations");
    Ok(())
}

#[tokio::test]
async fn alibaba_profiles_discover_generate_and_edit_owned_images_through_base()
-> anyhow::Result<()> {
    let harness = TestHarness::new().await?;
    let upstream = LocalUpstream::start().await?;
    let client = harness.connect().await;
    let expected_bytes = base64::engine::general_purpose::STANDARD.decode(PNG_BASE64)?;
    let mut second_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3).write_to(&mut second_png, image::ImageFormat::Png)?;
    let second_base64 = base64::engine::general_purpose::STANDARD.encode(second_png.into_inner());

    // Seed offline catalog scopes for alibaba-cn (text only) and alibaba-token-plan-cn
    // (text + catalog-declared image model).
    seed_provider_scope(
        harness._data_dir.path(),
        "alibaba-cn",
        &serde_json::to_vec(&json!({
            "qwen-plus": {
                "id": "qwen-plus",
                "name": "Qwen Plus",
                "modalities": { "input": ["text"], "output": ["text"] }
            }
        }))?,
    )?;
    seed_provider_scope(
        harness._data_dir.path(),
        "alibaba-token-plan-cn",
        &serde_json::to_vec(&json!({
            "qwen3.8-max": {
                "id": "qwen3.8-max",
                "name": "Qwen 3.8 Max",
                "modalities": { "input": ["text"], "output": ["text"] }
            },
            "qwen-image-2.0-pro": {
                "id": "qwen-image-2.0-pro",
                "name": "Qwen Image 2.0 Pro",
                "modalities": { "input": ["text", "image"], "output": ["image"] }
            }
        }))?,
    )?;

    // 1) Standard Alibaba (China) discovery merges dynamic /api/v1/models image models
    //    with catalog text models and preserves image input capability from request_modality.
    let cn_provider = create_provider(
        &harness.gateway,
        "alibaba-cn-discovery",
        "alibaba-cn",
        &format!("{}/bailian/compatible-mode/v1", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/bailian/api/v1/models",
            StatusCode::OK,
            json!({
                "output": {
                    "total": 4,
                    "page_size": 100,
                    "models": [
                        {
                            "model": "qwen-image-3.0-pro",
                            "name": "Qwen-Image-3.0-Pro",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Image", "Text"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "z-image-turbo",
                            "name": "Z-Image-Turbo",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text"],
                                "response_modality": ["Text", "Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "wanx-v1",
                            "name": "wanx-t2i",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        },
                        {
                            "model": "kling/kling-v3-image-generation",
                            "name": "Kling Image 3.0",
                            "capabilities": ["IG"],
                            "inference_metadata": {
                                "request_modality": ["Text", "Image"],
                                "response_modality": ["Image"]
                            },
                            "inference_offline_info": null
                        }
                    ]
                }
            }),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&cn_provider.id)
        .await?;
    let cn_models = harness
        .gateway
        .admin()
        .list_provider_models(&cn_provider.id)
        .await?
        .models;
    assert!(cn_models.iter().any(|m| m.id == "qwen-image-3.0-pro"));
    let qwen_img = harness
        .gateway
        .admin()
        .get_provider_model(&cn_provider.id, "qwen-image-3.0-pro")
        .await?;
    assert_eq!(
        serde_json::to_value(&qwen_img.metadata.modalities)?,
        json!({"input": ["text", "image"], "output": ["image"]})
    );
    assert!(cn_models.iter().any(|m| m.id == "z-image-turbo"));
    let z_img = harness
        .gateway
        .admin()
        .get_provider_model(&cn_provider.id, "z-image-turbo")
        .await?;
    assert_eq!(
        serde_json::to_value(&z_img.metadata.modalities)?,
        json!({"input": ["text"], "output": ["image"]})
    );
    assert!(
        cn_models.iter().any(|m| m.id == "qwen-plus"),
        "existing catalog text model must remain"
    );
    assert!(
        !cn_models
            .iter()
            .any(|m| m.id == "wanx-v1" || m.id == "kling/kling-v3-image-generation"),
        "legacy async and partner models must not be advertised"
    );

    // 2) Token Plan tolerates HTTP 404 on /api/v1/models and preserves catalog image models
    //    with media_image capability attached.
    let token_plan_provider = create_provider(
        &harness.gateway,
        "alibaba-token-plan-cn-discovery",
        "alibaba-token-plan-cn",
        &format!("{}/token-plan/compatible-mode/v1", upstream.url),
        "openai-compatible",
    )
    .await?;
    upstream
        .push_json(
            "/token-plan/api/v1/models",
            StatusCode::NOT_FOUND,
            json!({"error": "Not Found"}),
        )
        .await;
    harness
        .gateway
        .admin()
        .sync_provider_models(&token_plan_provider.id)
        .await?;
    let tp_models = harness
        .gateway
        .admin()
        .list_provider_models(&token_plan_provider.id)
        .await?
        .models;
    assert!(tp_models.iter().any(|m| m.id == "qwen3.8-max"));
    assert!(tp_models.iter().any(|m| m.id == "qwen-image-2.0-pro"));
    let tp_img = harness
        .gateway
        .admin()
        .get_provider_model(&token_plan_provider.id, "qwen-image-2.0-pro")
        .await?;
    assert!(
        tp_img
            .route_purposes
            .contains(&stravia_core::db::models::RoutePurpose::ImageGeneration),
        "catalog image model must be eligible for image_generation route purpose"
    );

    // 3) End-to-end text-to-image (URL download + data URL) and reference-image editing
    //    across all four supported Alibaba profiles.
    let mut first_reference = None;
    for profile in [
        "alibaba",
        "alibaba-cn",
        "alibaba-token-plan",
        "alibaba-token-plan-cn",
    ] {
        let model = if profile == "alibaba-token-plan-cn" {
            "wan2.7-image-pro"
        } else {
            "qwen-image-3.0-pro"
        };
        let provider = create_provider(
            &harness.gateway,
            profile,
            profile,
            &format!("{}/gateway/compatible-mode/v1", upstream.url),
            "openai-compatible",
        )
        .await?;
        harness
            .gateway
            .admin()
            .create_manual_provider_model(
                &provider.id,
                model,
                CreateManualProviderModel {
                    metadata: json!({
                        "id": model,
                        "capabilities": ["media_image"],
                        "modalities": {"input": ["text", "image"], "output": ["image"]}
                    }),
                    template_id: None,
                },
            )
            .await?;
        let route = create_route(
            &harness.gateway,
            &format!("{profile}-image-route"),
            vec![(&provider, model, 0)],
            0,
            stravia_core::db::models::RoutePurpose::ImageGeneration,
        )
        .await?;
        configure_image_generation(&harness.gateway, &route.model_id).await?;

        // First call returns an image URL on the same mock origin to verify unauthenticated
        // GET image download + Artifact storage.
        let image_download_path = format!("/oss-result/{profile}.png");
        upstream
            .push_json(
                "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                StatusCode::OK,
                json!({
                    "output": {
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "image": format!("{}{}", upstream.url, image_download_path),
                                    "type": "image"
                                }]
                            }
                        }]
                    },
                    "usage": {"image_count": 1, "width": 1, "height": 1},
                    "request_id": format!("req-{profile}")
                }),
            )
            .await;
        upstream
            .push_bytes(
                &image_download_path,
                StatusCode::OK,
                "image/png",
                expected_bytes.clone(),
            )
            .await;

        let generated = call_generate(
            &client,
            &route.model_id,
            json!({
                "type": "image",
                "input": {
                    "prompt": "a controlled alibaba image",
                    "aspect_ratio": "16:9",
                    "resolution": "4K"
                }
            }),
        )
        .await;
        assert_ne!(generated.is_error, Some(true), "{profile}: {generated:?}");
        let output = generated.structured_content.expect("generated Artifact");
        assert_eq!(output["mime_type"], "image/png");
        assert_eq!(output["media"], json!({"width": 1, "height": 1}));
        let reference = output["path"]
            .as_str()
            .expect("Artifact reference")
            .to_owned();
        let artifact_id = ArtifactId::from_reference(&reference)?;
        let store = harness.gateway.artifact_store().expect("Artifact store");
        let reader = store
            .open(&Principal::new(harness.key_id.clone()), &artifact_id)
            .await?;
        let stravia_runtime_contract::artifact::ArtifactSource::LocalPath(path) = &reader.source
        else {
            panic!("generated Artifact must be locally readable");
        };
        assert_eq!(tokio::fs::read(path).await?, expected_bytes);

        if first_reference.is_none() {
            first_reference = Some(reference);
            // Second call returns a data URL directly (no extra GET download).
            upstream
                .push_json(
                    "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                    StatusCode::OK,
                    json!({
                        "output": {
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "image": format!("data:image/png;base64,{second_base64}")
                                    }]
                                }
                            }]
                        },
                        "request_id": "req-data-url"
                    }),
                )
                .await;
            let second = call_generate(
                &client,
                &route.model_id,
                json!({"type": "image", "input": {"prompt": "second alibaba image"}}),
            )
            .await;
            assert_ne!(second.is_error, Some(true), "{second:?}");
            let second_reference = second.structured_content.expect("second Artifact")["path"]
                .as_str()
                .expect("second Artifact reference")
                .to_owned();

            // Third call exercises multi-reference image editing.
            upstream
                .push_json(
                    "/gateway/api/v1/services/aigc/multimodal-generation/generation",
                    StatusCode::OK,
                    json!({
                        "output": {
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "image": format!("data:image/png;base64,{PNG_BASE64}")
                                    }]
                                }
                            }]
                        },
                        "request_id": "req-edit"
                    }),
                )
                .await;
            let edited = call_generate(
                &client,
                &route.model_id,
                json!({
                    "type": "image",
                    "input": {
                        "prompt": "edit both alibaba images",
                        "reference_images": [first_reference.as_ref().unwrap(), second_reference],
                        "aspect_ratio": "16:9",
                        "resolution": "4K"
                    }
                }),
            )
            .await;
            assert_ne!(edited.is_error, Some(true), "{edited:?}");
            assert_eq!(
                edited.structured_content.expect("edited Artifact")["mime_type"],
                "image/png"
            );
        }
    }

    let requests = upstream.requests().await;
    // Verify image downloads did NOT carry Authorization headers.
    let download_requests: Vec<_> = requests
        .iter()
        .filter(|r| r.path.starts_with("/oss-result/"))
        .collect();
    assert_eq!(download_requests.len(), 4);
    for req in download_requests {
        assert!(
            !req.headers.contains_key("authorization"),
            "OSS image download must not forward provider credentials"
        );
    }

    let gen_requests: Vec<_> = requests
        .iter()
        .filter(|r| r.path == "/gateway/api/v1/services/aigc/multimodal-generation/generation")
        .collect();
    assert_eq!(gen_requests.len(), 6);
    for req in &gen_requests {
        assert_eq!(
            req.headers["authorization"],
            "Bearer fixture-secret-not-production"
        );
        assert!(!req.body.to_string().contains("stravia://"));
    }
    // qwen-image-3.0-pro clamps 4K 16:9 to 2560*1440.
    assert_eq!(gen_requests[0].body["parameters"]["size"], "2560*1440");
    // Second request omitted aspect_ratio and resolution -> no parameters object.
    assert!(gen_requests[1].body.get("parameters").is_none());
    // Third request (edit) carries ordered reference images before text prompt.
    assert_eq!(
        gen_requests[2].body["input"]["messages"][0]["content"],
        json!([
            {"image": format!("data:image/png;base64,{PNG_BASE64}")},
            {"image": format!("data:image/png;base64,{second_base64}")},
            {"text": "edit both alibaba images"}
        ])
    );
    // Last profile (alibaba-token-plan-cn) uses wan2.7-image-pro text-to-image -> 4K 16:9 = 5120*2880.
    assert_eq!(gen_requests[5].body["model"], "wan2.7-image-pro");
    assert_eq!(gen_requests[5].body["parameters"]["size"], "5120*2880");
    Ok(())
}
