use super::*;

#[tokio::test]
async fn disabled_skills_hide_invalid_path_syntax() {
    let (_dir, mut reader, mut context, _) = document_fixture().await;
    for scope in [ReadExposureScope::FULL, ReadExposureScope::NONE] {
        if scope == ReadExposureScope::NONE {
            reader.gateway.skill_read_provider =
                Some(Arc::new(crate::public_tools::tests::SkillFixture));
        }
        context.read_scope = scope;
        for path in [
            "stravia://skills",
            "stravia://skills/BAD",
            "stravia://skills/demo/../x",
            "stravia://skills:raw",
        ] {
            let error = reader
                .read(json!({"path":path}), context.clone())
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "Skills are not available");
        }
    }
}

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
        assert!(matches!(
            reader.execution_policy(&arguments),
            stravia_runtime_contract::hook::PlatformExecutionPolicy::Synchronous
        ));
    }
}

pub(crate) fn office_docx_bytes(text: &str) -> bytes::Bytes {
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
            project_id: None,
            key: None,
            name: "read key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let context = ToolExecutionContext {
        request_id: "doc".into(),
        run_id: "doc".into(),
        tool_call_id: None,
        interaction_id: None,
        principal: Principal::new(key.id),
        read_scope: ReadExposureScope::FULL,
        generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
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
async fn public_office_extraction_needs_fetch_and_document_scope_but_no_image_model() {
    let (_dir, reader, mut context, _) = document_fixture().await;
    enable_web_search_gate(&reader.gateway, true).await;
    let url = "https://8.8.8.8/report.docx";
    let bytes = office_docx_bytes("Read without a model");
    let read = ReadTool::with_public_fetcher(
        &reader.gateway,
        Arc::new(StubStage1Fetcher::from_items((0..2).map(|_| {
            (
                url,
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 200,
                    content_type:
                        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                            .into(),
                    final_url: url.into(),
                    headers_waf_challenge: false,
                    body: bytes.to_vec(),
                    attempts: 1,
                    transferred_bytes: bytes.len() as u64,
                }),
            )
        }))),
    );
    let result = read
        .read(json!({"path":url}), context.clone())
        .await
        .unwrap();
    let (value, _) = crate::hook::tool::blocks_to_value(result.content).unwrap();
    assert!(
        value["content"]
            .as_str()
            .unwrap()
            .contains("Read without a model")
    );
    context.read_scope = ReadExposureScope::new(true, false);
    let denied = read.read(json!({"path":url}), context).await.unwrap_err();
    assert!(denied.to_string().contains("not exposed"), "{denied}");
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
        tool_call_id: None,
        interaction_id: None,
        principal: Principal::new("owner"),
        read_scope: ReadExposureScope::FULL,
        generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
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
        .paginate_report(
            PlatformToolOutput::ok(complete.clone()),
            text::Origin::Query,
            &context,
        )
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
    let snapshot = text::Snapshot::open(opened, ReadExposureScope::FULL)
        .await
        .unwrap();
    let last = text::read(snapshot, &next.options).await.unwrap();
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

#[tokio::test]
async fn cli_file_and_its_snapshot_cannot_be_read_by_another_project_member() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::GatewayBuilder::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    let project = "default";
    let owner = ToolContext::cli("owner".into(), project.into());
    let other = ToolContext::cli("other".into(), project.into());
    let reader = ReadTool::new(&gateway);
    let source = gateway
        .artifact_store()
        .unwrap()
        .ingest(
            &stravia_runtime_contract::DataPrincipal::cli("owner".into(), project.into()),
            "text/plain",
            None,
            bytes_stream(Bytes::from_static(b"confidential")),
            Duration::from_secs(3600),
        )
        .await
        .unwrap()
        .reference();
    let result = PublicTool::call(&reader, json!({"path": source}), &owner)
        .await
        .unwrap();
    assert_eq!(result.structured_content["content"], "confidential");
    let snapshot = result.structured_content["read_path"].as_str().unwrap();
    for path in [source.as_str(), snapshot] {
        for suffix in ["", ":download"] {
            let denied =
                PublicTool::call(&reader, json!({"path":format!("{path}{suffix}")}), &other)
                    .await
                    .unwrap();
            assert!(denied.is_error);
            assert!(denied.structured_content.get("content").is_none());
            assert!(denied.structured_content.get("download_url").is_none());
        }
    }
}

