use super::*;

#[tokio::test]
async fn invalid_read_arguments_are_actionable_and_redacted() {
    let (_dir, reader, context, _) = document_fixture().await;
    assert!(!PlatformTool::strict_schema(&reader));
    for (arguments, location) in [
        (
            json!({"path": "https://example.com/?secret=hidden", "question": "hidden"}),
            "body.question",
        ),
        (
            json!({"path": "https://example.com/?secret=hidden", "body": {"question": 42}}),
            "body.question",
        ),
        (
            json!({"path": "https://example.com/?secret=hidden", "body": "hidden"}),
            "body",
        ),
    ] {
        let error = reader
            .read(arguments.clone(), context.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(location), "{error}");
        assert!(!error.contains("hidden"), "{error}");
        let policy_error = is_execution_query(&arguments).unwrap_err().to_string();
        assert!(policy_error.contains(location), "{policy_error}");
        assert!(!policy_error.contains("hidden"), "{policy_error}");
    }
}

fn office_docx_bytes(text: &str) -> bytes::Bytes {
    use office_oxide::ir::{DocumentIR, Element, InlineContent, Paragraph, Section, TextSpan};
    let ir = DocumentIR {
        metadata: office_oxide::ir::Metadata {
            format: office_oxide::DocumentFormat::Docx,
            ..Default::default()
        },
        sections: vec![Section {
            elements: text
                .lines()
                .map(|line| {
                    Element::Paragraph(Paragraph {
                        content: vec![InlineContent::Text(TextSpan {
                            text: line.to_owned(),
                            ..Default::default()
                        })],
                        ..Default::default()
                    })
                })
                .collect(),
            ..Default::default()
        }],
    };
    let mut out = std::io::Cursor::new(Vec::new());
    office_oxide::create::create_from_ir_to_writer(
        &ir,
        office_oxide::DocumentFormat::Docx,
        &mut out,
    )
    .expect("synthesize docx");
    bytes::Bytes::from(out.into_inner())
}

async fn document_fixture() -> (
    tempfile::TempDir,
    ReadTool,
    ToolExecutionContext,
    ArtifactRef,
) {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &serde_json::to_string(&ArtifactSettings {
                client_base_url: "http://localhost".to_owned(),
                ..Default::default()
            })
            .expect("Artifact settings"),
        )
        .await
        .expect("configure Artifact downloads");
    let reader = ReadTool::new(&gateway);
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "read key".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: true,
            transparent_injections: crate::db::models::TransparentInjectionSet::from_items([
                crate::db::models::TransparentInjection::WebSearch,
            ]),
            allow_all_models: None,
            model_ids: vec![],
            spend_limit: None,
        })
        .await
        .expect("API key");
    let context = ToolExecutionContext {
        request_id: "doc".into(),
        run_id: "doc".into(),
        interaction_id: None,
        principal: Principal::new(key.id),
        read_scope: ReadExposureScope::FULL,
        cancellation: CancellationToken::new(),
        progress: None,
    };
    let bytes = office_docx_bytes("Quarterly report heading");
    let artifact = gateway
        .artifact_store()
        .unwrap()
        .ingest(
            &context.principal,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Some(bytes.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(bytes),
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
    (directory, reader, context, artifact)
}

#[tokio::test]
async fn office_document_reads_as_extracted_markdown() {
    let (_dir, reader, context, artifact) = document_fixture().await;
    let result = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}", artifact.id.as_str())}),
            context,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    assert_eq!(value["representation"], "markdown");
    assert!(
        value["content"]
            .as_str()
            .unwrap()
            .contains("Quarterly report heading"),
        "extracted Markdown carries the document text: {value}"
    );
    assert_eq!(value["has_more"], false);
}

#[tokio::test]
async fn office_document_lines_select_from_extracted_markdown() {
    let (_dir, reader, context, _) = document_fixture().await;
    let bytes = office_docx_bytes("first heading\nsecond paragraph");
    let artifact = reader
        .gateway
        .artifact_store()
        .unwrap()
        .ingest(
            &context.principal,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Some(bytes.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(bytes),
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
    let result = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}:1-1", artifact.id.as_str())}),
            context,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    let content = value["content"].as_str().unwrap();
    assert!(
        content.contains("first heading") && !content.contains("second paragraph"),
        "line selection reads from the extracted Markdown: {value}"
    );
}

#[tokio::test]
async fn office_document_download_skips_extraction() {
    let (_dir, reader, context, _) = document_fixture().await;
    // Bytes that fail container preflight still download: :download must not
    // run extraction or the model path.
    let corrupt = gateway_corrupt_docx(&reader, &context).await;
    let result = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}:download", corrupt.id.as_str())}),
            context.clone(),
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    assert!(
        value["download_url"].is_string(),
        "download output: {value}"
    );

    // The same corrupt Artifact without :download fails as a document error.
    let result = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}", corrupt.id.as_str())}),
            context,
        )
        .await
        .unwrap();
    assert!(result.is_error);
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    assert_eq!(value["error"]["code"], "media_document_invalid");
}

