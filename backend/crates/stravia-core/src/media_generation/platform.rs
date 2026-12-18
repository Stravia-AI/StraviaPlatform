use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use stravia_runtime_contract::{
    CancellationToken, Principal,
    hook::{
        ActionBatch, EventKind, GenerateExposureScope, Hook, HookAction, HookDescriptor, HookEvent,
        HookId, HookRejection, HookSession, PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT,
        PlatformExecutionPolicy, PlatformTool, PlatformToolError, PlatformToolOutput, RequestPatch,
        SessionContext, ToolExecutionContext, ToolId,
    },
    protocol::ir::{ToolChoice, ToolSpec},
};

use super::{GenerationError, config, execution};
use crate::{
    Gateway,
    proxy::security::Security,
    public_tools::{PublicTool, ToolContext, ToolError, ToolOutput},
};

pub(crate) const TOOL_ID: &str = "media-generation";
pub(crate) const TOOL_NAME: &str = "StraviaGenerate";
const LIMIT: Duration = PUBLIC_BOUNDED_TOOL_EXECUTION_LIMIT;

const IMAGE_DESCRIPTION: &str = "Generate one image (`type: \"image\"`) from `input.prompt`, optionally with ordered JPEG/PNG/WebP `reference_images` (owned `stravia://artifacts/<artifact-id>` paths without selectors, or public HTTP(S) image URLs; max 32 MiB and 25 MP each). The selected Route only uses models that support the supplied number of references and, when `background` is `\"transparent\"`, only targets supporting transparent backgrounds. `aspect_ratio` and `resolution` are provider preferences, not guarantees.\nReturns `path` (reusable Artifact reference), actual dimensions (`media.width`, `media.height`), and a 15-minute `download_url`. Display the image directly with `![description](download_url)`—no extra `StraviaRead` is needed for a fresh result.";

const SPEECH_DESCRIPTION: &str = "Generate one speech audio file (`type: \"speech\"`) from `input.text` (non-empty, max 4096 characters), with optional `voice` (omitted uses the configured default voice), optional `instructions` (max 4096 characters), optional `speed` (0.25 to 4.0, default 1.0), and optional `format` (`mp3`, `wav`, `opus`, or `flac`, default `mp3`; headless `pcm` is not allowed).\nReturns `path` (reusable Artifact reference), `mime_type`, `size`, `media.duration_ms`, `voice_used`, and a 15-minute `download_url`.";

const SHARED_FOOTER: &str = "Never output any `stravia://` URI in user-facing text, Markdown links, titles, or alt text; keep `path` internal for `StraviaRead` (`<path>:download`) when a new link is needed. If link issuance fails after storage, the error returns the retained `artifact`; refresh its link instead of regenerating.\nWaits up to 60s before returning a `stravia://tool-executions/<id>` path; poll it via `StraviaRead` with optional `body.wait` (seconds). Cancelling stops only the local wait and may not stop upstream generation or quota use; retries can repeat generation.";

pub(crate) fn render_description(image: &[String], speech: &[String]) -> String {
    let mut sections = Vec::new();
    for (kind, models, description) in [
        ("image", image, IMAGE_DESCRIPTION),
        ("speech", speech, SPEECH_DESCRIPTION),
    ] {
        if !models.is_empty() {
            sections.push(format!("{description}\nAvailable {kind} Route IDs for required top-level \u{0060}model\u{0060}: {}.", serde_json::to_string(models).expect("string lists serialize")));
        }
    }
    sections.push("Set top-level type, model, and input. model is an exact, case-sensitive Route ID from the corresponding list, not a Provider Model. No other Route is selected if that Route fails.".to_owned());
    sections.push(SHARED_FOOTER.to_owned());
    sections.join("\n\n")
}

fn image_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string", "minLength": 1 },
            "aspect_ratio": { "type": "string", "enum": ["1:1", "2:3", "3:2", "3:4", "4:3", "9:16", "16:9"] },
            "resolution": { "type": "string", "enum": ["1K", "2K", "4K"] },
            "background": { "type": "string", "enum": ["auto", "opaque", "transparent"] },
            "reference_images": {
                "type": "array",
                "items": { "type": "string", "minLength": 1 }
            }
        },
        "required": ["prompt"],
        "additionalProperties": false
    })
}

