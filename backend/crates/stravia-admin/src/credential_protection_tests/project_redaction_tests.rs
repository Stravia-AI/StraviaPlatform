use crate::GatewayAdminExt;
use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;
use serde_json::json;
use stravia_credential_protection::policy::RuleScopeSource;
use stravia_credential_protection::{CustomRuleError, CustomRuleInput, SqlCustomRuleStore};
use stravia_runtime_contract::Principal;
use stravia_runtime_contract::model_turn::{CanonicalEvent, CanonicalEventStream};
use stravia_runtime_contract::protocol::ir::{AiRequest, AiStreamDelta};
use stravia_runtime_contract::redaction::RedactionError;

use stravia_core::config::GatewayConfig;
use stravia_core::db::models::{CreateApiKey, CreateProject, UpdateApiKey};
use stravia_core::gateway::Gateway;
use stravia_core::project_features::{FeatureOverride, ReversibleRedactionProjectOverride};

fn new_project(name: &str) -> CreateProject {
    CreateProject {
        name: name.into(),
        description: String::new(),
        icon: Default::default(),
        is_enabled: Some(true),
        rpm_limit: None,
        spend_limit: None,
        spend_reset_policy: None,
        allow_all_models: Some(true),
        model_ids: Vec::new(),
    }
}

fn new_api_key(name: &str, project_id: &str) -> CreateApiKey {
    CreateApiKey {
        name: name.into(),
        key: None,
        project_id: Some(project_id.to_owned()),
        expires_at: None,
        history_recall_enabled: false,
        transparent_injection_enabled: false,
        rpm_limit: None,
        spend_limit: None,
        spend_reset_policy: None,
    }
}

fn input(value: serde_json::Value) -> CustomRuleInput {
    serde_json::from_value(value).unwrap()
}

fn simple(name: &str, text: &str, enabled: bool) -> CustomRuleInput {
    input(json!({
        "name": name,
        "enabled": enabled,
        "spec": { "mode": "simple", "text": text }
    }))
}

async fn restore_text(
    gateway: &Gateway,
    mappings: stravia_credential_protection::store::MappingSnapshot,
    trace: stravia_runtime_contract::redaction::RedactionTrace,
    text: &str,
) -> String {
    let stream: CanonicalEventStream = Box::pin(futures::stream::iter([Ok(
        CanonicalEvent::Delta(AiStreamDelta::TextDelta(text.to_owned())),
    )]));
    let mut restored = gateway
        .redaction
        .restore_stream(stream, mappings, trace, None);
    let mut output = String::new();
    while let Some(event) = restored.next().await {
        if let CanonicalEvent::Delta(AiStreamDelta::TextDelta(content)) = event.unwrap() {
            output.push_str(&content);
        }
    }
    output
}

#[tokio::test]
async fn project_custom_rule_store_enforces_strict_project_and_global_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let pool = stravia_core::test_support::migrated_sqlite_file_pool(dir.path())
        .await
        .unwrap();
    let mut conn = pool.begin_write().await.unwrap();
    sqlx::query("INSERT INTO projects(id, name) VALUES ('proj-a', 'A'), ('proj-b', 'B')")
        .execute(&mut *conn)
        .await
        .unwrap();
    conn.commit().await.unwrap();

    let store = SqlCustomRuleStore::sqlite(pool.clone());
    let global_rule = store
        .create(simple("Global", "GLOBAL_SECRET_1", true))
        .await
        .unwrap();
    assert_eq!(global_rule.project_id, None);

    let proj_a_rule = store
        .create_for_project("proj-a", simple("ProjA", "PROJA_SECRET_1", true))
        .await
        .unwrap();
    assert_eq!(proj_a_rule.project_id.as_deref(), Some("proj-a"));

    let proj_b_rule = store
        .create_for_project("proj-b", simple("ProjB", "PROJB_SECRET_1", true))
        .await
        .unwrap();
    assert_eq!(proj_b_rule.project_id.as_deref(), Some("proj-b"));

    // Global list excludes project rules; project lists strictly scoped.
    assert_eq!(
        store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        vec![global_rule.id.clone()]
    );
    assert_eq!(
        store
            .list_for_project("proj-a")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        vec![proj_a_rule.id.clone()]
    );
    assert_eq!(
        store
            .list_for_project("proj-b")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        vec![proj_b_rule.id.clone()]
    );

    // Cross-project update/delete rejected with NotFound.
    assert!(matches!(
        store
            .update_for_project("proj-b", &proj_a_rule.id, simple("Hack", "X", true))
            .await,
        Err(CustomRuleError::NotFound)
    ));
    assert!(matches!(
        store.delete_for_project("proj-b", &proj_a_rule.id).await,
        Err(CustomRuleError::NotFound)
    ));
    // Project endpoints cannot edit/delete global rules.
    assert!(matches!(
        store
            .update_for_project("proj-a", &global_rule.id, simple("Hack", "X", true))
            .await,
        Err(CustomRuleError::NotFound)
    ));
    assert!(matches!(
        store.delete_for_project("proj-a", &global_rule.id).await,
        Err(CustomRuleError::NotFound)
    ));
    // Global endpoints cannot edit/delete project rules.
    assert!(matches!(
        store
            .update(&proj_a_rule.id, simple("Hack", "X", true))
            .await,
        Err(CustomRuleError::NotFound)
    ));
    assert!(matches!(
        store.delete(&proj_a_rule.id).await,
        Err(CustomRuleError::NotFound)
    ));

    pool.close().await;
}

