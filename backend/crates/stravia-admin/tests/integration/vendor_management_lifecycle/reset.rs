use super::*;
use stravia_admin::GatewayAdminExt;
use stravia_admin::provider_allowance::{
    ProviderAllowanceResetError, ProviderAllowanceResetOutcome, ProviderAllowanceResetRequest,
};

const REQUEST_ID: &str = "11111111-1111-4111-8111-111111111111";

fn request(retry: bool) -> ProviderAllowanceResetRequest {
    ProviderAllowanceResetRequest {
        grant_id: "grant-1".into(),
        request_id: REQUEST_ID.into(),
        retry,
    }
}

fn allowance(remaining: &str, resets: Option<u32>) -> UpstreamReply {
    let resets = resets.map(|remaining| {
        serde_json::json!({
            "remaining": remaining,
            "grants": [{"id": "grant-1", "label": "Free reset", "remaining": remaining,
                "expires_at_unix_ms": null, "usable": remaining > 0,
                "unavailable_reason": if remaining > 0 { None } else { Some("exhausted") }}]
        })
    });
    UpstreamReply::json(serde_json::json!({"remaining": remaining, "resets": resets}))
}

fn reset_reply(outcome: &str) -> UpstreamReply {
    UpstreamReply::json(serde_json::json!({"reset_result": {
        "request_id": REQUEST_ID, "outcome": outcome
    }}))
}

async fn setup() -> anyhow::Result<(tempfile::TempDir, Gateway, TestUpstream, String)> {
    let directory = tempfile::tempdir()?;
    let gateway = new_gateway(directory.path().to_owned()).await?;
    install(&gateway, "management-v2.wasm", false).await?;
    let mut upstream = TestUpstream::start().await;
    let provider = create_oauth_provider(
        &gateway,
        &mut upstream,
        MANAGEMENT_VENDOR,
        "Reset fixture",
        "reset-fixture-token",
    )
    .await?;
    Ok((directory, gateway, upstream, provider.id))
}

fn spawn_reset(
    gateway: &Gateway,
    provider_id: &str,
    retry: bool,
) -> tokio::task::JoinHandle<
    anyhow::Result<stravia_admin::provider_allowance::ProviderAllowanceResetResult>,
> {
    let gateway = gateway.clone();
    let provider_id = provider_id.to_owned();
    tokio::spawn(async move {
        gateway
            .admin()
            .reset_provider_allowance(&provider_id, request(retry))
            .await
    })
}

async fn respond_read(upstream: &mut TestUpstream, reply: UpstreamReply) {
    let read = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next())
        .await
        .unwrap();
    assert_eq!(read.uri.path(), "/allowance");
    read.reply(reply);
}

async fn respond_reset(upstream: &mut TestUpstream, reply: UpstreamReply) {
    let reset = tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next())
        .await
        .unwrap();
    assert_eq!(reset.uri.path(), "/reset");
    let body: serde_json::Value = serde_json::from_slice(&reset.body).unwrap();
    assert_eq!(body["grant_id"], "grant-1");
    assert_eq!(body["request_id"], REQUEST_ID);
    reset.reply(reply);
}

#[tokio::test]
async fn reset_rejects_provider_without_advertised_capability() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", None)).await;
    assert!(reset.await?.is_err());
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn reset_reports_business_failure_and_invalidates_cached_allowance() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("0", Some(1))).await?;
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    respond_reset(&mut upstream, reset_reply("cooldown")).await;
    assert_eq!(
        reset.await??.outcome,
        ProviderAllowanceResetOutcome::Cooldown
    );
    // 重置后缓存被立即失效，纯读 GET 不发起上游请求并返回 None。
    assert!(gateway.admin().get_provider_allowance(&id).await?.is_none());
    upstream.assert_no_request();
    let snapshot = refresh_allowance(&gateway, &mut upstream, &id, allowance("0", Some(1))).await?;
    assert_eq!(snapshot.resets.unwrap().remaining, 1);
    Ok(())
}

