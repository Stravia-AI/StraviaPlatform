use super::*;
use crate::Gateway;
use base64::Engine;
use bytes::Bytes;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod media_generation;
mod snapshots;
mod tool_executions;

pub(super) struct SkillFixture;

#[async_trait]
impl skills::SkillReadProvider for SkillFixture {
    async fn available(
        &self,
        _: &stravia_runtime_contract::Principal,
        _: skills::SkillCallerAccess<'_>,
    ) -> bool {
        true
    }
    async fn read(
        &self,
        context: &stravia_runtime_contract::hook::ToolExecutionContext,
        access: skills::SkillCallerAccess<'_>,
        target: skills::SkillPath,
    ) -> Result<
        stravia_runtime_contract::hook::PlatformToolOutput,
        stravia_runtime_contract::hook::PlatformToolError,
    > {
        assert!(context.read_scope.skills());
        match access {
            skills::SkillCallerAccess::ApiKey => assert!(context.principal.api_key_id().is_some()),
            skills::SkillCallerAccess::OAuth(grants) => {
                assert!(context.principal.cli_identity().is_some());
                assert_eq!(grants, &cli_grants());
            }
        }
        Ok(stravia_runtime_contract::hook::PlatformToolOutput::ok(
            json!({"file":target.path,"raw":target.options.raw}),
        ))
    }
}

#[async_trait]
impl skills::SkillCatalogProvider for SkillFixture {
    async fn catalog(
        &self,
        _: &ToolContext,
        access: skills::SkillCallerAccess<'_>,
        _: Option<&str>,
    ) -> Result<skills::SystemSkillDirectory, ToolError> {
        assert_eq!(access, skills::SkillCallerAccess::ApiKey);
        Ok(skills::SystemSkillDirectory {
            skills: vec![skills::SkillCliMeta {
                slug: "restricted".into(),
                description: "Restricted".into(),
                required_scopes: vec![],
                auth_kind: skills::SkillAuthKind::OAuth,
            }],
            files: [("SKILL.md".into(), "Restricted".into())].into(),
        })
    }
}

fn cli_grants() -> skills::OAuthSkillAccess {
    skills::OAuthSkillAccess {
        has_execute_tools: true,
        is_instance_admin: false,
        authorized_scopes: ["project", "stats"].into(),
    }
}

#[tokio::test]
async fn skill_providers_share_read_and_filter_catalog_for_project_keys() {
    let app = test_app_with_builder(Default::default(), |builder| {
        builder
            .skill_read_provider(Arc::new(SkillFixture))
            .skill_catalog_provider(Arc::new(SkillFixture))
    })
    .await;
    let tools = app.tools().await;
    let cli = app
        .gateway
        .authorize_tools(
            ToolContext::cli("owner".into(), "default".into())
                .with_oauth_skill_access(cli_grants()),
            "unified",
        )
        .await
        .unwrap();
    let output = cli
        .call(
            "StraviaRead",
            json!({"path":"stravia://skills/demo/docs/a.md:raw"}),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        output.structured_content,
        json!({"file":"docs/a.md","raw":true})
    );
    let directory = tools.skills(Some("restricted")).await.unwrap().unwrap();
    assert!(directory.skills.is_empty() && directory.files.is_empty());
    let list = tools.list().await.unwrap();
    let read = list
        .iter()
        .find(|t| t.exposed_name == "StraviaRead")
        .unwrap();
    assert!(
        read.description
            .as_ref()
            .unwrap()
            .contains("stravia://skills")
    );
    let result = tools
        .call(
            "StraviaRead",
            json!({"path":"stravia://skills/demo/docs/a.md:raw"}),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.structured_content,
        json!({"file":"docs/a.md","raw":true})
    );
}

#[derive(Clone)]
struct Contribution {
    name: &'static str,
    copies: usize,
    cli: bool,
    discoveries: Arc<AtomicUsize>,
    fail: bool,
}

impl Contribution {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            copies: 1,
            cli: false,
            discoveries: Default::default(),
            fail: false,
        }
    }
}

#[async_trait]
impl ToolCatalogContributor for Contribution {
    fn owns(&self, name: &str) -> bool {
        self.name == name
    }

    fn exposes_cli_extension(&self, name: &str) -> bool {
        self.cli && self.owns(name)
    }

    async fn list_visible_tools(
        &self,
        _: &Gateway,
        _: &ToolContext,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        self.discoveries.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(ToolError::new("catalog_offline", "Discovery failed"));
        }
        Ok(vec![
            ResolvedTool {
                timeout_hint_secs: None,
                exposed_name: self.name.into(),
                description: None,
                input_schema: json!({"type":"object"}),
                output_schema: None,
            };
            self.copies
        ])
    }

    async fn call_visible_tool(
        &self,
        _: &Gateway,
        name: &str,
        _: Value,
        _: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        assert_eq!(name, self.name);
        Ok(ToolOutput::success(json!(self.name)))
    }
}

#[async_trait]
impl crate::GatewayExtension for Contribution {
    async fn install(&self, _: &Gateway, ext: &mut crate::GatewayExtensions) -> anyhow::Result<()> {
        ext.tool_catalog_contributors.push(Arc::new(self.clone()));
        Ok(())
    }
}

#[tokio::test]
async fn contributors_extend_the_authorized_catalog_without_granting_cli_access() {
    let app = test_app_with_builder(Default::default(), |builder| {
        builder
            .extension(Arc::new(Contribution::new("second")))
            .tool_catalog_contributor(Arc::new(Contribution::new("first")))
    })
    .await;
    let tools = app.tools().await;
    let list = tools.list().await.unwrap();
    assert!(list.iter().any(|tool| tool.exposed_name == "echo"));
    for name in ["first", "second"] {
        assert!(list.iter().any(|tool| tool.exposed_name == name));
        let result = tools
            .call(name, json!({}), Default::default())
            .await
            .unwrap();
        assert_eq!(result.structured_content, json!(name));
    }
    let context = ToolContext::cli("owner".into(), "default".into());
    assert!(
        app.gateway
            .authorize_tools(context.clone(), "unknown")
            .await
            .is_err()
    );
    let cli = app
        .gateway
        .authorize_tools(context, "unified")
        .await
        .unwrap();
    assert!(
        !cli.list()
            .await
            .unwrap()
            .iter()
            .any(|tool| matches!(tool.exposed_name.as_str(), "first" | "second"))
    );
    assert_eq!(
        cli.call("second", json!({}), Default::default())
            .await
            .unwrap_err()
            .code,
        "tool_not_found"
    );
}