#[tokio::test]
async fn global_off_project_on_and_global_on_project_off_with_placeholder_restoration() {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    let admin = gateway.admin();

    let proj_a = admin
        .create_project(new_project("Project A"))
        .await
        .unwrap();
    let proj_b = admin
        .create_project(new_project("Project B"))
        .await
        .unwrap();

    let key_a = admin
        .create_api_key(new_api_key("Key A", &proj_a.id))
        .await
        .unwrap();
    let key_b = admin
        .create_api_key(new_api_key("Key B", &proj_b.id))
        .await
        .unwrap();

    let _global_rule = admin
        .create_credential_custom_rule(simple("Global Secret", "SUPER_GLOBAL_TOKEN_123", true))
        .await
        .unwrap();

    // 1. Global OFF + Project A ON -> Project A redacts; Project B (inherit) stays OFF.
    admin
        .set_setting(stravia_credential_protection::SETTING_KEY, "false")
        .await
        .unwrap();
    admin
        .update_project_reversible_redaction_override(
            &proj_a.id,
            FeatureOverride::Override(ReversibleRedactionProjectOverride {
                enabled: true,
                disabled_builtin_rules: vec![],
                global_custom_rule_overrides: BTreeMap::new(),
            }),
        )
        .await
        .unwrap();

    let principal_a = Principal::new(&key_a.id);
    let principal_b = Principal::new(&key_b.id);

    let mut req_a = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some("token=SUPER_GLOBAL_TOKEN_123".into());
        r
    });
    let snap_a = gateway
        .redaction
        .protect(&principal_a, &mut req_a, None)
        .await
        .unwrap();
    let redacted_a = req_a.instructions.as_deref().unwrap().to_owned();
    assert!(!redacted_a.contains("SUPER_GLOBAL_TOKEN_123"));
    gateway
        .redaction
        .publish(&principal_a, &req_a.meta.redaction)
        .await
        .unwrap();
    let marker = snap_a
        .iter()
        .find(|m| m.secret == "SUPER_GLOBAL_TOKEN_123")
        .expect("mapping created for Project A")
        .reference
        .clone();
    assert!(redacted_a.contains(&marker));

    let mut req_b = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some("token=SUPER_GLOBAL_TOKEN_123".into());
        r
    });
    gateway
        .redaction
        .protect(&principal_b, &mut req_b, None)
        .await
        .unwrap();
    assert_eq!(
        req_b.instructions.as_deref().unwrap(),
        "token=SUPER_GLOBAL_TOKEN_123",
        "Project B inherits global OFF"
    );

    // 2. Global ON + Project A OFF -> no new mappings created, existing unexpired placeholder still restores!
    admin
        .set_setting(stravia_credential_protection::SETTING_KEY, "true")
        .await
        .unwrap();
    admin
        .update_project_reversible_redaction_override(
            &proj_a.id,
            FeatureOverride::Override(ReversibleRedactionProjectOverride {
                enabled: false,
                disabled_builtin_rules: vec![],
                global_custom_rule_overrides: BTreeMap::new(),
            }),
        )
        .await
        .unwrap();
    let _global_rule_2 = admin
        .create_credential_custom_rule(simple("Global Secret 2", "BRAND_NEW_SECRET_456", true))
        .await
        .unwrap();

    let mut req_a_off = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some(format!("new=BRAND_NEW_SECRET_456 old={marker}"));
        r
    });
    let snap_a_off = gateway
        .redaction
        .protect(&principal_a, &mut req_a_off, None)
        .await
        .unwrap();
    assert!(
        req_a_off
            .instructions
            .as_deref()
            .unwrap()
            .contains("BRAND_NEW_SECRET_456"),
        "Project A OFF must not create new redactions"
    );
    assert!(
        snap_a_off
            .iter()
            .all(|m| m.secret != "BRAND_NEW_SECRET_456"),
        "no new mapping persisted when Project A is OFF"
    );
    let restored = restore_text(
        &gateway,
        snap_a_off,
        req_a_off.meta.redaction.clone(),
        &format!("echo {marker}"),
    )
    .await;
    assert_eq!(
        restored, "echo SUPER_GLOBAL_TOKEN_123",
        "existing unexpired placeholder must still restore when Project A is OFF"
    );
}