#[tokio::test]
async fn successful_reset_keeps_suspension_until_fresh_recovery_evidence() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    let snapshot = set_guards(
        &gateway,
        &mut upstream,
        &id,
        &["requests"],
        allowance("0", Some(1)),
    )
    .await?;
    assert!(snapshot.suspension.is_some());
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    respond_reset(&mut upstream, reset_reply("reset")).await;
    assert_eq!(reset.await??.outcome, ProviderAllowanceResetOutcome::Reset);
    assert!(
        gateway
            .admin()
            .get_provider_allowance_suspension(&id)
            .await?
            .is_some()
    );
    let snapshot =
        refresh_allowance(&gateway, &mut upstream, &id, allowance("12", Some(0))).await?;
    assert!(snapshot.suspension.is_none());
    assert!(
        gateway
            .admin()
            .get_provider_allowance_suspension(&id)
            .await?
            .is_none()
    );
    Ok(())
}

pub(super) async fn suspend_model(gateway: &Gateway, id: &str) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    gateway
        .storage()
        .providers()
        .record_model_allowance_suspension(
            id,
            MODEL_ID,
            now.timestamp_micros(),
            now.timestamp_millis() + 3_600_000,
        )
        .await
}

pub(super) async fn model_suspended(gateway: &Gateway, id: &str) -> anyhow::Result<bool> {
    Ok(gateway
        .storage()
        .providers()
        .model_allowance_suspensions()
        .await?
        .get(id)
        .is_some_and(|models| models.contains_key(MODEL_ID)))
}

#[tokio::test]
async fn reset_preflight_alone_preserves_model_recovery_baseline() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    suspend_model(&gateway, &id).await?;
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    let concurrent = spawn_reset(&gateway, &id, false);
    respond_reset(&mut upstream, reset_reply("reset")).await;
    assert_eq!(reset.await??.outcome, ProviderAllowanceResetOutcome::Reset);
    assert_eq!(
        concurrent.await??.outcome,
        ProviderAllowanceResetOutcome::Reset
    );
    upstream.assert_no_request();
    assert!(model_suspended(&gateway, &id).await?);
    for remaining in ["100", "100", "99"] {
        let reply = UpstreamReply::json(serde_json::json!({
            "remaining": remaining, "resets_at": 1798703369000_i64
        }));
        refresh_allowance(&gateway, &mut upstream, &id, reply).await?;
        assert!(!model_suspended(&gateway, &id).await?);
    }
    Ok(())
}

async fn restart_with_read(
    directory: &Path,
    upstream: &mut TestUpstream,
    id: &str,
    remaining: &str,
    manual_refresh: bool,
) -> anyhow::Result<Gateway> {
    let path = directory.to_owned();
    let provider = id.to_owned();
    let startup = tokio::spawn(async move {
        let gateway = new_gateway(path).await?;
        // 只有供应商级守护暂停才会在启动时自动探测；纯模型暂停需要显式刷新。
        if manual_refresh {
            gateway
                .admin()
                .refresh_provider_allowance(&provider)
                .await?;
        }
        Ok::<_, anyhow::Error>(gateway)
    });
    for _ in 0..2 {
        let request =
            tokio::time::timeout(std::time::Duration::from_secs(10), upstream.next()).await?;
        match request.operation() {
            "model_discovery" => request.reply(UpstreamReply::models()),
            "allowance" => request.reply(allowance(remaining, None)),
            operation => panic!("unexpected startup operation: {operation}"),
        }
    }
    let gateway = startup.await??;
    let snapshot = gateway.admin().get_provider_allowance(id).await?.unwrap();
    assert_eq!(
        snapshot.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Fresh
    );
    Ok(gateway)
}

#[tokio::test]
async fn restart_recovers_only_old_model_rejections_on_real_increase() -> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    set_guards(
        &gateway,
        &mut upstream,
        &id,
        &["requests"],
        allowance("0", None),
    )
    .await?;
    suspend_model(&gateway, &id).await?;
    gateway.shutdown().await;
    drop(gateway);
    let gateway = restart_with_read(directory.path(), &mut upstream, &id, "0", false).await?;
    assert!(model_suspended(&gateway, &id).await?);
    let stale = refresh_allowance(
        &gateway,
        &mut upstream,
        &id,
        UpstreamReply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: b"unavailable".to_vec(),
        },
    )
    .await?;
    assert_eq!(
        stale.status,
        stravia_admin::provider_allowance::ProviderAllowanceStatus::Stale
    );
    assert!(model_suspended(&gateway, &id).await?);
    gateway.shutdown().await;
    drop(gateway);
    let gateway = restart_with_read(directory.path(), &mut upstream, &id, "50", false).await?;
    assert!(!model_suspended(&gateway, &id).await?);
    let gw = gateway.clone();
    let provider = id.clone();
    let pending =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&provider).await });
    let read = upstream.next().await;
    suspend_model(&gateway, &id).await?;
    read.reply(allowance("100", None));
    pending.await??;
    assert!(model_suspended(&gateway, &id).await?);
    Ok(())
}