fn speech_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {
                "type": "string",
                "minLength": 1,
                "maxLength": crate::audio_speech::MAX_SPEECH_INPUT_CHARS
            },
            "voice": { "type": "string", "minLength": 1 },
            "instructions": {
                "type": "string",
                "maxLength": crate::audio_speech::MAX_SPEECH_INSTRUCTIONS_CHARS
            },
            "speed": {
                "type": "number",
                "minimum": crate::audio_speech::MIN_SPEECH_SPEED,
                "maximum": crate::audio_speech::MAX_SPEECH_SPEED
            },
            "format": { "type": "string", "enum": ["mp3", "wav", "opus", "flac"] }
        },
        "required": ["text"],
        "additionalProperties": false
    })
}

pub(crate) fn input_schema_for(image: &[String], speech: &[String]) -> Value {
    let mut kinds = Vec::new();
    let mut models: Vec<&String> = Vec::new();
    let mut branches = Vec::new();
    for (kind, candidates, input) in [
        ("image", image, image_input_schema()),
        ("speech", speech, speech_input_schema()),
    ] {
        if !candidates.is_empty() {
            kinds.push(kind);
            models.extend(candidates);
            branches.push(json!({"properties": {
                "type": {"enum": [kind]},
                "model": {"enum": candidates},
                "input": input
            }}));
        }
    }
    let input = if branches.len() == 1 {
        branches[0]["properties"]["input"].take()
    } else {
        json!({"type":"object"})
    };
    let mut schema = json!({
        "type": "object",
        "properties": {
            "type": {"type": "string", "enum": kinds},
            "model": {"type": "string", "enum": models},
            "input": input
        },
        "required": ["type", "model", "input"],
        "additionalProperties": false
    });
    if branches.len() > 1 {
        schema["oneOf"] = json!(branches);
    }
    schema
}

pub(crate) fn input_schema() -> Value {
    input_schema_for(&[], &[])
}

/// 首次曝光与 Target 裁剪共用同一份描述和约束。
pub(crate) fn apply_scope(
    spec: &mut ToolSpec,
    image: &[String],
    speech: &[String],
    activity_title: bool,
) {
    spec.description = Some(render_description(image, speech));
    let schema = input_schema_for(image, speech);
    spec.parameters = if activity_title {
        crate::hook::activity::inject_activity_title_parameter(schema, spec.strict.unwrap_or(false))
    } else {
        schema
    };
}

#[derive(Clone)]
pub(crate) struct GenerateTool {
    gateway: Gateway,
}

impl GenerateTool {
    pub(crate) fn new(gateway: &Gateway) -> Self {
        Self {
            gateway: gateway.clone(),
        }
    }

    async fn available_models(
        &self,
        principal: &Principal,
        requested: GenerateExposureScope,
    ) -> Result<config::AvailableGenerationModels, GenerationError> {
        self.gateway
            .authorize_capability(principal, crate::policy::PolicyCapability::MediaGeneration)
            .await
            .map_err(|_| {
                GenerationError::new("authorization_failed", "Principal authorization failed")
            })?;
        let mut cfg = self
            .gateway
            .effective_project_config()
            .resolve_media_generation_for_principal(principal)
            .await?;
        cfg.image.enabled &= requested.image;
        cfg.speech.enabled &= requested.speech;
        config::available_models(&self.gateway, principal, &cfg).await
    }

    async fn resolve_project_id(&self, context: &ToolContext, principal: &Principal) -> String {
        let trimmed = context.project_id.trim();
        if !trimmed.is_empty() && trimmed != crate::db::models::DEFAULT_PROJECT_ID {
            return trimmed.to_owned();
        }
        self.gateway
            .effective_project_config()
            .resolve_project_id_for_principal(principal)
            .await
    }