#[tokio::test]
async fn cli_web_snapshot_is_private_even_when_the_key_matches_the_user_id() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::GatewayBuilder::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    enable_web_search_gate(&gateway, true).await;
    let url = "https://example.org/article";
    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(StubStage1Fetcher::from_items([(
            url,
            Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                status: 200,
                content_type: "text/plain".into(),
                final_url: url.into(),
                headers_waf_challenge: false,
                body: b"private\nsecond".to_vec(),
                attempts: 1,
                transferred_bytes: 14,
            }),
        )])),
    );
    let owner = ToolContext::cli("owner".into(), "default".into());
    let output = PublicTool::call(&reader, json!({"path":url}), &owner)
        .await
        .unwrap();
    assert_eq!(output.structured_content["content"], "private\nsecond");
    let path = output.structured_content["read_path"].as_str().unwrap();
    let other = ToolContext::cli("other".into(), "default".into());
    let rejected = PublicTool::call(&reader, json!({"path":path}), &other)
        .await
        .unwrap();
    assert!(rejected.is_error);
    assert!(rejected.structured_content.get("content").is_none());
    let key = Principal::new("owner");
    let artifact = ArtifactId::from_reference(path).unwrap();
    assert!(matches!(
        gateway
            .artifact_store()
            .unwrap()
            .open(&key, &artifact)
            .await,
        Err(stravia_runtime_contract::artifact::ArtifactError::NotFound)
    ));
    enable_web_search_gate(&gateway, false).await;
    let error = PublicTool::call(&reader, json!({"path":path}), &owner)
        .await
        .unwrap_err();
    assert_eq!(error.code, "authorization_failed");
}

struct RecordingPublicFetcher {
    probed: Arc<parking_lot::Mutex<Vec<(String, bool)>>>,
    final_url: String,
}

#[async_trait]
impl PublicReadFetcher for RecordingPublicFetcher {
    async fn fetch_stage1(
        &self,
        url: &str,
        _cancellation: &CancellationToken,
        stage1_mode: bool,
        _proxy: &dyn stravia_web_access::fetch::resource::FetchProxyResolver,
    ) -> Result<
        stravia_web_access::fetch::resource::Stage1HttpResponse,
        stravia_web_access::fetch::FetchError,
    > {
        self.probed.lock().push((url.to_owned(), stage1_mode));
        Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
            status: 403,
            content_type: "text/html; charset=utf-8".into(),
            final_url: self.final_url.clone(),
            headers_waf_challenge: false,
            body: Vec::new(),
            attempts: 1,
            transferred_bytes: 0,
        })
    }
}