async fn fixture_db(directory: &Path) -> anyhow::Result<sqlx::SqliteConnection<'static>> {
    Ok(sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(DataPaths::new(directory).database()),
    )
    .await?)
}

#[tokio::test]
async fn allowance_preflight_write_failure_keeps_reset_idempotent_and_recoverable()
-> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    suspend_model(&gateway, &id).await?;
    let mut db = fixture_db(directory.path()).await?;
    sqlx::query(
        "CREATE TRIGGER fail_preflight BEFORE INSERT ON provider_allowance_samples
                 BEGIN SELECT RAISE(ABORT, 'sample unavailable'); END",
    )
    .execute(&mut db)
    .await?;
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    respond_reset(&mut upstream, reset_reply("reset")).await;
    assert_eq!(reset.await??.outcome, ProviderAllowanceResetOutcome::Reset);
    assert_eq!(
        spawn_reset(&gateway, &id, true).await??.outcome,
        ProviderAllowanceResetOutcome::Reset
    );
    upstream.assert_no_request();
    assert_eq!(allowance_sample_count(directory.path(), &id).await?, 0);
    sqlx::query("DROP TRIGGER fail_preflight")
        .execute(&mut db)
        .await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("100", Some(0))).await?;
    assert!(!model_suspended(&gateway, &id).await?);
    Ok(())
}

#[tokio::test]
async fn allowance_preflight_rechecks_connection_before_consuming_reset() -> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    let mut db = fixture_db(directory.path()).await?;
    // 在预读样本提交与返回之间切换连接，即使版本号相同也必须停止。
    sqlx::query(
        "CREATE TRIGGER switch_connection AFTER INSERT ON provider_allowance_samples
                 BEGIN UPDATE provider_oauth_credentials SET connection_id = 'replacement'
                 WHERE provider_id = NEW.provider_id; END",
    )
    .execute(&mut db)
    .await?;
    let reset = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    assert_eq!(
        reset.await??.outcome,
        ProviderAllowanceResetOutcome::Unavailable
    );
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn allowance_reset_rechecks_disabled_and_invalid_before_submission() -> anyhow::Result<()> {
    for change in ["is_enabled = FALSE", "credential_status = 'invalid'"] {
        let (directory, gateway, mut upstream, id) = setup().await?;
        let mut db = fixture_db(directory.path()).await?;
        let trigger = format!(
            "CREATE TRIGGER invalidate_provider AFTER INSERT ON provider_allowance_samples
            BEGIN UPDATE providers SET {change} WHERE id = NEW.provider_id; END"
        );
        sqlx::query(sqlx::AssertSqlSafe(trigger))
            .execute(&mut db)
            .await?;
        let reset = spawn_reset(&gateway, &id, false);
        respond_read(&mut upstream, allowance("0", Some(1))).await;
        assert_eq!(
            reset.await??.outcome,
            ProviderAllowanceResetOutcome::Unavailable
        );
        upstream.assert_no_request();
    }
    Ok(())
}