    async fn models_for_catalog(
        &self,
        context: &ToolContext,
    ) -> Result<config::AvailableGenerationModels, GenerationError> {
        let principal = &context.execution_principal();
        self.gateway
            .authorize_capability(principal, crate::policy::PolicyCapability::MediaGeneration)
            .await
            .map_err(|_| {
                GenerationError::new("authorization_failed", "Principal authorization failed")
            })?;
        let project_id = self.resolve_project_id(context, principal).await;
        let mut cfg = self
            .gateway
            .effective_project_config()
            .resolve_media_generation(&project_id)
            .await?;
        cfg.image.enabled &= context.generate_scope.image;
        cfg.speech.enabled &= context.generate_scope.speech;
        config::available_models(&self.gateway, principal, &cfg).await
    }

    async fn run(
        &self,
        request: execution::GenerateRequest,
        principal: Principal,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<Value, GenerationError> {
        self.gateway
            .authorize_capability(&principal, crate::policy::PolicyCapability::MediaGeneration)
            .await
            .map_err(|_| {
                GenerationError::new("authorization_failed", "Principal authorization failed")
            })?;
        execution::generate_parsed(&self.gateway, request, principal, cancellation, deadline).await
    }

    async fn run_result(
        &self,
        request: execution::GenerateRequest,
        context: ToolExecutionContext,
        deadline: Instant,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        // 生成 future 包含素材收存和路由状态；在公开执行包装边界固定其
        // 地址，避免 debug 构建逐层内联搬移大型 future 耗尽工作线程栈。
        let result =
            Box::pin(self.run(request, context.principal, context.cancellation, deadline)).await;
        Ok(match result {
            Ok(value) => PlatformToolOutput::ok(value),
            Err(error) => error_output(error),
        })
    }
}

fn error_value(error: GenerationError) -> Value {
    let mut value = json!({"error":{"code":error.code,"message":error.message}});
    if let Some(artifact) = error.artifact {
        value["artifact"] = artifact;
    }
    value
}

fn error_output(error: GenerationError) -> PlatformToolOutput {
    PlatformToolOutput::error(error_value(error))
}

#[async_trait]
impl PlatformTool for GenerateTool {
    fn id(&self) -> ToolId {
        ToolId::new(TOOL_ID)
    }
    fn external_name(&self) -> &str {
        TOOL_NAME
    }
    fn preserve_external_name(&self) -> bool {
        true
    }
    fn description(&self) -> Option<&str> {
        Some(IMAGE_DESCRIPTION)
    }
    fn activity_label(&self) -> &str {
        "Generating media"
    }
    fn activity_title_fallback(&self, arguments: &Value) -> Option<String> {
        let is_speech = arguments
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("speech"));
        let candidate = arguments
            .pointer("/input/prompt")
            .or_else(|| arguments.pointer("/input/text"))
            .or_else(|| arguments.get("prompt"))
            .or_else(|| arguments.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        match (is_speech, candidate) {
            (true, Some(text)) => Some(format!("Generating speech: {text}")),
            (true, None) => Some("Generating speech".to_owned()),
            (false, Some(prompt)) => Some(format!("Generating image: {prompt}")),
            (false, None) => None,
        }
    }
    fn activity_metadata(
        &self,
        _arguments: &Value,
    ) -> stravia_runtime_contract::hook::PlatformToolActivityMetadata {
        stravia_runtime_contract::hook::PlatformToolActivityMetadata {
            kind: stravia_runtime_contract::protocol::ir::PlatformToolActivityKind::MediaGeneration,
            query: None,
            url: None,
        }
    }
    fn activity_result(
        &self,
        arguments: &Value,
        result: &stravia_runtime_contract::hook::PlatformToolResult,
    ) -> Option<stravia_runtime_contract::protocol::ir::PlatformToolActivityResult> {
        use stravia_runtime_contract::protocol::ir::PlatformToolActivityResult;

        if result.is_error {
            let code = result
                .content
                .pointer("/error/code")
                .and_then(Value::as_str)
                .and_then(|value| crate::hook::activity::sanitize_progress_text(value, 64))
                .unwrap_or_else(|| "generation_failed".to_owned());
            return Some(PlatformToolActivityResult::Summary { summary: code });
        }
        let is_speech = arguments
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("speech"));
        if is_speech {
            let duration = result
                .content
                .get("duration_seconds")
                .and_then(Value::as_f64)
                .map(|seconds| format!("audio ({seconds:.1}s)"))
                .unwrap_or_else(|| "audio".to_owned());
            Some(PlatformToolActivityResult::Summary { summary: duration })
        } else {
            let count = result
                .content
                .get("images")
                .and_then(Value::as_array)
                .map(Vec::len)
                .or_else(|| {
                    result
                        .content
                        .get("artifacts")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                })
                .unwrap_or(1);
            let label = if count == 1 {
                "1 image".to_owned()
            } else {
                format!("{count} images")
            };
            Some(PlatformToolActivityResult::Summary { summary: label })
        }
    }
    fn execution_limit(&self) -> Option<Duration> {
        Some(LIMIT)
    }
    fn execution_policy(&self, arguments: &Value) -> PlatformExecutionPolicy {
        if execution::validate_input(arguments).is_err() {
            PlatformExecutionPolicy::Synchronous
        } else {
            PlatformExecutionPolicy::Bounded
        }
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Value {
        input_schema()
    }
    // Optional preferences must remain omittable; strict Responses schemas
    // require every property, which would change the public generate contract.
    fn strict_schema(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        arguments: Value,
        context: ToolExecutionContext,
    ) -> Result<PlatformToolOutput, PlatformToolError> {
        let request = match execution::parse_input(&arguments) {
            Ok(request) => request,
            Err(error) => return Ok(error_output(error)),
        };
        let allowed = match &request {
            execution::GenerateRequest::Image(..) => context.generate_scope.image,
            execution::GenerateRequest::Speech(..) => context.generate_scope.speech,
        };
        if !allowed {
            return Ok(error_output(GenerationError::new(
                "media_generation_unavailable",
                "The requested generation type is unavailable in this run",
            )));
        }
        let deadline =
            crate::tool_execution::current_deadline().unwrap_or_else(|| Instant::now() + LIMIT);
        self.run_result(request, context, deadline).await
    }
}

#[async_trait]
impl PublicTool for GenerateTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }
    fn description(&self) -> Option<&str> {
        Some(IMAGE_DESCRIPTION)
    }
    async fn description_for(&self, context: &ToolContext) -> Option<String> {
        let models = self.models_for_catalog(context).await.ok()?;
        Some(render_description(&models.image, &models.speech))
    }
    fn input_schema(&self) -> Value {
        input_schema()
    }
    async fn input_schema_for(&self, context: &ToolContext) -> Value {
        let models = self.models_for_catalog(context).await.unwrap_or_default();
        input_schema_for(&models.image, &models.speech)
    }
    async fn resolve_metadata(
        &self,
        context: &ToolContext,
    ) -> Result<crate::public_tools::ResolvedTool, ToolError> {
        let models = self
            .models_for_catalog(context)
            .await
            .map_err(|error| ToolError::new(error.code, error.message))?;
        Ok(crate::public_tools::ResolvedTool {
            exposed_name: TOOL_NAME.to_owned(),
            description: Some(render_description(&models.image, &models.speech)),
            input_schema: input_schema_for(&models.image, &models.speech),
            output_schema: None,
        })
    }
    fn deadline(&self) -> Duration {
        LIMIT
    }
    fn await_cancellation_cleanup(&self) -> bool {
        true
    }
    async fn platform_capability_available(&self) -> bool {
        config::load(&self.gateway)
            .await
            .map(|cfg| cfg.any_enabled())
            .unwrap_or(false)
    }
    async fn platform_capability_available_for_project(&self, project_id: &str) -> bool {
        self.gateway
            .effective_project_config()
            .resolve_media_generation(project_id)
            .await
            .map(|cfg| cfg.any_enabled())
            .unwrap_or(false)
    }
    async fn available(&self, context: &ToolContext) -> Result<bool, ToolError> {
        match self.models_for_catalog(context).await {
            Ok(models) => Ok(!models.is_empty()),
            Err(error) if error.code == "authorization_failed" => Ok(false),
            Err(error) => Err(ToolError::new(error.code, error.message)),
        }
    }
    async fn call(&self, arguments: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        crate::public_tools::bridge::call_platform_tool(
            &self.gateway,
            self,
            arguments,
            context,
            LIMIT,
            "generation_failed",
        )
        .await
    }
}