async fn gateway_corrupt_docx(reader: &ReadTool, context: &ToolExecutionContext) -> ArtifactRef {
    let mut corrupt = b"PK\x03\x04".to_vec();
    corrupt.extend_from_slice(&[0u8; 128]);
    reader
        .gateway
        .artifact_store()
        .unwrap()
        .ingest(
            &context.principal,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Some(corrupt.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(bytes::Bytes::from(corrupt)),
            Duration::from_secs(3600),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn office_document_rejects_raw() {
    let (_dir, reader, context, artifact) = document_fixture().await;
    let error = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}:raw", artifact.id.as_str())}),
            context,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("raw"), "raw rejection: {error}");
}

#[tokio::test]
async fn office_document_question_routes_to_media_understanding() {
    let (_dir, reader, context, artifact) = document_fixture().await;
    // No media service is configured on a bare Gateway: reaching Media
    // Understanding (rather than extraction or file bytes) surfaces its
    // availability error.
    let error = reader
        .read(
            json!({"path": format!("stravia://artifacts/{}", artifact.id.as_str()), "body": {"question": "summary"}}),
            context,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Media Understanding is unavailable");
}

#[tokio::test]
async fn search_report_delivery_keeps_sources_and_continues_only_the_answer() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let reader = ReadTool::new(&gateway);
    let context = ToolExecutionContext {
        request_id: "delivery".into(),
        run_id: "delivery".into(),
        interaction_id: None,
        principal: Principal::new("owner"),
        read_scope: ReadExposureScope::FULL,
        cancellation: CancellationToken::new(),
        progress: None,
    };
    let turn_id = "abcdefghijklmnopqrstuvwxyzab";
    let source_path = format!("stravia://turns/{turn_id}/sources/1");
    let turn_path = format!("stravia://turns/{turn_id}");
    let answer = format!("{} [{source_path}]", "verified fact\n".repeat(220));
    let complete = json!({
        "path":turn_path, "completion":"complete",
        "report":{
            "answer":answer,
            "sources":[{"path":source_path,"url":"https://8.8.8.8/article","title":"Source"}],
            "limitations":["The source describes only the current version."]
        }
    });
    let projected = reader
        .paginate_report(output(complete.clone()), &context)
        .await
        .unwrap();
    let (first, _) = crate::hook::tool::blocks_to_value(projected.content).unwrap();
    jsonschema::validator_for(&stravia_web_search::platform::output_schema())
        .unwrap()
        .validate(&first)
        .unwrap();
    assert_eq!(first["path"], complete["path"]);
    assert_eq!(first["report"]["sources"], complete["report"]["sources"]);
    assert_eq!(
        first["report"]["limitations"],
        complete["report"]["limitations"]
    );
    let next_path = first["pagination"]["next_path"].as_str().unwrap();
    assert!(
        next_path.contains(":cursor="),
        "continuation pages use the :cursor= selector: {next_path}"
    );
    let ReadTarget::Resource(next) = parse_read_input(&ReadInput {
        path: next_path.to_owned(),
        body: None,
    })
    .unwrap() else {
        panic!("snapshot path")
    };
    let id = ArtifactId::from_reference(&next.url).unwrap();
    let opened = gateway
        .artifact_store()
        .unwrap()
        .open(&context.principal, &id)
        .await
        .unwrap();
    let last = text::read(opened, &next.options).await.unwrap();
    assert_eq!(
        format!(
            "{}{}",
            first["report"]["answer"].as_str().unwrap(),
            last["content"].as_str().unwrap()
        ),
        answer
    );
    assert_eq!(last["has_more"], false);
    assert!(last.get("report").is_none());
}

struct RecordingPublicFetcher {
    probed: Arc<parking_lot::Mutex<Vec<(String, bool)>>>,
    final_url: String,
}

#[async_trait]
impl PublicReadFetcher for RecordingPublicFetcher {
    async fn fetch(
        &self,
        url: &str,
        _cancellation: &CancellationToken,
        stop_at_html: bool,
    ) -> Result<crate::media::ingest::PublicReadResource, stravia_media::ingest::MediaBridgeError>
    {
        self.probed.lock().push((url.to_owned(), stop_at_html));
        Ok(crate::media::ingest::PublicReadResource::Html {
            content_type: "text/html; charset=utf-8".into(),
            final_url: self.final_url.clone(),
        })
    }
}

struct RecordingFetchAdapter {
    id: String,
    fetched: Arc<parking_lot::Mutex<Vec<String>>>,
    markdown: String,
}

#[async_trait]
impl stravia_web_access::WebProviderAdapter for RecordingFetchAdapter {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn supports_search(&self) -> bool {
        false
    }

    fn supports_fetch(&self) -> bool {
        true
    }

    async fn search(
        &self,
        _request: &stravia_web_access::SearchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<stravia_web_access::SearchResponse>,
        stravia_web_access::ProviderFailure,
    > {
        Err(stravia_web_access::ProviderFailure::new(
            stravia_web_access::WebAccessErrorCode::Unsupported,
            "search unsupported",
        ))
    }

    async fn fetch(
        &self,
        request: &stravia_web_access::FetchRequest,
    ) -> Result<
        stravia_web_access::AdapterSuccess<Vec<stravia_web_access::FetchResult>>,
        stravia_web_access::ProviderFailure,
    > {
        self.fetched.lock().extend(request.urls.iter().cloned());
        Ok(stravia_web_access::AdapterSuccess::new(
            request
                .urls
                .iter()
                .map(|url| stravia_web_access::FetchResult {
                    url: url.clone(),
                    status: stravia_web_access::FetchStatus::Success,
                    title: Some("News Story".into()),
                    content: Some(self.markdown.clone()),
                    format: Some("markdown".into()),
                    truncated: false,
                    limitations: Vec::new(),
                    error: None,
                })
                .collect(),
            None,
        ))
    }
}

async fn enable_web_search_gate(gateway: &crate::Gateway, enabled: bool) {
    stravia_web_search::SettingsWebSearchConfigStore::new(Arc::new(
        crate::web_search::host::SearchSettings(gateway.storage.clone()),
    ))
    .save(&stravia_web_search::WebSearchConfig {
        revision: 1,
        enabled,
        backend: None,
        updated_at: "2026-11-30T00:00:00Z".into(),
    })
    .await
    .expect("save Web Search gate");
}

async fn commit_search_turn(
    gateway: &crate::Gateway,
    principal: &Principal,
    urls: &[&str],
) -> TurnNodeId {
    use stravia_runtime_contract::turn_chain::TurnCommit;

    let turn_id = TurnNodeId::web_search();
    let sources = urls
        .iter()
        .enumerate()
        .map(|(index, url)| {
            json!({
                "path": format!("{}/sources/{}", turn_id.reference(), index + 1),
                "url": url,
                "title": format!("Source {}", index + 1),
            })
        })
        .collect::<Vec<_>>();
    gateway
        .turn_chains
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: turn_id.clone(),
            kind: TurnNodeKind::WebSearch,
            parent_id: None,
            principal: principal.clone(),
            payload_version: 1,
            payload: json!({
                "query": "daily news",
                "policy": {"allowed_domains": []},
                "snapshot": {
                    "backend": {"kind": "external", "route_id": "search"},
                    "config_revision": 1
                },
                "completion": "complete",
                "report": {
                    "answer": "summary",
                    "sources": sources,
                    "limitations": []
                },
                "usage": null,
                "elapsed_ms": 100
            }),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit Search Turn");
    turn_id
}

#[tokio::test]
async fn search_source_path_resolves_turn_url_follows_final_url_and_applies_selectors() {
    let directory = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        crate::test_support::StubWebProviderFactory::new("stub-fetch", false, true)
            .with_requires_api_key(false),
    );
    let gateway = crate::GatewayBuilder::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .web_provider_factory(factory.clone())
    .build()
    .await
    .unwrap();
    enable_web_search_gate(&gateway, true).await;

    let provider = gateway
        .admin()
        .create_web_provider(crate::db::models::CreateWebProvider {
            name: "Stub Fetch".into(),
            kind: "stub-fetch".into(),
            api_key: None,
            proxy_mode: "none".into(),
            config: None,
        })
        .await
        .unwrap();
    let fetched_urls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    factory.set_adapter(
        provider.id.clone(),
        Arc::new(RecordingFetchAdapter {
            id: provider.id.clone(),
            fetched: fetched_urls.clone(),
            markdown: "line one headline\nline two detail\nline three footer".into(),
        }),
    );
    gateway
        .storage
        .web_providers()
        .unwrap()
        .save_settings(&crate::db::models::WebAccessSettings {
            search_provider_ids: Vec::new(),
            fetch_provider_ids: vec![provider.id],
        })
        .await
        .unwrap();

    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "search source key".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: true,
            transparent_injections: crate::db::models::TransparentInjectionSet::from_items([
                crate::db::models::TransparentInjection::WebSearch,
            ]),
            allow_all_models: None,
            model_ids: vec![],
            spend_limit: None,
        })
        .await
        .unwrap();
    let context = ToolExecutionContext {
        request_id: "source-read".into(),
        run_id: "source-read".into(),
        interaction_id: None,
        principal: Principal::new(key.id),
        read_scope: ReadExposureScope::new(true, false),
        cancellation: CancellationToken::new(),
        progress: None,
    };
    let redirect_url = "https://vertexaisearch.cloud.google.com/grounding-api-redirect/TOKEN_3";
    let final_url = "https://8.8.8.8/news/story.html";
    let turn_id = commit_search_turn(
        &gateway,
        &context.principal,
        &[
            "https://8.8.8.8/first",
            "https://8.8.8.8/second",
            redirect_url,
        ],
    )
    .await;

    let probed = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(RecordingPublicFetcher {
            probed: probed.clone(),
            final_url: final_url.into(),
        }),
    );

    let result = reader
        .read(
            json!({
                "path": format!("{}/sources/3:1-1", turn_id.reference()),
                "body": null
            }),
            context,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(*probed.lock(), vec![(redirect_url.to_owned(), true)]);
    assert_eq!(
        *fetched_urls.lock(),
        vec![final_url.to_owned()],
        "HTML fetch must receive the verified post-redirect final_url, not the redirect token URL"
    );
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    assert_eq!(value["representation"], "markdown");
    assert_eq!(value["source_url"], final_url);
    assert_eq!(value["content"], "line one headline\n");
}