pub(crate) struct RecordingFetchAdapter {
    pub(crate) id: String,
    pub(crate) fetched: Arc<parking_lot::Mutex<Vec<String>>>,
    pub(crate) markdown: String,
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

pub(crate) async fn enable_web_search_gate(gateway: &crate::Gateway, enabled: bool) {
    stravia_web_search::SettingsWebSearchConfigStore::new(gateway.storage.settings())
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
        stravia_core_test_support::StubWebProviderFactory::new("stub-fetch", false, true)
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
            ..Default::default()
        })
        .await
        .unwrap();

    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "search source key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .unwrap();
    let context = ToolExecutionContext {
        request_id: "source-read".into(),
        run_id: "source-read".into(),
        tool_call_id: None,
        interaction_id: None,
        principal: Principal::new(key.id),
        read_scope: ReadExposureScope::new(true, false),
        generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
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
            project_id: None,
            key: None,
            name: "other key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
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

struct StubStage1Fetcher {
    responses: parking_lot::Mutex<
        std::collections::VecDeque<(
            String,
            Result<
                stravia_web_access::fetch::resource::Stage1HttpResponse,
                stravia_web_access::fetch::FetchError,
            >,
        )>,
    >,
}

impl StubStage1Fetcher {
    fn from_items(
        items: impl IntoIterator<
            Item = (
                &'static str,
                Result<
                    stravia_web_access::fetch::resource::Stage1HttpResponse,
                    stravia_web_access::fetch::FetchError,
                >,
            ),
        >,
    ) -> Self {
        Self {
            responses: parking_lot::Mutex::new(
                items
                    .into_iter()
                    .map(|(url, res)| (url.to_owned(), res))
                    .collect(),
            ),
        }
    }
}

#[async_trait]
impl PublicReadFetcher for StubStage1Fetcher {
    async fn fetch_stage1(
        &self,
        url: &str,
        _cancellation: &CancellationToken,
        _stage1_mode: bool,
        _proxy: &dyn stravia_web_access::fetch::resource::FetchProxyResolver,
    ) -> Result<
        stravia_web_access::fetch::resource::Stage1HttpResponse,
        stravia_web_access::fetch::FetchError,
    > {
        let (expected_url, outcome) = self
            .responses
            .lock()
            .pop_front()
            .expect("queued StubStage1Fetcher response");
        assert_eq!(url, expected_url);
        outcome
    }
}

struct WorkerFetchAdapter {
    id: String,
    worker_id: Option<String>,
    fetched: Arc<parking_lot::Mutex<Vec<String>>>,
    markdown: String,
}

#[async_trait]
impl stravia_web_access::WebProviderAdapter for WorkerFetchAdapter {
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
        let mut success = stravia_web_access::AdapterSuccess::new(
            request
                .urls
                .iter()
                .map(|url| stravia_web_access::FetchResult {
                    url: url.clone(),
                    status: stravia_web_access::FetchStatus::Success,
                    title: Some("Stage2 Page".into()),
                    content: Some(self.markdown.clone()),
                    format: Some("markdown".into()),
                    truncated: false,
                    limitations: Vec::new(),
                    error: None,
                })
                .collect(),
            None,
        );
        if let Some(worker_id) = &self.worker_id {
            success = success.with_worker_id(worker_id.clone());
        }
        Ok(success)
    }
}