#[tokio::test]
async fn allowance_failed_delete_does_not_reuse_an_unchanged_weekly_window() -> anyhow::Result<()> {
    // 用管理插件的两个独立额度项模拟 Codex 短窗口和周窗口。
    let windows = |short: &str| {
        UpstreamReply::json(serde_json::json!({
            "remaining": short, "second_remaining": "60"
        }))
    };
    let (directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    suspend_model(&gateway, &id).await?;
    refresh_allowance(&gateway, &mut upstream, &id, windows("0")).await?;
    let mut db = fixture_db(directory.path()).await?;
    sqlx::query(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON provider_model_allowance_suspensions
        BEGIN SELECT RAISE(ABORT, 'delete unavailable'); END",
    )
    .execute(&mut db)
    .await?;
    let restored = refresh_allowance(&gateway, &mut upstream, &id, windows("100")).await?;
    assert_eq!(restored.allowances.len(), 2);
    assert_eq!(allowance_sample_count(directory.path(), &id).await?, 4);
    assert!(model_suspended(&gateway, &id).await?);
    sqlx::query("DROP TRIGGER fail_delete")
        .execute(&mut db)
        .await?;
    refresh_allowance(&gateway, &mut upstream, &id, windows("0")).await?;
    assert!(model_suspended(&gateway, &id).await?);
    refresh_allowance(&gateway, &mut upstream, &id, windows("100")).await?;
    assert!(!model_suspended(&gateway, &id).await?);
    Ok(())
}

#[tokio::test]
async fn allowance_failed_sample_insert_prevents_clear_even_on_increase() -> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    suspend_model(&gateway, &id).await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("0", None)).await?;
    let mut db = fixture_db(directory.path()).await?;
    sqlx::query(
        "CREATE TRIGGER fail_sample BEFORE INSERT ON provider_allowance_samples
        BEGIN SELECT RAISE(ABORT, 'sample unavailable'); END",
    )
    .execute(&mut db)
    .await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("100", None)).await?;
    assert!(model_suspended(&gateway, &id).await?);
    sqlx::query("DROP TRIGGER fail_sample")
        .execute(&mut db)
        .await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("100", None)).await?;
    assert!(model_suspended(&gateway, &id).await?);
    Ok(())
}