#[tokio::test]
async fn contributor_cannot_shadow_an_existing_tool_even_without_discovery() {
    let app = test_app_with_builder(Default::default(), |builder| {
        builder.extension(Arc::new(Contribution::new("echo")))
    })
    .await;
    let tools = app.tools().await;
    assert_eq!(
        tools
            .call("echo", json!({}), Default::default())
            .await
            .unwrap_err()
            .code,
        "tool_catalog_conflict"
    );
    assert_eq!(
        tools.list().await.unwrap_err().code,
        "tool_catalog_conflict"
    );
}

struct Primary(Contribution);

#[async_trait]
impl ToolCatalogProvider for Primary {
    fn exposes_cli_extension(&self, name: &str) -> bool {
        self.0.exposes_cli_extension(name)
    }

    async fn authorize_scope(
        &self,
        _: &Gateway,
        _: &ToolContext,
        _: &str,
    ) -> Result<(), ToolAccessError> {
        Ok(())
    }
    async fn list_visible_tools(
        &self,
        gateway: &Gateway,
        context: &ToolContext,
        _: &str,
    ) -> Result<Vec<ResolvedTool>, ToolError> {
        self.0.list_visible_tools(gateway, context).await
    }
    async fn call_visible_tool(
        &self,
        gateway: &Gateway,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        _: &str,
    ) -> Result<ToolOutput, ToolError> {
        self.0
            .call_visible_tool(gateway, name, arguments, context)
            .await
    }
}

#[tokio::test]
async fn contributor_calls_ignore_unrelated_discovery_failures_and_duplicates() {
    for fail in [true, false] {
        let unrelated = Contribution {
            fail,
            copies: 2,
            ..Contribution::new("other")
        };
        let app = test_app_with_builder(Default::default(), |builder| {
            builder
                .tool_catalog_provider(Arc::new(Primary(Contribution {
                    cli: true,
                    ..Contribution::new("primary")
                })))
                .extension(Arc::new(unrelated.clone()))
                .extension(Arc::new(Contribution {
                    cli: true,
                    ..Contribution::new("healthy")
                }))
        })
        .await;
        let key = app.tools().await;
        let cli = app
            .gateway
            .authorize_tools(
                ToolContext::cli("owner".into(), "default".into()),
                "unified",
            )
            .await
            .unwrap();
        for tools in [&key, &cli] {
            let result = tools
                .call("healthy", json!({}), Default::default())
                .await
                .unwrap();
            assert_eq!(result.structured_content, json!("healthy"));
        }
        let result = cli
            .call("primary", json!({}), Default::default())
            .await
            .unwrap();
        assert_eq!(result.structured_content, json!("primary"));
        assert_eq!(unrelated.discoveries.load(Ordering::SeqCst), 0);
        assert_eq!(
            key.list().await.unwrap_err().code,
            if fail {
                "catalog_offline"
            } else {
                "tool_catalog_conflict"
            }
        );
    }
}

#[tokio::test]
async fn contributor_calls_fail_closed_on_ambiguous_hidden_or_unverifiable_targets() {
    let app = test_app().await;
    let context = app.tools().await.context;
    for (primary, copies, owners, expected) in [
        (Contribution::new("primary"), 1, 2, "tool_catalog_conflict"),
        (Contribution::new("primary"), 2, 1, "tool_catalog_conflict"),
        (Contribution::new("primary"), 0, 1, "tool_not_found"),
        (Contribution::new("target"), 1, 1, "tool_catalog_conflict"),
        (
            Contribution {
                fail: true,
                ..Contribution::new("primary")
            },
            1,
            1,
            "catalog_offline",
        ),
    ] {
        let contributors = (0..owners)
            .map(|_| {
                Arc::new(Contribution {
                    copies,
                    ..Contribution::new("target")
                }) as Arc<dyn ToolCatalogContributor>
            })
            .collect();
        let catalog = ContributedCatalog::new(Some(Arc::new(Primary(primary))), contributors);
        let result = catalog
            .call_visible_tool(&app.gateway, "target", json!({}), &context, "unified")
            .await;
        assert_eq!(result.unwrap_err().code, expected);
    }
}

#[tokio::test]
async fn cli_opt_in_is_limited_to_unified_scope() {
    let app = test_app_with_builder(Default::default(), |builder| {
        builder
            .tool_catalog_provider(Arc::new(Primary(Contribution::new("primary"))))
            .extension(Arc::new(Contribution {
                cli: true,
                ..Contribution::new("extra")
            }))
    })
    .await;
    let context = ToolContext::cli("owner".into(), "default".into());
    for scope in ["unified", "custom"] {
        let tools = app
            .gateway
            .authorize_tools(context.clone(), scope)
            .await
            .unwrap();
        assert_eq!(
            tools
                .list()
                .await
                .unwrap()
                .iter()
                .any(|tool| tool.exposed_name == "extra"),
            scope == "unified"
        );
        let result = tools.call("extra", json!({}), Default::default()).await;
        if scope == "unified" {
            assert_eq!(result.unwrap().structured_content, json!("extra"));
        } else {
            assert_eq!(result.unwrap_err().code, "tool_not_found");
        }
    }
}

struct EchoTool;

#[async_trait]
impl PublicTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> Option<&str> {
        Some("Echo an integer")
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "value": { "type": "integer" }
            },
            "required": ["value"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": { "value": { "type": "integer" } },
            "required": ["value"],
            "additionalProperties": false
        }))
    }

    async fn available(&self, _context: &ToolContext) -> Result<bool, ToolError> {
        Ok(true)
    }

    async fn call(
        &self,
        arguments: Value,
        _context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        match arguments.get("value").and_then(Value::as_i64) {
            Some(-1) => Ok(ToolOutput::execution_error(json!({
                "value": -1
            }))),
            Some(-2) => Err(ToolError::new("echo_failed", "echo execution failed")),
            Some(7) => Ok(ToolOutput::success_with_content(
                arguments,
                vec![json!({"type":"text", "text":"seven"})],
            )),
            _ => Ok(ToolOutput::success(arguments)),
        }
    }
}

struct CooperativeCleanupTool {
    cleanups: Arc<AtomicUsize>,
}