pub(crate) fn hook(tool: GenerateTool) -> Arc<dyn Hook> {
    Arc::new(GenerateHook(tool))
}

struct GenerateHook(GenerateTool);
impl Hook for GenerateHook {
    fn descriptor(&self) -> HookDescriptor {
        HookDescriptor {
            id: HookId::new(TOOL_ID),
            event_kinds: vec![EventKind::Request],
            requires_full_context: false,
            max_buffered_bytes: 0,
            max_delayed_events: 0,
        }
    }
    fn create_session(&self, context: &SessionContext) -> Box<dyn HookSession> {
        Box::new(GenerateSession {
            tool: self.0.clone(),
            principal: context.principal.clone(),
            resolved: context.tools_fixed,
            forced_generate: false,
        })
    }
}
struct GenerateSession {
    tool: GenerateTool,
    principal: Principal,
    resolved: bool,
    forced_generate: bool,
}
#[async_trait]
impl HookSession for GenerateSession {
    async fn handle(&mut self, event: HookEvent<'_>) -> Result<ActionBatch, String> {
        let HookEvent::Request {
            session, current, ..
        } = event
        else {
            return Ok(ActionBatch::default());
        };
        if self.resolved {
            // The explicit selection is fulfilled by the hidden tool round.
            // Do not force another generation when the model receives its result.
            if std::mem::take(&mut self.forced_generate) {
                return Ok(ActionBatch::one(HookAction::PatchRequest(Box::new(
                    RequestPatch::SetToolChoice(Some(ToolChoice::Auto)),
                ))));
            }
            return Ok(ActionBatch::default());
        }
        self.resolved = true;
        let explicit = current
            .tools
            .iter()
            .flatten()
            .any(|tool| tool.name == TOOL_NAME);
        self.forced_generate = explicit
            && matches!(&current.tool_choice, Some(ToolChoice::Named { name }) if name == TOOL_NAME);
        let requested = if explicit {
            GenerateExposureScope::FULL
        } else {
            match session.transparent_injections {
                Some(snapshot) => snapshot,
                None => Security::new(self.tool.gateway.storage.auth())
                    .authorize_transparent_injections(&self.principal)
                    .await
                    .map_err(|error| error.to_string())?
                    .into(),
            }
            .generate
        };
        if !requested.image && !requested.speech {
            return Ok(ActionBatch::default());
        }
        let models = self
            .tool
            .available_models(&self.principal, requested)
            .await
            .map_err(|error| error.message)?;
        if models.is_empty() {
            return Ok(if explicit {
                ActionBatch::one(HookAction::Reject(HookRejection {
                    status: 403,
                    code: "media_generation_disabled".into(),
                    message: "Media generation is disabled".into(),
                }))
            } else {
                ActionBatch::default()
            });
        }
        let mut actions = Vec::new();
        if explicit {
            let tools = current.tools.as_ref().map(|tools| {
                tools
                    .iter()
                    .filter(|tool| tool.name != TOOL_NAME)
                    .cloned()
                    .collect()
            });
            actions.push(HookAction::PatchRequest(Box::new(
                RequestPatch::ReplaceTools(tools),
            )));
        }
        actions.push(HookAction::ExposeGenerate {
            image: models.image,
            speech: models.speech,
        });
        Ok(ActionBatch { actions })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_schema_and_description_reflect_enabled_subtypes() {
        let image = vec!["public-image".to_owned()];
        let speech = vec!["public-speech".to_owned()];
        let image_only = input_schema_for(&image, &[]);
        assert_eq!(
            image_only["properties"]["model"]["enum"],
            json!(["public-image"])
        );
        assert_eq!(image_only["required"], json!(["type", "model", "input"]));
        assert_eq!(image_only["properties"]["type"]["enum"], json!(["image"]));
        assert!(image_only["properties"]["input"]["properties"]["prompt"].is_object());
        assert!(image_only["properties"]["input"]["properties"]["text"].is_null());
        let img_desc = render_description(&image, &[]);
        assert!(img_desc.contains("type: \"image\""));
        assert!(!img_desc.contains("type: \"speech\""));

        let speech_only = input_schema_for(&[], &speech);
        assert_eq!(speech_only["properties"]["type"]["enum"], json!(["speech"]));
        assert!(speech_only["properties"]["input"]["properties"]["text"].is_object());
        assert!(speech_only["properties"]["input"]["properties"]["prompt"].is_null());
        assert_eq!(
            speech_only["properties"]["input"]["properties"]["format"]["enum"],
            json!(["mp3", "wav", "opus", "flac"])
        );
        let speech_desc = render_description(&[], &speech);
        assert!(speech_desc.contains("type: \"speech\""));
        assert!(!speech_desc.contains("type: \"image\""));

        let both = input_schema_for(&image, &speech);
        assert_eq!(
            both["properties"]["type"]["enum"],
            json!(["image", "speech"])
        );
        assert_eq!(both["oneOf"].as_array().unwrap().len(), 2);
        let validator = jsonschema::validator_for(&both).unwrap();
        assert!(
            validator.is_valid(
                &json!({"type":"image","model":"public-image","input":{"prompt":"square"}})
            )
        );
        assert!(
            validator.is_valid(
                &json!({"type":"speech","model":"public-speech","input":{"text":"hello"}})
            )
        );
        assert!(!validator.is_valid(
            &json!({"type":"image","model":"public-speech","input":{"prompt":"square"}})
        ));
        assert!(
            !validator
                .is_valid(&json!({"type":"image","model":"public-image","input":{"text":"hello"}}))
        );
        let both_desc = render_description(&image, &speech);
        assert!(both_desc.contains("type: \"image\""));
        assert!(both_desc.contains("type: \"speech\""));
    }

    #[test]
    fn speech_input_validation_rejects_pcm_aac_and_unknown_fields() {
        assert!(
            execution::validate_input(&json!({
                "type": "speech",
                "model": "public-speech",
                "input": { "text": "Hello world", "format": "mp3", "speed": 1.25 }
            }))
            .is_ok()
        );

        let pcm_err = execution::validate_input(&json!({
            "type": "speech",
            "model": "public-speech",
            "input": { "text": "Hello world", "format": "pcm" }
        }))
        .unwrap_err();
        assert_eq!(pcm_err.code, "unsupported_parameter");

        let aac_err = execution::validate_input(&json!({
            "type": "speech",
            "model": "public-speech",
            "input": { "text": "Hello world", "format": "aac" }
        }))
        .unwrap_err();
        assert_eq!(aac_err.code, "unsupported_parameter");

        let unknown_err = execution::validate_input(&json!({
            "type": "speech",
            "model": "public-speech",
            "input": { "text": "Hello world", "model": "tts-1" }
        }))
        .unwrap_err();
        assert_eq!(unknown_err.code, "invalid_generation_input");

        let bad_type = execution::validate_input(&json!({
            "type": "video",
            "model": "public-video",
            "input": { "prompt": "cat" }
        }))
        .unwrap_err();
        assert_eq!(bad_type.code, "unsupported_generation_type");
    }
    #[test]
    fn generate_requires_a_nonempty_exact_model() {
        for media_type in ["image", "speech"] {
            let input = if media_type == "image" {
                json!({"prompt":"square"})
            } else {
                json!({"text":"hello"})
            };
            for model in [
                None,
                Some(Value::Null),
                Some(json!("")),
                Some(json!(" \t")),
                Some(json!(42)),
            ] {
                let mut request = json!({"type":media_type,"input":input});
                if let Some(model) = model {
                    request["model"] = model;
                }
                assert_eq!(
                    execution::validate_input(&request).unwrap_err().code,
                    "invalid_generation_input"
                );
            }
            assert!(
                execution::validate_input(
                    &json!({"type":media_type,"model":"Exact-Route-ID","input":input})
                )
                .is_ok()
            );
        }
    }
}