#[derive(Default)]
pub(crate) struct FetchProjects {
    pub(crate) keys: parking_lot::Mutex<Vec<(String, String)>>,
    pub(crate) users: parking_lot::Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl crate::web_access::PublicReadFetchPolicyHook for FetchProjects {
    async fn evaluate(
        &self,
        request: &crate::web_access::PublicReadFetchPolicyRequest<'_>,
    ) -> crate::web_access::PublicReadFetchPolicyDecision {
        self.keys
            .lock()
            .push((request.api_key_id.into(), request.project_id.into()));
        crate::web_access::PublicReadFetchPolicyDecision::FailClosed {
            public_message: "host policy reached".into(),
            fallback_reason: None,
            metadata: Default::default(),
        }
    }

    async fn evaluate_cli(
        &self,
        _url: &str,
        user: &str,
        project: &str,
    ) -> crate::web_access::PublicReadFetchPolicyDecision {
        self.users.lock().push((user.into(), project.into()));
        crate::web_access::PublicReadFetchPolicyDecision::DirectStage2 {
            provider_kind_or_id: None,
            fail_closed: true,
            fallback_reason: "forbidden for CLI".into(),
            metadata: Default::default(),
        }
    }
}

pub(crate) async fn web_read_context(gateway: &crate::Gateway) -> ToolExecutionContext {
    enable_web_search_gate(gateway, true).await;
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "web read key".into(),
            rpm_limit: None,
            expires_at: None,
            history_recall_enabled: false,
            transparent_injection_enabled: true,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .unwrap();
    ToolExecutionContext {
        request_id: "web-read-req".into(),
        run_id: "web-read-run".into(),
        tool_call_id: None,
        interaction_id: None,
        principal: Principal::new(key.id),
        read_scope: ReadExposureScope::new(true, false),
        generate_scope: stravia_runtime_contract::hook::GenerateExposureScope::FULL,
        cancellation: CancellationToken::new(),
        progress: None,
    }
}

#[tokio::test]
async fn stage1_builtin_http_fetches_html_without_web_providers_and_records_diagnostics_without_leakage()
 {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(
        gateway
            .admin()
            .list_web_providers()
            .await
            .unwrap()
            .is_empty()
    );

    let html = format!(
        "<!doctype html><html><head><title>Builtin Fetch Title</title></head><body><article><h1>Builtin Fetch Title</h1><p>{}</p></article></body></html>",
        "Substantial Stage 1 builtin HTML article content without any external web provider. "
            .repeat(6)
    );
    let body_bytes = html.into_bytes();
    let expected_len = body_bytes.len() as u64;
    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(StubStage1Fetcher::from_items([(
            "https://8.8.8.8/post",
            Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                status: 200,
                content_type: "text/html; charset=utf-8".into(),
                final_url: "https://8.8.8.8/post".into(),
                headers_waf_challenge: false,
                body: body_bytes,
                attempts: 1,
                transferred_bytes: expected_len,
            }),
        )])),
    );
    let context = web_read_context(&gateway).await;
    let (result, diagnostics) = crate::tool_execution::capture_platform_tool_diagnostics(
        reader.read(json!({"path": "https://8.8.8.8/post"}), context),
    )
    .await;
    let output = result.unwrap();
    assert!(!output.is_error);
    assert!(output.metadata.is_empty());
    let (value, _) = crate::hook::tool::blocks_to_value(output.content).unwrap();
    assert_eq!(value["representation"], "markdown");
    assert!(
        value["content"]
            .as_str()
            .unwrap()
            .contains("Substantial Stage 1")
    );
    let serialized = value.to_string();
    for secret_key in [
        "execution_location",
        "worker_id",
        "web_provider_id",
        "fetch_stage",
        "fallback_reason",
        "stage1_builtin_http",
        "transferred_bytes",
    ] {
        assert!(
            !serialized.contains(secret_key),
            "leaked {secret_key}: {serialized}"
        );
    }
    assert_eq!(
        diagnostics,
        Some(crate::interaction_observation::PlatformToolDiagnostics {
            execution_location: Some("platform_local".into()),
            worker_id: None,
            web_provider_id: None,
            fetch_stage: Some("stage1_builtin_http".into()),
            fallback_reason: None,
            attempts: Some(1),
            transferred_bytes: Some(expected_len),
            extension_metadata: None,
        })
    );
}

#[tokio::test]
async fn stage1_raw_download_404_410_and_proxy_errors_never_escalate_to_stage2() {
    let directory = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        stravia_core_test_support::StubWebProviderFactory::new("stub-fetch", false, true)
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
        Arc::new(WorkerFetchAdapter {
            id: provider.id.clone(),
            worker_id: Some("worker-1".into()),
            fetched: fetched_urls.clone(),
            markdown: "should never run".into(),
        }),
    );
    gateway
        .storage
        .web_providers()
        .unwrap()
        .save_settings(&crate::db::models::WebAccessSettings {
            search_provider_ids: vec![],
            fetch_provider_ids: vec![provider.id],
            ..Default::default()
        })
        .await
        .unwrap();

    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(StubStage1Fetcher::from_items([
            (
                "https://8.8.8.8/blocked-raw",
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 403,
                    content_type: "text/html".into(),
                    final_url: "https://8.8.8.8/blocked-raw".into(),
                    headers_waf_challenge: true,
                    body: b"Attention Required! | Cloudflare".to_vec(),
                    attempts: 1,
                    transferred_bytes: 32,
                }),
            ),
            (
                "https://8.8.8.8/blocked-dl",
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 503,
                    content_type: "text/html".into(),
                    final_url: "https://8.8.8.8/blocked-dl".into(),
                    headers_waf_challenge: false,
                    body: b"Just a moment...".to_vec(),
                    attempts: 1,
                    transferred_bytes: 16,
                }),
            ),
            (
                "https://8.8.8.8/missing",
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 404,
                    content_type: "text/html".into(),
                    final_url: "https://8.8.8.8/missing".into(),
                    headers_waf_challenge: false,
                    body: b"Not Found".to_vec(),
                    attempts: 1,
                    transferred_bytes: 9,
                }),
            ),
            (
                "https://8.8.8.8/gone",
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 410,
                    content_type: "text/html".into(),
                    final_url: "https://8.8.8.8/gone".into(),
                    headers_waf_challenge: true,
                    body: b"Gone".to_vec(),
                    attempts: 1,
                    transferred_bytes: 4,
                }),
            ),
            (
                "https://8.8.8.8/proxy-err",
                Err(stravia_web_access::fetch::FetchError::proxy_unavailable(
                    "proxy failed",
                )),
            ),
        ])),
    );
    let context = web_read_context(&gateway).await;

    for (path, expected_substr) in [
        ("https://8.8.8.8/blocked-raw:raw", "status 403"),
        ("https://8.8.8.8/blocked-dl:download", "status 503"),
        ("https://8.8.8.8/missing", "status 404"),
        ("https://8.8.8.8/gone", "status 410"),
        ("https://8.8.8.8/proxy-err", "proxy failed"),
    ] {
        let (res, diag) = crate::tool_execution::capture_platform_tool_diagnostics(
            reader.read(json!({"path": path}), context.clone()),
        )
        .await;
        let err = res.unwrap_err();
        assert!(err.to_string().contains(expected_substr), "{path}: {err}");
        let diag = diag.expect("stage1 diagnostics");
        assert_eq!(diag.fetch_stage.as_deref(), Some("stage1_builtin_http"));
        assert_eq!(diag.fallback_reason, None);
    }
    assert!(fetched_urls.lock().is_empty(), "Stage-2 must never run");
}