#[async_trait]
impl PublicTool for CooperativeCleanupTool {
    fn name(&self) -> &str {
        "cooperative_cleanup"
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn deadline(&self) -> Duration {
        Duration::from_millis(1)
    }

    fn await_cancellation_cleanup(&self) -> bool {
        true
    }

    async fn available(&self, _context: &ToolContext) -> Result<bool, ToolError> {
        Ok(true)
    }

    async fn call(
        &self,
        _arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let (cancellation, _) = context.execution().expect("execution context");
        cancellation.cancelled().await;
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::execution_error(json!({
            "error": "cancelled"
        })))
    }
}

#[tokio::test]
async fn cooperative_tool_cleanup_completes_before_timeout_returns() {
    let cleanups = Arc::new(AtomicUsize::new(0));
    let registry = PublicToolRegistry::new(vec![Arc::new(CooperativeCleanupTool {
        cleanups: Arc::clone(&cleanups),
    })])
    .expect("registry");

    let error = registry
        .call(
            "cooperative_cleanup",
            json!({}),
            &ToolContext::new("key".into()),
        )
        .await
        .expect_err("tool timeout");

    assert_eq!(error.code, "timeout");
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
}

struct InvalidSchemaTool {
    output: bool,
}

#[async_trait]
impl PublicTool for InvalidSchemaTool {
    fn name(&self) -> &str {
        if self.output {
            "invalid_output"
        } else {
            "invalid_input"
        }
    }

    fn input_schema(&self) -> Value {
        if self.output {
            json!({ "type": "object" })
        } else {
            json!(true)
        }
    }

    fn output_schema(&self) -> Option<Value> {
        self.output.then_some(json!(false))
    }
    async fn available(&self, _context: &ToolContext) -> Result<bool, ToolError> {
        unreachable!("invalid schemas are rejected during registration")
    }

    async fn call(
        &self,
        _arguments: Value,
        _context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        unreachable!("invalid schemas are rejected during registration")
    }
}

struct TestApp {
    _data_dir: tempfile::TempDir,
    gateway: Gateway,
    key_id: String,
    token: String,
    endpoint: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn read_tool_responses_schema_accepts_path_and_body() {
    use crate::hook::tool::PlatformToolRegistry;
    use stravia_protocol_codec::codec::open_responses::encoder::ResponsesEncoder;
    use stravia_runtime_contract::hook::ToolId;
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, Role};

    let data_dir = tempfile::tempdir().expect("temp data dir");
    let gateway = Gateway::from_storage(
        crate::config::GatewayConfig {
            data_dir: data_dir.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(crate::storage::MemoryStorage::new(
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )),
    )
    .await
    .expect("gateway");
    let tool = read::ReadTool::new(&gateway);
    let public_schema = PublicTool::input_schema(&tool);
    let registry = PlatformToolRegistry::new(vec![Arc::new(tool)]).expect("registry");
    let exposed = registry
        .expose(&ToolId::new(read::TOOL_ID), &Default::default(), true)
        .expect("expose read tool");
    let mut input = AiItem::output_text("Read stravia://search");
    input.role = Role::User;
    let mut request = AiRequest::new("gpt-6-astra", vec![input]);
    request.tools = Some(vec![exposed.spec]);
    let (body, _) = ResponsesEncoder
        .encode_request(request)
        .expect("encode Responses request");
    let function = &body["tools"][0];
    assert_eq!(function["strict"], false);
    let schema = &function["parameters"];
    assert_eq!(schema["required"], json!(["path", "body"]));
    assert_eq!(schema["additionalProperties"], false);
    let validator = jsonschema::validator_for(schema).expect("valid schema");
    let search = json!({
        "path": "stravia://search",
        "body": {"question": "Rust", "allowed_domains": ["example.com"]},
    });
    assert!(validator.is_valid(&search));
    assert!(validator.is_valid(&json!({"path": "https://example.com/", "body": null})));
    assert!(!validator.is_valid(&json!({"path": 42, "body": null})));
    assert!(!validator.is_valid(&json!({"path": "stravia://search", "body": "not an object"})));
    assert!(!validator.is_valid(&json!({"path": "stravia://search", "question": "Rust"})));
    let mut legacy = search.clone();
    legacy["previous_path"] = json!("stravia://turns/abcdefghijklmnopqrstuvwxyzab");
    assert!(!validator.is_valid(&legacy));
    let public_validator =
        jsonschema::validator_for(&public_schema).expect("valid public tool schema");
    assert!(public_validator.is_valid(&search));
    assert!(public_validator.is_valid(&json!({"path": "stravia://artifacts/x"})));
}

async fn test_app() -> TestApp {
    test_app_with_config(Default::default()).await
}

async fn test_app_with_config(config: crate::config::GatewayConfig) -> TestApp {
    test_app_with_builder(config, std::convert::identity).await
}

async fn test_app_with_builder(
    mut config: crate::config::GatewayConfig,
    configure: impl FnOnce(crate::GatewayBuilder) -> crate::GatewayBuilder,
) -> TestApp {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    config.data_dir = data_dir.path().to_path_buf();
    let builder = crate::Gateway::builder(config).public_tool(Arc::new(EchoTool));
    let gateway = configure(builder).build().await.expect("gateway");
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "public tool key".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: true,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("test listener");
    let address = listener.local_addr().expect("listener address");
    let app = crate::proxy::server::create_router(gateway.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("public tool test server");
    });

    TestApp {
        _data_dir: data_dir,
        gateway,
        key_id: key.id,
        token: key.token,
        endpoint: format!("http://{address}"),
        server,
    }
}

