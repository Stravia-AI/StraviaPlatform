use super::*;

// ── Projects ──

pub(super) async fn list_projects_handler(State(gw): State<Gateway>) -> impl IntoResponse {
    match gw.admin().list_projects().await {
        Ok(v) => {
            let admin = gw.admin();
            let custom = match admin.custom_currency().await {
                Ok(custom) => custom,
                Err(e) => return err(e),
            };
            let mut items = Vec::with_capacity(v.len());
            for project in &v {
                match admin.project_json_with_currency(project, custom.as_ref()) {
                    Ok(value) => items.push(value),
                    Err(e) => return err(e),
                }
            }
            Json(serde_json::json!({ "data": items })).into_response()
        }
        Err(e) => err(e),
    }
}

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

pub(super) async fn create_project_handler(
    State(gw): State<Gateway>,
    Json(input): Json<CreateProject>,
) -> impl IntoResponse {
    match gw.admin().create_project(input).await {
        Ok(v) => match gw.admin().project_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn update_project_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<UpdateProject>,
) -> impl IntoResponse {
    match gw.admin().update_project(&id, input).await {
        Ok(v) => match gw.admin().project_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn delete_project_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().delete_project(&id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn reset_project_spend_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().reset_project_spend(&id).await {
        Ok(v) => match gw.admin().project_spend_json(&v).await {
            Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
            Err(e) => err(e),
        },
        Err(e) => err(e),
    }
}

pub(super) async fn get_project_effective_config_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().get_project_effective_config(&id).await {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn update_project_web_search_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::WebSearchOverride>,
    >,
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

pub(super) async fn update_project_media_understanding_image_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::ImageUnderstandingOverride>,
    >,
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

pub(super) async fn update_project_media_understanding_audio_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<
        stravia_core::FeatureOverride<stravia_core::AudioUnderstandingOverride>,
    >,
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

pub(super) async fn update_project_history_recall_override_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
    Json(input): Json<stravia_core::FeatureOverride<stravia_core::HistoryRecallProjectOverride>>,
) -> impl IntoResponse {
    match gw
        .admin()
        .update_project_history_recall_override(&id, input)
        .await
    {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn get_history_recall_config_handler(
    State(gw): State<Gateway>,
) -> impl IntoResponse {
    match gw.admin().get_history_recall_config().await {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

pub(super) async fn update_history_recall_config_handler(
    State(gw): State<Gateway>,
    Json(input): Json<stravia_core::HistoryRecallConfig>,
) -> impl IntoResponse {
    match gw.admin().update_history_recall_config(input).await {
        Ok(value) => Json(serde_json::json!({ "data": value })).into_response(),
        Err(e) => err(e),
    }
}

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

pub(super) async fn list_project_custom_credential_rules_handler(
    State(gw): State<Gateway>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match gw.admin().project_credential_custom_rules(&id).await {
        Ok(result) => credential_protection::custom_rule_response(result),
        Err(e) => err(e),
    }
}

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

pub(super) async fn delete_project_custom_credential_rule_handler(
    State(gw): State<Gateway>,
    Path((id, rule_id)): Path<(String, String)>,
) -> impl IntoResponse {
    match gw
        .admin()
        .delete_project_credential_custom_rule(&id, &rule_id)
        .await
    {
        Ok(Ok(())) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(Err(error)) => credential_protection::custom_rule_error(error),
        Err(e) => err(e),
    }
}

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