#[tokio::test]
async fn stage1_escalates_on_t1_triggers_records_worker_diagnostics_and_never_leaks() {
    let directory = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        stravia_core_test_support::StubWebProviderFactory::new("worker-fetch", false, true)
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
    let provider = gateway
        .admin()
        .create_web_provider(crate::db::models::CreateWebProvider {
            name: "Worker Fetch".into(),
            kind: "worker-fetch".into(),
            api_key: None,
            proxy_mode: "none".into(),
            config: None,
        })
        .await
        .unwrap();
    let fetched_urls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    factory.set_adapter(
        provider.id.clone(),
        Arc::new(WorkerFetchAdapter {
            id: provider.id.clone(),
            worker_id: Some("worker-eu-1".into()),
            fetched: fetched_urls.clone(),
            markdown: "Rendered SPA Stage 2 Content".into(),
        }),
    );
    gateway
        .storage
        .web_providers()
        .unwrap()
        .save_settings(&crate::db::models::WebAccessSettings {
            search_provider_ids: vec![],
            fetch_provider_ids: vec![provider.id.clone()],
            ..Default::default()
        })
        .await
        .unwrap();

    let spa_html =
        b"<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>"
            .to_vec();
    let spa_bytes = spa_html.len() as u64;
    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(StubStage1Fetcher::from_items([
            (
                "https://8.8.8.8/spa",
                Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                    status: 200,
                    content_type: "text/html".into(),
                    final_url: "https://8.8.8.8/spa".into(),
                    headers_waf_challenge: false,
                    body: spa_html,
                    attempts: 1,
                    transferred_bytes: spa_bytes,
                }),
            ),
            (
                "https://8.8.8.8/timeout",
                Err(stravia_web_access::fetch::FetchError::with_transport(
                    stravia_web_access::fetch::FetchErrorCode::Unavailable,
                    stravia_web_access::fetch::FetchTransportFailure::Timeout,
                    "timed out",
                )),
            ),
        ])),
    );
    let context = web_read_context(&gateway).await;

    let (res_spa, diag_spa) = crate::tool_execution::capture_platform_tool_diagnostics(
        reader.read(json!({"path": "https://8.8.8.8/spa"}), context.clone()),
    )
    .await;
    let out_spa = res_spa.unwrap();
    let (val_spa, _) = crate::hook::tool::blocks_to_value(out_spa.content).unwrap();
    assert_eq!(val_spa["content"], "Rendered SPA Stage 2 Content");
    let dumped = val_spa.to_string();
    for internal in [
        "worker-eu-1",
        &provider.id,
        "stage2_web_provider",
        "spa_empty_upgraded",
        "worker_offloaded",
    ] {
        assert!(!dumped.contains(internal), "leaked {internal}: {dumped}");
    }
    let diag_spa = diag_spa.expect("stage2 diagnostics");
    assert_eq!(
        diag_spa.execution_location.as_deref(),
        Some("worker_offloaded")
    );
    assert_eq!(diag_spa.worker_id.as_deref(), Some("worker-eu-1"));
    assert_eq!(
        diag_spa.web_provider_id.as_deref(),
        Some(provider.id.as_str())
    );
    assert_eq!(diag_spa.fetch_stage.as_deref(), Some("stage2_web_provider"));
    assert_eq!(
        diag_spa.fallback_reason.as_deref(),
        Some("spa_empty_upgraded")
    );
    assert_eq!(diag_spa.attempts, Some(2));
    assert!(diag_spa.transferred_bytes.unwrap() >= spa_bytes);

    let (res_timeout, diag_timeout) = crate::tool_execution::capture_platform_tool_diagnostics(
        reader.read(json!({"path": "https://8.8.8.8/timeout"}), context),
    )
    .await;
    assert!(res_timeout.is_ok());
    let diag_timeout = diag_timeout.expect("timeout escalation diagnostics");
    assert_eq!(
        diag_timeout.fallback_reason.as_deref(),
        Some("http_timeout_upgraded")
    );
    assert_eq!(
        *fetched_urls.lock(),
        vec![
            "https://8.8.8.8/spa".to_owned(),
            "https://8.8.8.8/timeout".to_owned()
        ]
    );
}