async fn isolate_public_key_project(
    gateway: &Gateway,
    key_id: &str,
    name: &str,
    model_ids: Vec<String>,
) -> String {
    let project = gateway
        .admin()
        .create_project(crate::db::models::CreateProject {
            name: name.into(),
            allow_all_models: Some(false),
            model_ids,
            ..Default::default()
        })
        .await
        .expect("isolated public tool project");
    gateway
        .admin()
        .update_api_key(
            key_id,
            crate::db::models::UpdateApiKey {
                project_id: Some(project.id.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("bind public tool key to project");
    project.id
}

async fn serve_media_report(
    source_id: stravia_runtime_contract::artifact::ArtifactId,
    answer_prefix: String,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("Media provider listener");
    let address = listener.local_addr().expect("Media provider address");
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("Media provider request");
            let mut request = vec![0_u8; 32 * 1024];
            let read = socket.read(&mut request).await.expect("read Media request");
            observed.fetch_add(1, Ordering::SeqCst);
            assert!(
                String::from_utf8_lossy(&request[..read]).contains("data:image/jpeg;base64"),
                "Media Model must receive the JPEG derivative"
            );
            let source_path = format!("stravia://artifacts/{}", source_id.as_str());
            let report = json!({
                "answer": format!("{answer_prefix} [{source_path}]"),
                "artifacts": [{"path": source_path}],
                "limitations": []
            })
            .to_string();
            let body = json!({
                "id": "chatcmpl-media",
                "object": "chat.completion",
                "created": 1,
                "model": "vision",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": report},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write Media response");
        }
    });
    (format!("http://{address}/v1"), calls)
}

async fn media_test_app() -> (
    TestApp,
    stravia_runtime_contract::artifact::ArtifactId,
    Arc<AtomicUsize>,
) {
    media_test_app_with_answer("Public tool understood the image").await
}

async fn media_test_app_with_answer(
    answer_prefix: &str,
) -> (
    TestApp,
    stravia_runtime_contract::artifact::ArtifactId,
    Arc<AtomicUsize>,
) {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let config = crate::config::GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    };
    let gateway = crate::Gateway::new(config).await.expect("Gateway");
    let key = gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: None,
            key: None,
            name: "Media key".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("API key");
    let principal = stravia_runtime_contract::Principal::new(key.id.clone());
    let source = gateway
            .media_derivatives
            .as_ref()
            .expect("Media store")
            .create_source(
                &principal,
                "image/png",
                Bytes::from(
                    base64::engine::general_purpose::STANDARD
                        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
                        .expect("PNG fixture"),
                ),
                Duration::from_secs(60 * 60),
            )
            .await
            .expect("source Artifact");
    let (provider_url, calls) =
        serve_media_report(source.id.clone(), answer_prefix.to_owned()).await;
    let provider = gateway
        .admin()
        .create_provider(crate::db::models::CreateProvider {
            name: Some("Vision".into()),
            source: crate::db::models::ProviderSourceInput::Custom {
                vendor: "custom".into(),
                channel: "default".into(),
                protocol: Some("openai-compatible".into()),
                base_url: provider_url,
                models_source: None,
                static_models: None,
            },
            credential: crate::db::models::ProviderCredentialInput::ApiKey {
                value: "test-key".into(),
            },
            vendor_options: Default::default(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await
        .expect("Media Provider");
    gateway
        .admin()
        .create_manual_provider_model(
            &provider.id,
            "vision",
            crate::provider_models::CreateManualProviderModel {
                metadata: json!({
                    "id": "vision",
                    "reasoning_efforts": ["medium"],
                    "modalities": {"input": ["text", "image"], "output": ["text"]}
                }),
                template_id: None,
            },
        )
        .await
        .expect("Media Provider Model");
    let model = gateway
        .admin()
        .create_model(crate::db::models::CreateRoute {
            purpose: crate::db::models::RoutePurpose::Inference,
            model_id: "public-vision".into(),
            display_name: None,
            balance: None,
            targets: vec![crate::db::models::CreateTarget {
                provider_id: provider.id,
                worker_id: None,
                worker_engine_id: None,
                model: "vision".into(),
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
        .await
        .expect("Media Model");
    isolate_public_key_project(
        &gateway,
        &key.id,
        "Media project",
        vec![model.id.to_string()],
    )
    .await;
    gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: true,
                model_id: Some(model.id.into()),
                thinking_level: Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium),
                ..Default::default()
            },
        )
        .await
        .expect("enable Media Understanding");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("public tool listener");
    let address = listener.local_addr().expect("public tool address");
    gateway
        .admin()
        .set_setting(
            "artifact_settings",
            &serde_json::to_string(&crate::agent::artifact::ArtifactSettings {
                client_base_url: format!("http://{address}"),
                ..Default::default()
            })
            .expect("Artifact settings"),
        )
        .await
        .expect("configure Artifact downloads");
    let app = crate::proxy::server::create_router(gateway.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("public tool test server");
    });
    (
        TestApp {
            _data_dir: data_dir,
            gateway,
            key_id: key.id,
            token: key.token,
            endpoint: format!("http://{address}"),
            server,
        },
        source.id,
        calls,
    )
}

async fn key_tools(gateway: &Gateway, key_id: &str) -> AuthorizedTools {
    let key = gateway.admin().get_api_key(key_id).await.unwrap();
    gateway
        .authorize_tools(
            ToolContext::new(key_id.to_owned()).with_project_id(key.project_id),
            "unified",
        )
        .await
        .unwrap()
}

impl TestApp {
    async fn tools(&self) -> AuthorizedTools {
        key_tools(&self.gateway, &self.key_id).await
    }
}

#[test]
fn registry_rejects_non_object_schemas() {
    for output in [false, true] {
        let error = PublicToolRegistry::new(vec![Arc::new(InvalidSchemaTool { output })])
            .err()
            .expect("invalid schema rejection");
        assert!(error.to_string().contains("schema must be an object"));
    }
}

#[tokio::test]
async fn public_catalog_rechecks_history_access_without_a_transport_session() {
    let app = test_app().await;
    let context = crate::public_tools::ToolContext::new(app.key_id.clone());
    assert!(matches!(
        app.gateway
            .authorize_tools(context.clone(), "unregistered")
            .await,
        Err(crate::public_tools::ToolAccessError::NotFound(_))
    ));
    let tools = app
        .gateway
        .authorize_tools(context, "unified")
        .await
        .unwrap();
    for enabled in [true, false] {
        app.gateway
            .admin()
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(false),
                    history_recall_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let result = tools
            .call(
                "StraviaRead",
                json!({"path": "stravia://history/"}),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.is_error, !enabled);
        if enabled {
            assert_eq!(result.structured_content["read_path"], "stravia://history/");
        } else {
            assert_eq!(result.structured_content["error"]["code"], "read_failed");
        }
        let listed = tools.list().await.unwrap();
        let read = listed
            .iter()
            .find(|tool| tool.exposed_name == "StraviaRead")
            .unwrap();
        assert_eq!(
            read.description
                .as_deref()
                .unwrap()
                .contains("stravia://history/"),
            enabled
        );
    }
}

#[tokio::test]
async fn cli_does_not_inherit_a_registered_key_tool() {
    let app = test_app().await;
    let tools = app
        .gateway
        .authorize_tools(
            ToolContext::cli("owner".into(), "default".into()),
            "unified",
        )
        .await
        .unwrap();
    assert!(
        !tools
            .list()
            .await
            .unwrap()
            .iter()
            .any(|tool| tool.exposed_name == "echo")
    );
    let denied = tools
        .call("echo", json!({"value": 42}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(denied.code, "tool_not_found");
}

#[tokio::test]
async fn public_catalog_rejects_host_tools_after_key_revocation() {
    let app = test_app().await;
    let tools = app
        .gateway
        .authorize_tools(ToolContext::new(app.key_id.clone()), "unified")
        .await
        .unwrap();
    assert!(
        tools
            .list()
            .await
            .unwrap()
            .iter()
            .any(|tool| tool.exposed_name == "echo")
    );
    app.gateway
        .admin()
        .update_api_key(
            &app.key_id,
            crate::db::models::UpdateApiKey {
                is_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let denied = tools
        .call("echo", json!({"value": 42}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(denied.code, "authorization_failed");
    assert_eq!(tools.list().await.unwrap_err().code, "authorization_failed");
}

#[tokio::test]
async fn public_catalog_exposes_schemas_and_distinguishes_execution_and_dispatch_errors() {
    let app = test_app().await;
    let tools = app.tools().await;
    let listed = tools.list().await.unwrap();
    let tool = listed
        .iter()
        .find(|tool| tool.exposed_name == "echo")
        .unwrap();
    assert_eq!(tool.description.as_deref(), Some("Echo an integer"));
    assert_eq!(tool.input_schema["properties"]["value"]["type"], "integer");
    assert!(tool.output_schema.as_ref().is_some_and(Value::is_object));
    let echo = |value: i32| tools.call("echo", json!({"value":value}), Default::default());
    let success = echo(42).await.unwrap();
    assert_eq!(success.structured_content, json!({"value":42}));
    assert!(!success.is_error);
    let rendered = echo(7).await.unwrap();
    assert_eq!(rendered.structured_content, json!({"value":7}));
    assert_eq!(
        rendered.content,
        vec![json!({"type":"text", "text":"seven"})]
    );
    let failure = echo(-1).await.unwrap();
    assert!(failure.is_error);
    assert_eq!(failure.structured_content, json!({"value":-1}));
    assert_eq!(echo(-2).await.unwrap_err().code, "echo_failed");
}

#[tokio::test]
async fn public_catalog_calls_media_with_a_principal_owned_artifact() {
    let (app, source_id, media_calls) = media_test_app().await;
    let client = app.tools().await;
    let listed = client.list().await.unwrap();
    assert!(listed.iter().any(|tool| tool.exposed_name == "StraviaRead"));
    for name in ["understand_media", "web_search", "web_fetch"] {
        assert!(listed.iter().all(|tool| tool.exposed_name != name));
        let rejected = client
            .call(name, json!({}), Default::default())
            .await
            .unwrap_err();
        assert_eq!(rejected.code, "tool_not_found");
    }
    let source_path = format!("stravia://artifacts/{}", source_id.as_str());
    let arguments = json!({"path": &source_path});
    let result = client
        .call("StraviaRead", arguments, Default::default())
        .await
        .expect("media read");

    assert!(!result.is_error, "{:?}", result.structured_content);
    let structured = result.structured_content;
    assert!(structured.get("turn_id").is_none());
    assert_eq!(structured["report"]["artifacts"][0]["path"], source_path);
    assert!(
        structured["report"]["artifacts"][0]
            .get("artifact_id")
            .is_none()
    );
    assert!(
        !structured["report"]["answer"]
            .as_str()
            .unwrap_or_default()
            .contains("[sa:")
    );
    assert!(
        structured["report"]["answer"]
            .as_str()
            .is_some_and(|answer| answer.contains("Public tool understood"))
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 1);

    let mut second_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut second_bytes, image::ImageFormat::Png)
        .expect("second PNG fixture");
    let second_source = app
        .gateway
        .artifact_store()
        .expect("Artifact store")
        .ingest(
            &stravia_runtime_contract::Principal::new(app.key_id.clone()),
            "image/png",
            None,
            stravia_runtime_contract::artifact::bytes_stream(Bytes::from(
                second_bytes.into_inner(),
            )),
            Duration::from_secs(3600),
        )
        .await
        .expect("second input Artifact");
    let second_source_path = format!("stravia://artifacts/{}", second_source.id.as_str());
    let previous_path = structured["path"].as_str().expect("first Media Turn");
    let continued = client
        .call(
            "StraviaRead",
            json!({
                "path": previous_path,
                "body": {
                    "question": "What else is visible?",
                    "attachments": [&second_source_path],
                },
            }),
            Default::default(),
        )
        .await
        .expect("Media continuation");
    assert!(!continued.is_error, "{:?}", continued.structured_content);
    let continued = continued.structured_content;
    assert_ne!(
        continued["path"].as_str().expect("next Media Turn"),
        previous_path
    );
    assert_eq!(continued["artifacts"][0]["path"], second_source_path);
    assert_eq!(continued["report"]["artifacts"][0]["path"], source_path);
    assert!(
        continued["report"]["answer"]
            .as_str()
            .is_some_and(|answer| { answer.contains(&format!("[{source_path}]")) })
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn media_continuation_without_attachments_reuses_the_parent_sources() {
    let (app, source_id, media_calls) = media_test_app().await;
    let client = app.tools().await;
    let source_path = format!("stravia://artifacts/{}", source_id.as_str());
    let first = client
        .call(
            "StraviaRead",
            json!({"path": &source_path}),
            Default::default(),
        )
        .await
        .expect("first Media turn");
    assert!(!first.is_error, "{:?}", first.structured_content);
    let first = first.structured_content;
    let turn_path = first["path"].as_str().expect("first Media Turn").to_owned();

    let continued = client
        .call(
            "StraviaRead",
            json!({"path": &turn_path, "body": {"question": "Anything else?"}}),
            Default::default(),
        )
        .await
        .expect("Media continuation without attachments");
    assert!(!continued.is_error, "{:?}", continued.structured_content);
    let continued = continued.structured_content;
    assert_ne!(
        continued["path"].as_str().expect("next Media Turn"),
        turn_path
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn turn_continuation_rejects_fields_that_do_not_fit_the_turn_kind() {
    use stravia_runtime_contract::turn_chain::{TurnCommit, TurnNodeId, TurnNodeKind};

    let (app, _, media_calls) = media_test_app().await;
    let client = app.tools().await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let mut turns = Vec::new();
    for kind in [
        TurnNodeKind::WebSearch,
        TurnNodeKind::Agent,
        TurnNodeKind::Response,
    ] {
        let id = match kind {
            TurnNodeKind::WebSearch => TurnNodeId::web_search(),
            TurnNodeKind::Agent => TurnNodeId::agent(),
            TurnNodeKind::Response => TurnNodeId::response(),
        };
        app.gateway
            .turn_chains
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind,
                parent_id: None,
                principal: principal.clone(),
                payload_version: 1,
                payload: json!({"system": "continuation fixture"}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("Turn fixture");
        turns.push(id.reference());
    }
    let missing = TurnNodeId::agent().reference();
    let cases = [
        (
            json!({"path": turns[0], "body": {"question": "more", "attachments": ["stravia://artifacts/abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabc"]}}),
            "body.attachments",
        ),
        (
            json!({"path": turns[1], "body": {"question": "more", "allowed_domains": ["example.com"]}}),
            "body.allowed_domains",
        ),
        (
            json!({"path": turns[2], "body": {"question": "more"}}),
            "Turn cannot be continued with StraviaRead",
        ),
        (
            json!({"path": missing, "body": {"question": "more"}}),
            "Turn unavailable",
        ),
    ];
    for (arguments, expected) in cases {
        let result = client
            .call("StraviaRead", arguments.clone(), Default::default())
            .await
            .expect("structured rejection");
        assert!(result.is_error, "{arguments}: {result:?}");
        assert!(
            result.structured_content.to_string().contains(expected),
            "{arguments}: expected {expected:?} in {:?}",
            result.structured_content
        );
    }
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn public_catalog_reads_html_and_raw_text_without_media_execution() {
    let (app, _, calls) = media_test_app().await;
    let client = app.tools().await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let store = app.gateway.artifact_store().expect("Artifact store");
    let html = Bytes::from_static(b"<p>caf\xe9 &amp; th\xe9</p>");
    let source = store
        .ingest(
            &principal,
            "text/html; charset=iso-8859-1",
            Some(html.len() as u64),
            stravia_runtime_contract::artifact::bytes_stream(html),
            Duration::from_secs(3600),
        )
        .await
        .expect("HTML source");
    let result = client
        .call(
            "StraviaRead",
            json!({"path": source.reference(), "body": {"question": "Explain"}}),
            Default::default(),
        )
        .await
        .expect("read HTML");
    assert!(!result.is_error, "{:?}", result.structured_content);
    let result = result.structured_content;
    assert_eq!(result["content"], "café \\& thé");
    assert_eq!(result["representation"], "markdown");
    assert_eq!(result["question_applied"], false);
    assert!(result.get("download_url").is_none());
    let raw = client
        .call(
            "StraviaRead",
            json!({"path": format!("{}:raw", source.reference())}),
            Default::default(),
        )
        .await
        .expect("read raw HTML");
    assert!(!raw.is_error, "{:?}", raw.structured_content);
    let raw = raw.structured_content;
    assert_eq!(raw["content"], "<p>café &amp; thé</p>");
    assert_eq!(raw["representation"], "raw");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn public_catalog_rejects_invalid_raw_and_unsupported_content_operations() {
    let (app, _, calls) = media_test_app().await;
    let client = app.tools().await;
    let principal = stravia_runtime_contract::Principal::new(app.key_id.clone());
    let store = app.gateway.artifact_store().expect("Artifact store");
    for (mime, bytes, selector, question) in [
        ("text/plain; charset=utf-8", &b"\xff"[..], ":raw", None),
        ("application/zip", &b"PK\x03\x04"[..], "", Some("Explain")),
        ("image/gif", &b"GIF89a"[..], "", None),
    ] {
        let source = store
            .ingest(
                &principal,
                mime,
                Some(bytes.len() as u64),
                stravia_runtime_contract::artifact::bytes_stream(Bytes::copy_from_slice(bytes)),
                Duration::from_secs(3600),
            )
            .await
            .expect("source");
        let arguments = json!({
            "path": format!("{}{selector}", source.reference()),
            "question": question,
        });
        let result = client
            .call("StraviaRead", arguments, Default::default())
            .await
            .expect("structured rejection");
        assert!(result.is_error, "{mime}: {:?}", result.structured_content);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn artifact_download_remains_available_without_media_and_rejects_other_principals() {
    let (app, source_id, media_calls) = media_test_app().await;
    let current = app
        .gateway
        .admin()
        .get_media_understanding_config()
        .await
        .expect("Media config");
    app.gateway
        .admin()
        .update_media_understanding_config(
            stravia_media::MediaKind::Image,
            stravia_media::admin::MediaUnderstandingConfigUpdate {
                enabled: false,
                model_id: current.image.model_id,
                thinking_level: current.image.thinking_level,
                ..Default::default()
            },
        )
        .await
        .expect("disable Media Understanding");

    let client = app.tools().await;
    let reference = format!("stravia://artifacts/{}", source_id.as_str());
    let read_arguments = json!({"path": format!("{reference}:download")});
    let result = client
        .call("StraviaRead", read_arguments.clone(), Default::default())
        .await
        .expect("Artifact download grant");
    assert!(!result.is_error, "{:?}", result.structured_content);
    let download = result.structured_content;
    assert_eq!(download["path"], reference);
    let response = reqwest::get(download["download_url"].as_str().expect("download URL"))
        .await
        .expect("signed file download");
    assert!(response.status().is_success());
    assert_eq!(
        response.bytes().await.expect("downloaded file").as_ref(),
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
            .expect("source PNG").as_slice()
    );
    let understanding = client
        .call(
            "StraviaRead",
            json!({"path": reference, "question": "Describe"}),
            Default::default(),
        )
        .await
        .expect("disabled understanding result");
    assert!(understanding.is_error);

    let other = app
        .gateway
        .admin()
        .create_api_key(crate::db::models::CreateApiKey {
            project_id: Some(
                app.gateway
                    .admin()
                    .get_api_key(&app.key_id)
                    .await
                    .expect("owner key")
                    .project_id,
            ),
            key: None,
            name: "Other public tool owner".into(),
            rpm_limit: None,
            expires_at: None,
            transparent_injection_enabled: false,
            history_recall_enabled: false,
            spend_reset_policy: None,
            spend_limit: None,
        })
        .await
        .expect("other API key");
    let other_client = key_tools(&app.gateway, &other.id).await;
    let denied = other_client
        .call("StraviaRead", read_arguments, Default::default())
        .await
        .expect("ownership rejection");
    assert!(denied.is_error);
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn media_tool_requires_project_capability_independently_from_transparent_injection() {
    let (app, source_id, media_calls) = media_test_app().await;
    let admin = app.gateway.admin();
    let project_id = admin.get_api_key(&app.key_id).await.unwrap().project_id;
    let client = app.tools().await;
    // Changing only the Key's injection flag never removes an enabled public tool capability.
    for enabled in [false, true] {
        admin
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let listed = client.list().await.unwrap();
        assert!(listed.iter().any(|tool| tool.exposed_name == "StraviaRead"));
        let advertised = listed
            .iter()
            .find(|tool| tool.exposed_name == "StraviaRead")
            .unwrap()
            .description
            .as_deref()
            .unwrap();
        assert!(advertised.contains("Media:"), "{advertised}");
    }
    admin
        .update_project_media_understanding_image_override(
            &project_id,
            crate::project_features::FeatureOverride::Override(
                crate::project_features::ImageUnderstandingOverride::default(),
            ),
        )
        .await
        .expect("disable project image understanding");

    let listed = client.list().await.unwrap();
    let reader = listed
        .iter()
        .find(|tool| tool.exposed_name == "StraviaRead")
        .expect("owned artifact reads remain discoverable");
    let advertised = reader.description.as_deref().unwrap();
    assert!(!advertised.contains("Media:"), "{advertised}");
    let denied = client
        .call(
            "StraviaRead",
            json!({"path": format!("stravia://artifacts/{}", source_id.as_str()),
                    "body": {"question": "Describe"}}),
            Default::default(),
        )
        .await
        .expect("disabled project understanding result");
    assert!(denied.is_error, "{denied:?}");
    assert!(
        serde_json::to_string(&denied.structured_content)
            .unwrap()
            .contains("unavailable"),
        "{denied:?}"
    );
    assert_eq!(media_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn web_search_requires_project_capability_independently_from_transparent_injection() {
    struct CountingSearchHandler(Arc<AtomicUsize>);

    #[async_trait]
    impl read::SearchReadHandler for CountingSearchHandler {
        async fn search(
            &self,
            _request: stravia_web_search::PublicSearchRequest,
            _context: stravia_runtime_contract::hook::ToolExecutionContext,
        ) -> Result<
            stravia_runtime_contract::hook::PlatformToolOutput,
            stravia_runtime_contract::hook::PlatformToolError,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(stravia_runtime_contract::hook::PlatformToolError::new(
                "search handler reached",
            ))
        }
    }

    let app = test_app().await;
    let project_id =
        isolate_public_key_project(&app.gateway, &app.key_id, "Search project", Vec::new()).await;
    stravia_web_search::SettingsWebSearchConfigStore::new(app.gateway.storage.settings())
        .save(&stravia_web_search::WebSearchConfig {
            revision: 1,
            enabled: true,
            backend: None,
            updated_at: "2026-08-17T00:00:00Z".into(),
        })
        .await
        .expect("enable Web Search gate");
    let calls = Arc::new(AtomicUsize::new(0));
    let reader = read::ReadTool::with_search_handler(
        &app.gateway,
        Arc::new(CountingSearchHandler(calls.clone())),
    );
    let context = ToolContext::new(app.key_id.clone()).with_project_id(project_id.clone());
    let arguments = json!({"path": "stravia://search", "body": {"question": "Search the claim"}});
    let client = app.tools().await;
    for enabled in [false, true] {
        app.gateway
            .admin()
            .update_api_key(
                &app.key_id,
                crate::db::models::UpdateApiKey {
                    transparent_injection_enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let listed = client.list().await.unwrap();
        let advertised = listed
            .iter()
            .find(|tool| tool.exposed_name == "StraviaRead")
            .unwrap()
            .description
            .as_deref()
            .unwrap();
        assert!(advertised.contains("stravia://search"), "{advertised}");
        // Exercise the public tool consumer with a counting handler, not an unbound real backend.
        let reached = PublicTool::call(&reader, arguments.clone(), &context)
            .await
            .unwrap();
        assert!(
            serde_json::to_string(&reached.structured_content)
                .unwrap()
                .contains("search handler reached")
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    app.gateway
        .admin()
        .update_project_web_search_override(
            &project_id,
            crate::project_features::FeatureOverride::Override(
                crate::project_features::WebSearchOverride::default(),
            ),
        )
        .await
        .expect("disable project Web Search");

    let listed = client.list().await.unwrap();
    let advertised = listed
        .iter()
        .find(|tool| tool.exposed_name == "StraviaRead")
        .unwrap()
        .description
        .as_deref()
        .unwrap();
    assert!(!advertised.contains("stravia://search"), "{advertised}");
    let unavailable = client
        .call("StraviaRead", arguments.clone(), Default::default())
        .await
        .expect("structured unavailable result");
    assert!(unavailable.is_error, "{unavailable:?}");
    assert!(
        serde_json::to_string(&unavailable.structured_content)
            .unwrap()
            .contains("Networking is unavailable")
    );
    let denied = PublicTool::call(&reader, arguments, &context)
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&denied.structured_content)
            .unwrap()
            .contains("Networking is unavailable")
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "disabled searches must not reach the handler"
    );
}

#[tokio::test]
async fn standalone_public_observation_records_authenticated_project_snapshot() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use stravia_runtime_contract::protocol::ir::{AiItem, AiRequest, MessageContent, Role};

    let app = test_app().await;
    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "Tool Obs Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let api_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(
            None,
            CreateApiKey {
                key: None,
                name: "Tool Obs Key".into(),
                project_id: Some(project.id.clone()),
                rpm_limit: None,
                spend_reset_policy: None,
                spend_limit: None,
                transparent_injection_enabled: false,
                history_recall_enabled: false,
                expires_at: None,
            },
        )
        .await
        .expect("create api key");

    let run_id = stravia_runtime_contract::identifier::new_id();
    let scope =
        crate::public_tools::bridge::StandaloneToolObservationScope::enter(&app.gateway, || {
            crate::public_tools::bridge::StandaloneToolObservation {
                run_id: run_id.clone(),
                principal: stravia_runtime_contract::Principal::new(api_key.id.clone()),
                tool_name: "StraviaRead".into(),
                route_id: "StraviaRead".into(),
                model_display_name: Some("StraviaRead".into()),
                client_request: AiRequest::new(
                    "StraviaRead",
                    vec![AiItem {
                        role: Role::User,
                        content: MessageContent::Text(Arc::new(
                            "{\"path\":\"stravia://test\"}".into(),
                        )),
                        tool_calls: None,
                        tool_call_id: None,
                        meta: None,
                    }],
                ),
            }
        })
        .await;
    let _: Result<(), ()> = scope.run(async { Ok(()) }, |_| ("completed", None)).await;
    let admin = app.gateway.admin();
    admin.observation_flush().await.expect("flush observations");

    let forest = admin
        .observation_forest(Default::default())
        .await
        .expect("observation forest");
    let interaction = forest
        .roots
        .iter()
        .flat_map(|root| root.interactions.iter())
        .find(|item| item.first_route_id == "StraviaRead")
        .expect("standalone public tool interaction recorded");
    assert_eq!(interaction.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(
        interaction.project_name.as_deref(),
        Some("Tool Obs Project")
    );
}

#[tokio::test]
async fn generate_tool_project_override_on_when_global_default_off() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use crate::media_generation::ImageGenerationConfig;
    use crate::project_features::FeatureOverride;

    let app = test_app().await;
    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "Image Gen Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let project_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(
            None,
            CreateApiKey {
                key: None,
                name: "Image Gen Key".into(),
                project_id: Some(project.id.clone()),
                rpm_limit: None,
                spend_reset_policy: None,
                spend_limit: None,
                transparent_injection_enabled: false,
                history_recall_enabled: false,
                expires_at: None,
            },
        )
        .await
        .expect("create project key");

    // Global media generation is OFF by default; enable image generation only on `project`.
    let mut overrides = crate::project_features::ProjectFeatureOverrides::default();
    overrides.media_generation.image =
        FeatureOverride::Override(ImageGenerationConfig { enabled: true });
    app.gateway
        .storage
        .projects()
        .expect("project store")
        .update_feature_overrides(&project.id, overrides.to_json().unwrap())
        .await
        .expect("save project overrides");

    let tool = crate::media_generation::platform::GenerateTool::new(&app.gateway);
    assert!(!tool.platform_capability_available().await);
    assert!(
        tool.platform_capability_available_for_project(&project.id)
            .await
    );
    assert!(
        !tool
            .platform_capability_available_for_project(crate::db::models::DEFAULT_PROJECT_ID)
            .await
    );

    let default_ctx = ToolContext::new(app.key_id.clone());
    assert!(
        !tool
            .available(&default_ctx)
            .await
            .expect("default available")
    );

    let project_ctx = ToolContext::new(project_key.id.clone()).with_project_id(project.id.clone());
    assert!(
        !tool
            .available(&project_ctx)
            .await
            .expect("no eligible Routes in project")
    );
}

#[tokio::test]
async fn agent_call_public_tool_project_override_on_when_global_default_off() {
    use crate::db::models::{CreateApiKey, CreateProject};
    use crate::project_features::{FeatureOverride, ImageUnderstandingOverride, WebSearchOverride};
    use stravia_runtime_contract::agent::AgentDefinitionId;

    let app = test_app().await;
    let route = crate::db::models::RouteConfig {
        id: crate::db::identity::RouteKey::from("route-proj-override"),
        model_id: crate::db::identity::RouteId::from("proj-override-model"),
        display_name: None,
        purpose: Some(crate::db::models::RoutePurpose::Inference),
        web_search_bound: false,
        default_thinking_level: None,
        billing: None,
        balance: "traffic_equalization".into(),
        is_enabled: true,
        created_at: String::new(),
        supported_thinking_levels: Vec::new(),
        max_output_tokens: None,
        context_window: None,
        supports_image_input: true,
        supports_remote_compaction: false,
        targets: Vec::new(),
    };
    let mut models = app.gateway.model_cache.load().models().to_vec();
    models.push(route.clone());
    app.gateway
        .store_model_cache(crate::router::RouteCache::from_models(models));

    let project = app
        .gateway
        .storage
        .projects()
        .expect("project store")
        .create(CreateProject {
            name: "Agent Override Project".into(),
            description: String::new(),
            icon: Default::default(),
            is_enabled: Some(true),
            rpm_limit: None,
            spend_reset_policy: None,
            spend_limit: None,
            allow_all_models: Some(true),
            model_ids: vec![],
        })
        .await
        .expect("create project");
    let project_key = app
        .gateway
        .storage
        .api_keys()
        .expect("api key store")
        .create(
            None,
            CreateApiKey {
                key: None,
                name: "Agent Override Key".into(),
                project_id: Some(project.id.clone()),
                rpm_limit: None,
                spend_reset_policy: None,
                spend_limit: None,
                transparent_injection_enabled: false,
                history_recall_enabled: false,
                expires_at: None,
            },
        )
        .await
        .expect("create project key");

    let mut overrides = crate::project_features::ProjectFeatureOverrides::default();
    overrides.media_understanding.image = FeatureOverride::Override(ImageUnderstandingOverride {
        enabled: true,
        model_id: Some(route.id.to_string()),
        thinking_level: None,
    });
    overrides.web_search = FeatureOverride::Override(WebSearchOverride {
        enabled: true,
        backend: Some(stravia_web_search::WebSearchBackendDraft::External {
            route_id: Some(route.model_id.to_string()),
        }),
    });
    app.gateway
        .storage
        .projects()
        .expect("project store")
        .update_feature_overrides(&project.id, overrides.to_json().unwrap())
        .await
        .expect("save project overrides");

    let runner = crate::agent::AgentRunner::new(
        app.gateway.agent_definitions.clone(),
        Arc::clone(&app.gateway.model_turn),
        vec![],
        Arc::clone(&app.gateway.turn_chains),
    )
    .expect("runner");

    let mu_tool = crate::agent::AgentCallPublicTool::new(
        AgentDefinitionId::new(stravia_media::MEDIA_DEFINITION_ID),
        "media_understanding",
        "Media understanding".into(),
        runner.clone(),
        app.gateway.clone(),
    );
    let ws_tool = crate::agent::AgentCallPublicTool::new(
        AgentDefinitionId::new("web_search"),
        "web_search",
        "Web search".into(),
        runner,
        app.gateway.clone(),
    );

    assert!(!mu_tool.platform_capability_available().await);
    assert!(
        mu_tool
            .platform_capability_available_for_project(&project.id)
            .await
    );
    assert!(!ws_tool.platform_capability_available().await);
    assert!(
        ws_tool
            .platform_capability_available_for_project(&project.id)
            .await
    );

    let default_ctx = ToolContext::new(app.key_id.clone());
    assert!(!mu_tool.available(&default_ctx).await.expect("mu default"));
    assert!(!ws_tool.available(&default_ctx).await.expect("ws default"));

    let project_ctx = ToolContext::new(project_key.id.clone()).with_project_id(project.id.clone());
    assert!(mu_tool.available(&project_ctx).await.expect("mu project"));
    assert!(ws_tool.available(&project_ctx).await.expect("ws project"));
}
