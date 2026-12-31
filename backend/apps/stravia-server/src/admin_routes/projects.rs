use super::*;
use crate::operations::OperationRegistry;
use stravia_admin::GatewayAdminExt;
use stravia_admin::identity::{AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef};
use stravia_api_contract::{
    Action, CandidateSource, ErrorEnvelope, Guard, Idempotency, OffsetPage, OperationMeta,
    Permission,
};
use utoipa_axum::routes;
pub(super) mod schema;
use schema::*;

pub(super) fn operations() -> OperationRegistry {
    const PROJECT: &[CandidateSource] = &[CandidateSource {
        parameter: "project_id",
        operation_id: "project_list",
        pointer: "/data/items",
    }];
    const RULE: &[CandidateSource] = &[
        PROJECT[0],
        CandidateSource {
            parameter: "rule_id",
            operation_id: "project_redaction_list",
            pointer: "/data",
        },
    ];
    let mut registry = OperationRegistry::default()
        .routes(routes!(list_projects_handler, create_project_handler))
        .and_then(|r| {
            r.routes(routes!(
                get_project_handler,
                update_project_handler,
                delete_project_handler
            ))
        })
        .and_then(|r| r.routes(routes!(reset_project_spend_handler)))
        .and_then(|r| r.routes(routes!(project_models_handler)))
        .and_then(|r| r.routes(routes!(get_project_effective_config_handler)))
        .and_then(|r| r.routes(routes!(update_project_web_fetch_override_handler)))
        .and_then(|r| r.routes(routes!(update_project_web_search_override_handler)))
        .and_then(|r| {
            r.routes(routes!(
                update_project_media_understanding_image_override_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                update_project_media_understanding_audio_override_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                update_project_media_generation_image_override_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                update_project_media_generation_speech_override_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                update_project_reversible_redaction_override_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                list_project_custom_credential_rules_handler,
                create_project_custom_credential_rule_handler
            ))
        })
        .and_then(|r| {
            r.routes(routes!(
                update_project_custom_credential_rule_handler,
                delete_project_custom_credential_rule_handler
            ))
        })
        .and_then(|r| r.routes(routes!(test_project_credentials_handler)))
        .expect("invalid built-in project routes");
    registry.operations = vec![
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_list",
            command: &["project", "list"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: &[],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_create",
            command: &["project", "create"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: &[],
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_get",
            command: &["project", "get"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_update",
            command: &["project", "update"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_delete",
            command: &["project", "delete"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Delete,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_reset_spend",
            command: &["project", "reset-spend"],
            permissions: &[Permission {
                resource: "project",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_models",
            command: &["project", "models"],
            permissions: &[Permission {
                resource: "project_model",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_capabilities",
            command: &["project", "capabilities", "get"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_web_fetch",
            command: &["project", "capabilities", "set-web-fetch"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_web_search",
            command: &["project", "capabilities", "set-web-search"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_media_understanding_image",
            command: &["project", "capabilities", "set-media-understanding-image"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_media_understanding_audio",
            command: &["project", "capabilities", "set-media-understanding-audio"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_media_generation_image",
            command: &["project", "capabilities", "set-media-generation-image"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_media_generation_speech",
            command: &["project", "capabilities", "set-media-generation-speech"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_set_reversible_redaction",
            command: &["project", "capabilities", "set-reversible-redaction"],
            permissions: &[Permission {
                resource: "project_feature",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_redaction_list",
            command: &["project", "redaction", "list"],
            permissions: &[Permission {
                resource: "project_redaction",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_redaction_create",
            command: &["project", "redaction", "create"],
            permissions: &[Permission {
                resource: "project_redaction",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::None,
            dry_run: false,
            sources: PROJECT,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_redaction_update",
            command: &["project", "redaction", "update"],
            permissions: &[Permission {
                resource: "project_redaction",
                action: Action::Write,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: RULE,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_redaction_delete",
            command: &["project", "redaction", "delete"],
            permissions: &[Permission {
                resource: "project_redaction",
                action: Action::Delete,
            }],
            guard: Guard::Confirm,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: RULE,
        },
        OperationMeta {
            timeout_hint_secs: None,
            response_mode: None,
            operation_id: "project_redaction_test",
            command: &["project", "redaction", "test"],
            permissions: &[Permission {
                resource: "project_redaction",
                action: Action::Read,
            }],
            guard: Guard::Direct,
            secret_output: false,
            idempotency: Idempotency::Idempotent,
            dry_run: false,
            sources: PROJECT,
        },
    ];
    registry
}

// ── Projects ──

#[utoipa::path(get, path="/projects", operation_id="project_list", tag="project",
    responses((status=200, description="Project list and total count", body=ProjectsResult), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn list_projects_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
) -> impl IntoResponse {
    match gw.admin().list_projects().await {
        Ok(v) => {
            let admin = gw.admin();
            let custom = match admin.custom_currency().await {
                Ok(custom) => custom,
                Err(e) => return err(e),
            };
            let mut items = Vec::with_capacity(v.len());
            for project in &v {
                if !cli::allows_resource(
                    &principal,
                    authorizer.as_ref(),
                    AdminAction::Read,
                    &AdminResourceRef::project_scoped("project", Some(&project.id), &project.id),
                )
                .await
                {
                    continue;
                }
                match admin.project_json_with_currency(project, custom.as_ref()) {
                    Ok(value) => items.push(value),
                    Err(e) => return err(e),
                }
            }
            let page = OffsetPage {
                total: items.len() as u64,
                items,
            };
            Json(serde_json::json!({ "data": page })).into_response()
        }
        Err(e) => err(e),
    }
}

/// Read the client-facing directory in the addressed project's model scope.
#[utoipa::path(get,path="/projects/{project_id}/models",operation_id="project_models",tag="project",params(("project_id"=String,Path)),responses((status=200,description="Project models",body=ProjectModels),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn project_models_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().project_models(&id).await {
        Ok(models) => Json(serde_json::json!({ "data": models })).into_response(),
        Err(error) => err(error),
    }
}

#[utoipa::path(get, path="/projects/{project_id}", operation_id="project_get", tag="project",
    params(("project_id" = String, Path)),
    responses((status=200, description="Project details", body=ProjectResult), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn get_project_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_project(&id).await {
        Ok(v) => match gw.admin().project_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(post, path="/projects", operation_id="project_create",
    extensions(("x-stravia-domain-errors" = json!(["PROJECT_NAME_CONFLICT"]))),
    tag="project",
    request_body=NewProject,
    responses((status=200, description="Created project", body=ProjectResult), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn create_project_handler(
    State(gw): State<Gateway>,
    Json(input): Json<CreateProject>,
) -> impl IntoResponse {
    match gw.admin().create_project(input).await {
        Ok(v) => match gw.admin().project_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::ProjectCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(patch, path="/projects/{project_id}", operation_id="project_update",
    extensions(("x-stravia-domain-errors" = json!(["PROJECT_NAME_CONFLICT", "PROJECT_DEFAULT_PROTECTED_CONFLICT"]))),
    tag="project",
    params(("project_id" = String, Path)),
    request_body=ProjectPatch,
    responses((status=200, description="Updated project", body=ProjectResult), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn update_project_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProject>,
) -> impl IntoResponse {
    match gw.admin().update_project(&id, input).await {
        Ok(v) => match gw.admin().project_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::ProjectCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(delete, path="/projects/{project_id}", operation_id="project_delete",
    extensions(("x-stravia-domain-errors" = json!(["PROJECT_DEFAULT_PROTECTED_CONFLICT"]))),
    tag="project",
    params(("project_id" = String, Path)),
    responses((status=200, description="Project deleted", body=ProjectDeleted), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn delete_project_handler(
    State(gw): State<Gateway>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(authorizer): Extension<Arc<dyn AdminAuthorizer>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if !cli::allows_resource(
        &principal,
        authorizer.as_ref(),
        AdminAction::Delete,
        &AdminResourceRef::project_scoped("project", Some(&id), &id),
    )
    .await
    {
        return cli::failure(stravia_admin::identity::cli::CliError::Forbidden);
    }
    match gw.admin().delete_project(&id).await {
        Ok(()) => Json(ProjectDeleted { ok: true }).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(post, path="/projects/{project_id}/spend/reset", operation_id="project_reset_spend", tag="project",
    params(("project_id" = String, Path)),
    responses((status=200, description="Updated project spending counter", body=SpendResult), (status="default", description="Request failed", body=ErrorEnvelope)))]
pub(super) async fn reset_project_spend_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().reset_project_spend(&id).await {
        Ok(v) => match gw.admin().project_spend_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e.context(stravia_admin::ProjectCommitted)),
        },
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/projects/{project_id}/capabilities",operation_id="project_capabilities",tag="project",params(("project_id"=String,Path)),responses((status=200,description="Project capabilities",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn get_project_effective_config_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_project_effective_config(&id).await {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

// 项目覆写沿用项目管理鉴权和有效配置响应。
#[utoipa::path(put,path="/projects/{project_id}/features/web-fetch",operation_id="project_set_web_fetch",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<CapabilitySwitch>,responses((status=200,description="Project set web fetch",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_web_fetch_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::project_features::WebFetchConfig>,
    >,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_web_fetch_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/web-search",operation_id="project_set_web_search",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<SearchSettings>,responses((status=200,description="Project set web search",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_web_search_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<stravia_core::FeatureOverride<stravia_core::WebSearchOverride>>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_web_search_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/media-understanding/image",operation_id="project_set_media_understanding_image",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<ImageSettings>,responses((status=200,description="Project set media understanding image",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_media_understanding_image_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<stravia_core::FeatureOverride<stravia_core::ImageUnderstandingOverride>>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_media_understanding_image_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/media-understanding/audio",operation_id="project_set_media_understanding_audio",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<AudioSettings>,responses((status=200,description="Project set media understanding audio",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_media_understanding_audio_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<stravia_core::FeatureOverride<stravia_core::AudioUnderstandingOverride>>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_media_understanding_audio_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/media-generation/image",operation_id="project_set_media_generation_image",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<CapabilitySwitch>,responses((status=200,description="Project set media generation image",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_media_generation_image_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::media_generation::ImageGenerationConfig>,
    >,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_media_generation_image_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/media-generation/speech",operation_id="project_set_media_generation_speech",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<CapabilitySwitch>,responses((status=200,description="Project set media generation speech",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_media_generation_speech_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::media_generation::SpeechGenerationConfig>,
    >,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_media_generation_speech_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/features/reversible-redaction",operation_id="project_set_reversible_redaction",tag="project",params(("project_id"=String,Path)),request_body=CapabilityOverride<RedactionSettings>,responses((status=200,description="Project set reversible redaction",body=CapabilityResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_reversible_redaction_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::ReversibleRedactionProjectOverride>,
    >,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_reversible_redaction_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

#[utoipa::path(get,path="/projects/{project_id}/redaction/custom-rules",operation_id="project_redaction_list",tag="project",params(("project_id"=String,Path)),responses((status=200,description="Project redaction list",body=RulesResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn list_project_custom_credential_rules_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().project_credential_custom_rules(&id).await {
        Ok(result) => credential_protection::custom_rule_response(result),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/projects/{project_id}/redaction/custom-rules",operation_id="project_redaction_create",tag="project",params(("project_id"=String,Path)),request_body=RuleInput,responses((status=200,description="Project redaction create",body=RuleResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn create_project_custom_credential_rule_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<stravia_credential_protection::CustomRuleInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .create_project_credential_custom_rule(&id, input)
        .await
    {
        Ok(result) => credential_protection::custom_rule_response(result),
        Err(e) => err(e),
    }
}

#[utoipa::path(put,path="/projects/{project_id}/redaction/custom-rules/{rule_id}",operation_id="project_redaction_update",tag="project",params(("project_id"=String,Path),("rule_id"=String,Path)),request_body=RuleInput,responses((status=200,description="Project redaction update",body=RuleResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn update_project_custom_credential_rule_handler(
    State(gw): State<Gateway>,
    Path((id, rule_id)): Path<(String, String)>,
    Json(input): Json<stravia_credential_protection::CustomRuleInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_credential_custom_rule(&id, &rule_id, input)
        .await
    {
        Ok(result) => credential_protection::custom_rule_response(result),
        Err(e) => err(e),
    }
}

#[utoipa::path(delete,path="/projects/{project_id}/redaction/custom-rules/{rule_id}",operation_id="project_redaction_delete",tag="project",params(("project_id"=String,Path),("rule_id"=String,Path)),responses((status=200,description="Project redaction delete",body=ProjectDeleted),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn delete_project_custom_credential_rule_handler(
    State(gw): State<Gateway>,
    Path((id, rule_id)): Path<(String, String)>,
) -> impl IntoResponse {
    match gw
        .admin()
        .delete_project_credential_custom_rule(&id, &rule_id)
        .await
    {
        Ok(Ok(())) => Json(ProjectDeleted { ok: true }).into_response(),
        Ok(Err(error)) => credential_protection::custom_rule_error(error),
        Err(e) => err(e),
    }
}

#[utoipa::path(post,path="/projects/{project_id}/redaction/test",operation_id="project_redaction_test",tag="project",params(("project_id"=String,Path)),request_body=RuleTest,responses((status=200,description="Project redaction test",body=RuleTestResult),(status="default",description="Request failed",body=ErrorEnvelope)))]
pub(super) async fn test_project_credentials_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<credential_protection::CredentialTestInput>,
) -> impl IntoResponse {
    match gw
        .admin()
        .test_project_credential_protection(&id, input.text)
        .await
    {
        Ok(matches) => Json(serde_json::json!({ "data": { "matches": matches } })).into_response(),
        Err(e) => err(e),
    }
}