#[tokio::test]
async fn read_public_url_enforces_explicit_fetch_proxy_without_direct_fallback_or_stage2() {
    let directory = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        stravia_core_test_support::StubWebProviderFactory::new("worker-fetch", false, true)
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
    let provider = gateway
        .admin()
        .create_web_provider(crate::db::models::CreateWebProvider {
            name: "Worker Fetch".into(),
            kind: "worker-fetch".into(),
            api_key: None,
            proxy_mode: "none".into(),
            config: None,
        })
        .await
        .unwrap();
    let fetched_urls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    factory.set_adapter(
        provider.id.clone(),
        Arc::new(WorkerFetchAdapter {
            id: provider.id.clone(),
            worker_id: None,
            fetched: fetched_urls.clone(),
            markdown: "should not escalate".into(),
        }),
    );

    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    gateway
        .admin()
        .set_setting(
            crate::outbound_proxy::SETTINGS_KEY,
            &serde_json::to_string(&crate::outbound_proxy::OutboundProxySettings {
                proxies: vec![crate::outbound_proxy::OutboundProxyEntry {
                    id: "dead-proxy".into(),
                    name: "Dead Proxy".into(),
                    url: format!("http://{dead_addr}"),
                }],
            })
            .unwrap(),
        )
        .await
        .unwrap();
    gateway
        .admin()
        .update_web_access_settings(crate::db::models::WebAccessSettings {
            search_provider_ids: vec![],
            fetch_provider_ids: vec![provider.id],
            fetch_proxy_mode: "dead-proxy".into(),
        })
        .await
        .unwrap();

    let reader = ReadTool::new(&gateway);
    let context = web_read_context(&gateway).await;
    let err = reader
        .read(
            json!({"path": "https://8.8.8.8/blocked-by-dead-proxy"}),
            context,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_ascii_lowercase().contains("proxy"),
        "expected explicit proxy failure without direct fallback: {err}"
    );
    assert!(
        fetched_urls.lock().is_empty(),
        "explicit proxy error must NOT escalate to Stage-2"
    );
}