#[tokio::test]
async fn search_source_path_enforces_principal_scope_kind_and_bounds() {
    use stravia_runtime_contract::turn_chain::TurnCommit;

    let (_dir, reader, context, _) = document_fixture().await;
    enable_web_search_gate(&reader.gateway, true).await;
    let turn_id = commit_search_turn(
        &reader.gateway,
        &context.principal,
        &["https://8.8.8.8/article"],
    )
    .await;

    // 另一 Principal 不可读取，与越界统一返回不可用。
    let other_key = reader
        .gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            key: None,
            name: "other key".into(),
            rpm_limit: None,
            expires_at: None,
            mcp_access_enabled: false,
            transparent_injection_enabled: true,
            transparent_injections: crate::db::models::TransparentInjectionSet::from_items([
                crate::db::models::TransparentInjection::WebSearch,
            ]),
            allow_all_models: None,
            model_ids: vec![],
            spend_limit: None,
        })
        .await
        .unwrap();
    let other_context = ToolExecutionContext {
        principal: Principal::new(other_key.id),
        ..context.clone()
    };
    let error = reader
        .read(
            json!({"path": format!("{}/sources/1", turn_id.reference()), "body": null}),
            other_context,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Search source unavailable");

    // 序号越界统一返回不可用。
    let error = reader
        .read(
            json!({"path": format!("{}/sources/2", turn_id.reference()), "body": null}),
            context.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Search source unavailable");

    // 非 Search Turn（如 Agent Turn）即使有同形 payload 也不接受。
    let agent_turn = TurnNodeId::agent();
    reader
        .gateway
        .turn_chains
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: agent_turn.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: context.principal.clone(),
            payload_version: 1,
            payload: json!({
                "report": {
                    "sources": [{"path": format!("{}/sources/1", agent_turn.reference()), "url": "https://8.8.8.8/a"}]
                }
            }),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let error = reader
        .read(
            json!({"path": format!("{}/sources/1", agent_turn.reference()), "body": null}),
            context.clone(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Search source unavailable");

    // 未暴露 networking 时先拒绝。
    let no_net_context = ToolExecutionContext {
        read_scope: ReadExposureScope::new(false, true),
        ..context.clone()
    };
    let error = reader
        .read(
            json!({"path": format!("{}/sources/1", turn_id.reference()), "body": null}),
            no_net_context,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Networking was not exposed for this run");

    // 平台 Web Search Gate 关闭时拒绝。
    enable_web_search_gate(&reader.gateway, false).await;
    let error = reader
        .read(
            json!({"path": format!("{}/sources/1", turn_id.reference()), "body": null}),
            context,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Networking is unavailable");
}

#[tokio::test]
async fn search_source_path_never_routes_non_http_url_to_artifact_store() {
    let (_dir, reader, context, artifact) = document_fixture().await;
    enable_web_search_gate(&reader.gateway, true).await;
    let artifact_ref = format!("stravia://artifacts/{}", artifact.id.as_str());
    let turn_id = commit_search_turn(&reader.gateway, &context.principal, &[&artifact_ref]).await;

    let error = reader
        .read(
            json!({"path": format!("{}/sources/1", turn_id.reference()), "body": null}),
            context,
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("public HTTP(S)"),
        "non-HTTP source URL must fail public URL validation, never read Artifact Store: {error}"
    );
}