#[tokio::test]
async fn api_key_rebind_stops_outbound_replacement_for_old_project_private_rule_but_restores_placeholder()
 {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    let admin = gateway.admin();
    admin
        .set_setting(stravia_credential_protection::SETTING_KEY, "true")
        .await
        .unwrap();

    let proj_a = admin
        .create_project(new_project("Project A"))
        .await
        .unwrap();
    let proj_b = admin
        .create_project(new_project("Project B"))
        .await
        .unwrap();

    let proj_a_rule = admin
        .create_project_credential_custom_rule(
            &proj_a.id,
            simple("ProjA Private", "PROJA_PRIVATE_SECRET_999", true),
        )
        .await
        .unwrap()
        .unwrap();

    let key = admin
        .create_api_key(new_api_key("Movable Key", &proj_a.id))
        .await
        .unwrap();
    let principal = Principal::new(&key.id);

    // Under Project A: private rule detects and creates mapping.
    let mut req1 = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some("secret=PROJA_PRIVATE_SECRET_999".into());
        r
    });
    let snap1 = gateway
        .redaction
        .protect(&principal, &mut req1, None)
        .await
        .unwrap();
    assert!(
        !req1
            .instructions
            .as_deref()
            .unwrap()
            .contains("PROJA_PRIVATE_SECRET_999")
    );
    gateway
        .redaction
        .publish(&principal, &req1.meta.redaction)
        .await
        .unwrap();
    let mapping = snap1
        .iter()
        .find(|m| m.secret == "PROJA_PRIVATE_SECRET_999")
        .expect("mapping created under Project A")
        .clone();
    assert!(
        gateway
            .redaction
            .rule_scope_for_principal(&principal)
            .await
            .unwrap()
            .allows(&mapping),
        "RuleScope allows mapping while key belongs to Project A"
    );
    assert!(
        !gateway
            .redaction
            .rule_scope_for_project(&proj_b.id)
            .await
            .unwrap()
            .allows(&mapping),
        "Project B RuleScope does not include Project A's private rule {}",
        proj_a_rule.id
    );

    // Rebind API key to Project B.
    admin
        .update_api_key(
            &key.id,
            UpdateApiKey {
                name: None,
                key: None,
                project_id: Some(proj_b.id.clone()),
                is_enabled: None,
                expires_at: None,
                history_recall_enabled: None,
                transparent_injection_enabled: None,
                rpm_limit: None,
                spend_limit: None,
                spend_reset_policy: None,
            },
        )
        .await
        .unwrap();

    assert!(
        !gateway
            .redaction
            .rule_scope_for_principal(&principal)
            .await
            .unwrap()
            .allows(&mapping),
        "RuleScope stops allowing old Project A private-rule mapping after rebind to Project B"
    );

    // New request under Project B: outbound replacement does NOT replace PROJA_PRIVATE_SECRET_999,
    // while returning the old placeholder STILL restores to PROJA_PRIVATE_SECRET_999.
    let mut req2 = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some(format!(
            "raw=PROJA_PRIVATE_SECRET_999 old={}",
            mapping.reference
        ));
        r
    });
    let snap2 = gateway
        .redaction
        .protect(&principal, &mut req2, None)
        .await
        .unwrap();
    assert!(
        req2.instructions
            .as_deref()
            .unwrap()
            .contains("raw=PROJA_PRIVATE_SECRET_999"),
        "rebound key must not outbound-replace secret attributed only to old project's private rule"
    );
    let restored = restore_text(
        &gateway,
        snap2,
        req2.meta.redaction.clone(),
        &format!("restored={}", mapping.reference),
    )
    .await;
    assert_eq!(restored, "restored=PROJA_PRIVATE_SECRET_999");
}

#[tokio::test]
async fn corrupt_project_feature_overrides_fails_closed() {
    stravia_core::test_support::enable_shared_test_cache();
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .build()
    .await
    .unwrap();
    let admin = gateway.admin();
    admin
        .set_setting(stravia_credential_protection::SETTING_KEY, "true")
        .await
        .unwrap();

    let proj = admin
        .create_project(new_project("Corrupt Proj"))
        .await
        .unwrap();
    let key = admin
        .create_api_key(new_api_key("Key", &proj.id))
        .await
        .unwrap();

    // Inject malformed reversible_redaction override into projects.feature_overrides_json.
    gateway
        .storage
        .projects()
        .unwrap()
        .update_feature_overrides(
            &proj.id,
            json!({ "reversible_redaction": { "mode": "bogus_mode" } }),
        )
        .await
        .unwrap();
    stravia_core::storage::bump_config_epoch(gateway.storage.settings())
        .await
        .unwrap();

    let mut req = Arc::new({
        let mut r = AiRequest::new("m", Vec::new());
        r.instructions = Some("hello".into());
        r
    });
    let result = gateway
        .redaction
        .protect(&Principal::new(&key.id), &mut req, None)
        .await;
    assert!(matches!(result, Err(RedactionError::Storage)));
}