#[tokio::test]
async fn standalone_read_tool_execute_persists_diagnostics_in_observation_and_isolates_run_snapshot()
 {
    let directory = tempfile::tempdir().unwrap();
    let gateway = crate::Gateway::new(crate::config::GatewayConfig {
        data_dir: directory.path().to_owned(),
        ..Default::default()
    })
    .await
    .unwrap();
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    gateway
        .admin()
        .set_setting(
            crate::outbound_proxy::SETTINGS_KEY,
            &serde_json::to_string(&crate::outbound_proxy::OutboundProxySettings {
                proxies: vec![crate::outbound_proxy::OutboundProxyEntry {
                    id: "snap-proxy".into(),
                    name: "Snap Proxy".into(),
                    url: format!("http://{dead_addr}"),
                }],
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let context = web_read_context(&gateway).await;
    // Set fetch_proxy_mode to "none" and capture a run snapshot before mutating to "snap-proxy".
    gateway
        .admin()
        .update_web_access_settings(crate::db::models::WebAccessSettings {
            fetch_proxy_mode: "none".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    gateway
        .web_access()
        .capture_run_snapshot("snap-run", context.principal.api_key_id().unwrap())
        .await
        .unwrap();
    // Mutate fetch_proxy_mode after snapshot capture; the active run must keep its captured "none".
    gateway
        .admin()
        .update_web_access_settings(crate::db::models::WebAccessSettings {
            fetch_proxy_mode: "snap-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let in_run_target = gateway
        .web_access()
        .fetch_proxy_resolver_in_run(Some("snap-run"), context.principal.api_key_id().unwrap())
        .await
        .unwrap()
        .resolve(&url::Url::parse("https://8.8.8.8/snap").unwrap())
        .unwrap();
    assert_eq!(
        in_run_target,
        stravia_web_access::fetch::resource::FetchProxyTarget::Direct
    );
    gateway.web_access().release_run_snapshot("snap-run");

    // Reset back to "none" and execute ReadTool::execute (standalone tool observation path).
    gateway
        .admin()
        .update_web_access_settings(crate::db::models::WebAccessSettings {
            fetch_proxy_mode: "none".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let html = format!(
        "<!doctype html><html><body><p>{}</p></body></html>",
        "Persisted standalone diagnostics body. ".repeat(8)
    );
    let body_bytes = html.into_bytes();
    let body_len = body_bytes.len() as u64;
    let reader = ReadTool::with_public_fetcher(
        &gateway,
        Arc::new(StubStage1Fetcher::from_items([(
            "https://8.8.8.8/obs",
            Ok(stravia_web_access::fetch::resource::Stage1HttpResponse {
                status: 200,
                content_type: "text/html".into(),
                final_url: "https://8.8.8.8/obs".into(),
                headers_waf_challenge: false,
                body: body_bytes,
                attempts: 1,
                transferred_bytes: body_len,
            }),
        )])),
    );
    let standalone_ctx = ToolExecutionContext {
        run_id: "standalone-diag-run".into(),
        ..context
    };
    let out = PlatformTool::execute(
        &reader,
        json!({"path": "https://8.8.8.8/obs"}),
        standalone_ctx,
    )
    .await
    .unwrap();
    assert!(!out.is_error);
    gateway.observation.flush().await.unwrap();
    let crate::interaction_observation::SearchPool::Sqlite(obs_pool) =
        gateway.observation.search_pool()
    else {
        panic!("expected sqlite observation pool");
    };
    let interaction_id: String = sqlx::query_scalar(
        "SELECT interaction_id FROM inference_run_observations WHERE id='standalone-diag-run'",
    )
    .fetch_one(obs_pool)
    .await
    .unwrap();
    let detail = gateway
        .observation
        .get_interaction_events(
            &interaction_id,
            crate::interaction_observation::InteractionEventsQuery {
                after_sequence: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .expect("standalone detail");
    let finished = detail
        .runs
        .iter()
        .flat_map(|run| &run.events)
        .find(|event| event.kind == "platform_tool_finished")
        .expect("persisted platform_tool_finished");
    assert_eq!(
        finished.payload["diagnostics"]["fetch_stage"],
        "stage1_builtin_http"
    );
    assert_eq!(
        finished.payload["diagnostics"]["execution_location"],
        "platform_local"
    );
    assert_eq!(
        finished.payload["diagnostics"]["transferred_bytes"],
        body_len
    );
}