#[tokio::test]
async fn allowance_failed_read_or_delete_keeps_newer_rejections_after_restart() -> anyhow::Result<()>
{
    for fail_read in [true, false] {
        let (directory, gateway, mut upstream, id) = setup().await?;
        sync_models(&gateway, &mut upstream, &id).await?;
        let mut db = fixture_db(directory.path()).await?;
        sqlx::query("INSERT INTO provider_models (provider_id, model_id, source_kind, presence, metadata_json)
                     VALUES (?, 'concurrent', 'manual', 'present', '{}')").bind(&id).execute(&mut db).await?;
        suspend_model(&gateway, &id).await?;
        if fail_read {
            let reset = spawn_reset(&gateway, &id, false);
            respond_read(&mut upstream, allowance("0", Some(1))).await;
            respond_reset(&mut upstream, reset_reply("reset")).await;
            reset.await??;
            // SQLite 动态类型允许在隔离夹具中制造一次真实的样本解码失败。
            sqlx::query("UPDATE provider_allowance_samples SET used_value = 'unreadable'")
                .execute(&mut db)
                .await?;
        } else {
            refresh_allowance(&gateway, &mut upstream, &id, allowance("0", None)).await?;
            sqlx::query(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON provider_model_allowance_suspensions
                         BEGIN SELECT RAISE(ABORT, 'delete unavailable'); END",
            )
            .execute(&mut db)
            .await?;
        }
        refresh_allowance(&gateway, &mut upstream, &id, allowance("100", None)).await?;
        assert!(model_suspended(&gateway, &id).await?);
        assert_eq!(allowance_sample_count(directory.path(), &id).await?, 2);
        if fail_read {
            sqlx::query("UPDATE provider_allowance_samples SET used_value = NULL")
                .execute(&mut db)
                .await?;
        } else {
            sqlx::query("DROP TRIGGER fail_delete")
                .execute(&mut db)
                .await?;
        }
        let now = chrono::Utc::now();
        gateway
            .storage()
            .providers()
            .record_model_allowance_suspension(
                &id,
                "concurrent",
                now.timestamp_micros(),
                now.timestamp_millis() + 3_600_000,
            )
            .await?;
        drop(db);
        gateway.shutdown().await;
        drop(gateway);
        let gateway = restart_with_read(directory.path(), &mut upstream, &id, "100", true).await?;
        let active = gateway
            .storage()
            .providers()
            .model_allowance_suspensions()
            .await?;
        assert!(active[&id].contains_key(MODEL_ID));
        assert!(active[&id].contains_key("concurrent"));
    }
    Ok(())
}

#[tokio::test]
async fn allowance_error_without_fetched_at_after_rename_uses_stable_baseline() -> anyhow::Result<()>
{
    let (_directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("0", None)).await?;
    suspend_model(&gateway, &id).await?;
    gateway
        .storage()
        .providers()
        .update(
            &id,
            UpdateProvider {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await?;
    let failed = refresh_allowance(
        &gateway,
        &mut upstream,
        &id,
        UpstreamReply {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: b"unavailable".to_vec(),
        },
    )
    .await?;
    assert!(failed.fetched_at.is_none());
    assert!(model_suspended(&gateway, &id).await?);
    refresh_allowance(&gateway, &mut upstream, &id, allowance("100", None)).await?;
    assert!(!model_suspended(&gateway, &id).await?);
    Ok(())
}

#[tokio::test]
async fn allowance_same_connection_workspace_switch_does_not_carry_stale_or_samples()
-> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    refresh_allowance(&gateway, &mut upstream, &id, allowance("0", None)).await?;
    suspend_model(&gateway, &id).await?;
    let gw = gateway.clone();
    let provider = id.clone();
    let pending =
        tokio::spawn(async move { gw.admin().refresh_provider_allowance(&provider).await });
    let read = upstream.next().await;
    let mut db = fixture_db(directory.path()).await?;
    sqlx::query("UPDATE provider_oauth_credentials SET meta = json_set(meta, '$.account_id', 'other-workspace'),
                 status_version = status_version + 1 WHERE provider_id = ?").bind(&id).execute(&mut db).await?;
    read.reply(UpstreamReply {
        status: StatusCode::SERVICE_UNAVAILABLE,
        body: b"unavailable".to_vec(),
    });
    assert!(pending.await??.is_none());
    assert!(gateway.admin().get_provider_allowance(&id).await?.is_none());
    refresh_allowance(&gateway, &mut upstream, &id, allowance("100", None)).await?;
    assert!(model_suspended(&gateway, &id).await?);
    Ok(())
}

#[tokio::test]
async fn reset_rejects_retry_without_pending_record() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    let retry = spawn_reset(&gateway, &id, true);
    assert!(retry.await?.is_err());
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn missing_reset_receipt_stays_unknown_when_retry_fails_final_check() -> anyhow::Result<()> {
    let (directory, gateway, mut upstream, id) = setup().await?;
    let first = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    respond_reset(&mut upstream, allowance("100", Some(0))).await;
    assert!(matches!(
        first
            .await?
            .unwrap_err()
            .downcast_ref::<ProviderAllowanceResetError>(),
        Some(ProviderAllowanceResetError::UnknownRequest)
    ));
    // 原提交没有回执；即便本次重试确定未提交，也不能清除先前的未知结果。
    let mut db = fixture_db(directory.path()).await?;
    let retry = spawn_reset(&gateway, &id, true);
    let read = upstream.next().await;
    sqlx::query("UPDATE providers SET credential_status = 'invalid' WHERE id = ?")
        .bind(&id)
        .execute(&mut db)
        .await?;
    read.reply(allowance("100", Some(0)));
    assert!(matches!(
        retry
            .await?
            .unwrap_err()
            .downcast_ref::<ProviderAllowanceResetError>(),
        Some(ProviderAllowanceResetError::UnknownRequest)
    ));
    upstream.assert_no_request();
    Ok(())
}

#[tokio::test]
async fn ambiguous_reset_reuses_request_id_after_grant_is_depleted() -> anyhow::Result<()> {
    let (_directory, gateway, mut upstream, id) = setup().await?;
    sync_models(&gateway, &mut upstream, &id).await?;
    suspend_model(&gateway, &id).await?;
    let first = spawn_reset(&gateway, &id, false);
    respond_read(&mut upstream, allowance("0", Some(1))).await;
    let mut failure = UpstreamReply::json(serde_json::json!({"error": "reply lost"}));
    failure.status = StatusCode::SERVICE_UNAVAILABLE;
    respond_reset(&mut upstream, failure).await;
    assert!(matches!(
        first
            .await?
            .unwrap_err()
            .downcast_ref::<ProviderAllowanceResetError>(),
        Some(ProviderAllowanceResetError::UnknownRequest)
    ));
    let retry = spawn_reset(&gateway, &id, true);
    respond_read(&mut upstream, allowance("12", Some(0))).await;
    respond_reset(&mut upstream, reset_reply("reset")).await;
    assert_eq!(retry.await??.outcome, ProviderAllowanceResetOutcome::Reset);
    let repeated = spawn_reset(&gateway, &id, true);
    assert_eq!(
        repeated.await??.outcome,
        ProviderAllowanceResetOutcome::Reset
    );
    upstream.assert_no_request();
    assert!(model_suspended(&gateway, &id).await?);
    refresh_allowance(&gateway, &mut upstream, &id, allowance("12", Some(0))).await?;
    assert!(!model_suspended(&gateway, &id).await?);
    Ok(())
}
