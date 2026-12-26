use super::*;
use stravia_worker::WorkerRuntimeView;

#[derive(Default)]
struct SwitchHooks {
    reconnect: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    fail_lease: bool,
    fail_extension: bool,
}

#[async_trait]
impl stravia_worker::WorkerAdmissionPolicy for SwitchHooks {
    async fn evaluate_connect(
        &self,
        request: &stravia_worker::WorkerAdmissionRequest,
    ) -> Result<(), stravia_worker::WorkerAdmissionRejection> {
        stravia_worker::CeSingleWorkerAdmissionPolicy
            .evaluate_connect(request)
            .await?;
        if request.runtime_id.as_str() == "reconnecting" {
            self.reconnect.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }

    async fn reserve(
        &self,
        _: &stravia_worker::WorkerAdmissionRequest,
    ) -> Result<Option<u64>, stravia_worker::WorkerAdmissionRejection> {
        Ok(self.fail_lease.then_some(1))
    }

    async fn disconnect(
        &self,
        _: &stravia_worker::WorkerAdmissionRequest,
        _: u64,
    ) -> anyhow::Result<()> {
        anyhow::bail!("private lease failure")
    }
}

#[async_trait]
impl stravia_worker::WorkerExtensionHandler for SwitchHooks {
    fn namespace(&self) -> &str {
        "ext.switch"
    }
    async fn handle_event(
        &self,
        _: &stravia_worker::WorkerExtensionContext,
        _: stravia_worker_contract::ExtEvent,
    ) -> anyhow::Result<()> {
        anyhow::bail!("unexpected event")
    }
    async fn handle_stream(
        &self,
        _: stravia_worker::WorkerExtensionStreamInfo,
        _: stravia_worker::WorkerStream,
    ) -> anyhow::Result<()> {
        anyhow::bail!("unexpected stream")
    }
    async fn on_worker_disconnected(
        &self,
        _: &str,
        _: Option<&RuntimeId>,
        _: Option<u64>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.fail_extension, "private extension failure");
        Ok(())
    }
}

#[tokio::test]
async fn remote_switch_serializes_reconnect_competing_targets_and_reverse_switch()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let hooks = Arc::new(SwitchHooks::default());
    let gw = Gateway::builder(GatewayConfig {
        data_dir: dir.path().into(),
        ..Default::default()
    })
    .storage(Arc::new(stravia_core::storage::MemoryStorage::new(
        vec![],
        vec![],
        vec![],
    )))
    .worker_admission_policy(hooks.clone())
    .build()
    .await?;
    let admin = gw.admin();
    let a = bound_worker(&gw, "A").await?;
    let b = bound_worker(&gw, "B").await?;
    let c = bound_worker(&gw, "C").await?;
    let (aid, bid, cid) = (&a.worker.id, &b.worker.id, &c.worker.id);
    admin.disable_worker(bid).await?;
    admin.disable_worker(cid).await?;
    let _first = connect_legacy_worker(&gw, a.clone(), "original", vec![]).await?;
    // 重连已读到旧 active，但尚未发布。内存后端没有数据库等待，原实现会直接完成切换。
    let reconnect = connect_legacy_worker(&gw, a.clone(), "reconnecting", vec![]);
    tokio::pin!(reconnect);
    tokio::select! {
        result = &mut reconnect => panic!("reconnect completed before admission gate: {}", result.is_ok()),
        () = hooks.reconnect.notified() => {}
    }
    let forward = admin.switch_remote_worker(aid, bid);
    tokio::pin!(forward);
    assert!(futures::poll!(&mut forward).is_pending());
    hooks.resume.notify_one();
    let (_replacement, switched, competing, reverse) = tokio::join!(
        reconnect,
        forward,
        admin.switch_remote_worker(aid, cid),
        admin.switch_remote_worker(bid, aid)
    );
    _replacement?;
    switched?;
    for result in [competing, reverse] {
        assert!(matches!(
            result.unwrap_err().downcast_ref::<WorkerAdminError>(),
            Some(WorkerAdminError::Conflict {
                code: "worker_switch_stale",
                ..
            })
        ));
    }
    assert_eq!(
        admin.get_worker(aid).await?.admin_state,
        WorkerAdminState::Disabled
    );
    assert_eq!(
        admin.get_worker(cid).await?.admin_state,
        WorkerAdminState::Disabled
    );
    assert!(
        gw.worker_control_plane()
            .list_runtime_states()
            .into_iter()
            .all(|s| !s.connection_state.is_online())
    );
    // 已经完成第一阶段认证的旧凭据仍须在 Hello 时重新读取持久化状态。
    assert!(
        connect_legacy_worker(&gw, a.clone(), "late", vec![])
            .await
            .is_err()
    );
    let _second = connect_legacy_worker(&gw, b.clone(), "winner", vec![]).await?;
    admin.switch_remote_worker(bid, aid).await?;
    let _back = connect_legacy_worker(&gw, a.clone(), "back", vec![]).await?;
    assert_eq!(
        gw.worker_control_plane()
            .list_runtime_states()
            .into_iter()
            .filter(|s| s.connection_state.is_online())
            .map(|s| s.worker_id)
            .collect::<Vec<_>>(),
        std::slice::from_ref(aid)
    );
    Ok(())
}

async fn cleanup_failure_fixture(
    dir: &std::path::Path,
    fail_lease: bool,
) -> anyhow::Result<(Gateway, axum::Router, String)> {
    let hooks = Arc::new(SwitchHooks {
        fail_lease,
        fail_extension: !fail_lease,
        ..Default::default()
    });
    let gateway = Gateway::builder(GatewayConfig {
        data_dir: dir.into(),
        ..Default::default()
    })
    .worker_admission_policy(hooks.clone())
    .worker_extension_handler(hooks)
    .build()
    .await?;
    router_fixture(gateway).await
}

#[tokio::test]
async fn http_delete_worker_cleanup_failure_keeps_record_and_reports_partial_disconnect()
-> anyhow::Result<()> {
    for fail_lease in [true, false] {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = cleanup_failure_fixture(dir.path(), fail_lease).await?;
        let worker = bound_worker(&gw, "source").await?;
        let path = format!("/api/v1/workers/{}", worker.worker.id);
        let _peer = connect_legacy_worker(&gw, worker, "source", vec![]).await?;
        let (status, error) = send_json(&app, &token, "DELETE", &path, None).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error["code"], "worker_delete_disconnect_failed");
        assert_eq!(error["commit_state"], "partial");
        assert_eq!(error["retryable"], false);
        assert!(!error.to_string().contains("private"));
        assert!(!error.to_string().contains("internal worker control plane"));
        let (status, detail) = send_json(&app, &token, "GET", &path, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["data"]["admin_state"], "active");
        assert_eq!(detail["data"]["connection_state"], "offline");
        assert_eq!(detail["data"]["credentials"][0]["status"], "active");
    }
    Ok(())
}

#[tokio::test]
async fn remote_switch_cleanup_failures_are_committed_and_not_retryable() -> anyhow::Result<()> {
    for fail_lease in [true, false] {
        let dir = tempfile::tempdir()?;
        let (gw, app, token) = cleanup_failure_fixture(dir.path(), fail_lease).await?;
        let a = bound_worker(&gw, "A").await?;
        let b = bound_worker(&gw, "B").await?;
        gw.admin().disable_worker(&b.worker.id).await?;
        let _peer = connect_legacy_worker(&gw, a.clone(), "source", vec![]).await?;
        let body =
            serde_json::json!({"current_worker_id": a.worker.id, "target_worker_id": b.worker.id});
        let (status, error) = send_json(
            &app,
            &token,
            "POST",
            "/api/v1/workers/actions/switch-remote",
            Some(body),
        )
        .await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error["code"], "OPERATION_COMMITTED");
        assert_eq!(error["commit_state"], "committed");
        assert_eq!(error["retryable"], false);
        assert!(!error.to_string().contains("private"));
        let source = gw.admin().get_worker(&a.worker.id).await?;
        assert_eq!(source.admin_state, WorkerAdminState::Disabled);
        assert_eq!(
            source.connection_state,
            WorkerRuntimeConnectionState::Offline
        );
        assert_eq!(
            gw.admin().get_worker(&b.worker.id).await?.admin_state,
            WorkerAdminState::Active
        );
    }
    Ok(())
}

#[tokio::test]
async fn remote_switch_cli_and_session_use_both_body_ids_without_collection_write()
-> anyhow::Result<()> {
    struct Pair(String, String);
    #[async_trait]
    impl AdminAuthorizer for Pair {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind != "worker"
                || (action == AdminAction::Write
                    && resource.id.is_some_and(|id| id == self.0 || id == self.1))
            {
                Ok(())
            } else {
                Err(AuthorizationDenied::forbidden(
                    "forbidden",
                    "Pair access only",
                ))
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gw, _, native) = http_fixture(dir.path(), None).await?;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
    let a = bound_worker(&gw, "A").await?;
    let b = bound_worker(&gw, "B").await?;
    let (aid, bid) = (&a.worker.id, &b.worker.id);
    let mut state =
        AdminHttpState::single_admin(AdminAuth::new(gw.storage.clone()), AdminMode::Desktop);
    state.authorizer = Arc::new(Pair(aid.clone(), bid.clone()));
    let app = create_router(
        gw.clone(),
        state,
        Arc::new(crate::CeCapabilityProvider),
        None,
        None,
        None,
    );
    let path = "/api/v1/workers/actions/switch-remote";
    let (status, catalog) = send_json(&app, &cli, "GET", "/api/v1/cli/v2/catalog", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["operation_id"] == "worker_switch_remote")
    );
    let _source = connect_legacy_worker(&gw, a.clone(), "A", vec![]).await?;
    let body = |source: &str, target: &str| {
        Some(serde_json::json!({"current_worker_id":source, "target_worker_id":target}))
    };
    for token in [&native, &cli] {
        for denied in [body(aid, "actions"), body("actions", bid)] {
            assert_eq!(
                send_json(&app, token, "POST", path, denied).await?.0,
                StatusCode::FORBIDDEN
            );
        }
    }
    for suffix in ["activate", "disable"] {
        let uri = format!("/api/v1/workers/actions/{suffix}");
        for token in [&native, &cli] {
            assert_eq!(
                send_json(&app, token, "POST", &uri, None).await?.0,
                StatusCode::FORBIDDEN
            );
        }
    }
    assert_eq!(
        send_json(&app, &cli, "POST", path, body(aid, bid)).await?.0,
        StatusCode::NO_CONTENT
    );
    let _target = connect_legacy_worker(&gw, b.clone(), "B", vec![]).await?;
    assert_eq!(
        send_json(&app, &native, "POST", path, body(bid, aid))
            .await?
            .0,
        StatusCode::NO_CONTENT
    );
    Ok(())
}

#[tokio::test]
async fn remote_switch_checks_both_workers_before_disabling_and_accepts_cli_oauth()
-> anyhow::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let (gw, app, native) = http_fixture(dir.path(), None).await?;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
    let create = |name: &str| CreateWorkerRequest {
        name: name.into(),
        ..Default::default()
    };
    let current = gw.admin().create_worker(create("current")).await?;
    let (_stream, _session) =
        enroll_and_connect(&gw, &current.enrollment_token.token, "rt-current").await?;
    let target = gw.admin().create_worker(create("target")).await?;
    let path = "/api/v1/workers/actions/switch-remote";
    let body = json!({"current_worker_id":current.worker.id, "target_worker_id":target.worker.id});
    let mut extra = body.clone();
    extra["force"] = json!(true);
    assert_eq!(
        send_json(&app, &native, "POST", path, Some(extra)).await?.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, error) = send_json(&app, &native, "POST", path, Some(body.clone())).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "worker_switch_not_ready");
    assert_eq!(error["commit_state"], "none");
    let source = gw.admin().get_worker(&current.worker.id).await?;
    assert_eq!(source.admin_state, WorkerAdminState::Active);
    assert_eq!(
        source.connection_state,
        WorkerRuntimeConnectionState::Online
    );
    gw.worker_auth()
        .enroll_worker(&target.enrollment_token.token, None)
        .await?;
    gw.admin().disable_worker(&target.worker.id).await?;
    let (status, response) = send_json(&app, &cli, "POST", path, Some(body.clone())).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    assert!(response.is_null());
    let source = gw.admin().get_worker(&current.worker.id).await?;
    assert_eq!(source.admin_state, WorkerAdminState::Disabled);
    assert_eq!(
        source.connection_state,
        WorkerRuntimeConnectionState::Offline
    );
    assert_eq!(
        gw.admin().get_worker(&target.worker.id).await?.admin_state,
        WorkerAdminState::Active
    );
    let (status, error) = send_json(&app, &cli, "POST", path, Some(body)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "worker_switch_stale");
    Ok(())
}

#[tokio::test]
async fn remote_switch_rejects_project_scope_and_partial_worker_permissions() {
    struct AllowOnly(&'static str);
    #[async_trait]
    impl AdminAuthorizer for AllowOnly {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "worker"
                && action == AdminAction::Write
                && resource.id == Some(self.0)
            {
                Ok(())
            } else {
                Err(AuthorizationDenied::forbidden(
                    "forbidden",
                    "Permission denied",
                ))
            }
        }
    }
    let mut user =
        AdminPrincipal::from_single_admin_session(stravia_admin::identity::AdminSession {
            session_id: "test".into(),
            username: None,
            role: "admin".into(),
        });
    let request = SwitchRemoteWorker {
        current_worker_id: "current".into(),
        target_worker_id: "target".into(),
    };
    for id in ["current", "target"] {
        let access: Access = (Extension(user.clone()), Extension(Arc::new(AllowOnly(id))));
        assert!(authorize_switch(&access, &request).await.is_err());
    }
    user.project_scopes = Some(vec!["default".into()]);
    let access: Access = (
        Extension(user),
        Extension(Arc::new(stravia_admin::identity::SingleAdminAuthorizer)),
    );
    assert!(authorize_switch(&access, &request).await.is_err());
}

#[tokio::test]
async fn worker_proxy_never_echoes_credentials_and_supports_preserve_replace_clear()
-> anyhow::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(dir.path(), None).await?;
    let proxy = |label: &str| json!({"mode":"explicit","url":format!("https://test:{label}@example.invalid/?private={label}")});
    let (status, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(json!({"name":"proxy","node_policy":{"proxy_override":proxy("fixture-a")}})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert!(!created.to_string().contains("fixture-a"));
    let id = created["data"]["worker"]["id"].as_str().unwrap();
    let path = format!("/api/v1/workers/{id}");
    for (method, suffix, body, expected) in [
        ("GET", "", None, "fixture-a"),
        (
            "PATCH",
            "",
            Some(json!({"node_policy":{"keep_warm":true}})),
            "fixture-a",
        ),
        (
            "PATCH",
            "",
            Some(json!({"node_policy":{"keep_warm":true,"proxy_override":proxy("fixture-b")}})),
            "fixture-b",
        ),
        ("POST", "/activate", None, "fixture-b"),
    ] {
        let (status, res) =
            send_json(&app, &token, method, &format!("{path}{suffix}"), body).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!res.to_string().contains("fixture-"));
        for policy in [
            &res["data"]["node_policy"],
            &res["data"]["entitlement_summary"]["node_policy"],
        ] {
            assert_eq!(policy["proxy_override"]["url"], "[REDACTED]");
        }
        let stored = gw.storage.workers().get_worker(id).await?.unwrap();
        assert!(
            matches!(stored.node_policy.proxy_override,Some(stravia_worker_contract::OutboundProxyPolicy::Explicit{url,..}) if url.expose_secret().contains(expected))
        );
    }
    for mode in ["none", "system", "explicit"] {
        let (status,_)=send_json(&app,&token,"PATCH",&path,Some(json!({"node_policy":{"proxy_override":{"mode":mode,"url":"ignored","extra":true}}}))).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, cleared) = send_json(
        &app,
        &token,
        "PATCH",
        &path,
        Some(json!({"clear_proxy_override":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        cleared["data"]["node_policy"]
            .get("proxy_override")
            .is_none()
    );
    assert_eq!(cleared["data"]["node_policy"]["keep_warm"], true);
    Ok(())
}

#[tokio::test]
async fn worker_delete_second_guard_failure_is_partial() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct LateGuard(AtomicBool);
    #[async_trait]
    impl WorkerDeleteGuard for LateGuard {
        async fn check_delete(&self, _: &str) -> anyhow::Result<Vec<ResourceBlocker>> {
            if self.0.swap(true, Ordering::SeqCst) {
                anyhow::bail!("private guard diagnostic");
            }
            Ok(vec![])
        }
    }
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(
        dir.path(),
        Some(Arc::new(LateGuard(AtomicBool::new(false)))),
    )
    .await?;
    let source = bound_worker(&gw, "source").await?;
    let path = format!("/api/v1/workers/{}", source.worker.id);
    let _peer = connect_legacy_worker(&gw, source, "source", vec![]).await?;
    let (status, error) = send_json(&app, &token, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error["commit_state"], "partial");
    assert_eq!(error["retryable"], false);
    assert!(!error.to_string().contains("private"));
    let (_, detail) = send_json(&app, &token, "GET", &path, None).await?;
    assert_eq!(detail["data"]["connection_state"], "offline");
    Ok(())
}

#[tokio::test]
async fn worker_storage_failure_preserves_cause_and_hides_diagnostics() -> anyhow::Result<()> {
    let error = anyhow::Error::new(stravia_worker::WorkerDispatchError::storage(
        std::io::Error::other("private storage diagnostic").into(),
    ));
    assert!(stravia_admin::is_storage_error(&error));
    let response = worker_err(error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await?;
    assert!(!String::from_utf8_lossy(&bytes).contains("private"));
    Ok(())
}

#[tokio::test]
async fn worker_actions_id_and_strict_requests_work_with_oauth() -> anyhow::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let (gw, app, native) = http_fixture(dir.path(), None).await?;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
    for token in [&native, &cli] {
        for method in ["GET", "PATCH", "DELETE"] {
            let (status, body) = send_json(
                &app,
                token,
                method,
                "/api/v1/workers/actions",
                (method == "PATCH").then(|| json!({"name":"changed"})),
            )
            .await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["code"], "worker_not_found");
        }
        for input in [
            json!({"name":"bad","extra":true}),
            json!({"name":"bad","node_policy":{"extra":true}}),
        ] {
            assert_eq!(
                send_json(&app, token, "POST", "/api/v1/workers", Some(input))
                    .await?
                    .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        let (status, list) = send_json(&app, token, "GET", "/api/v1/workers", None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["data"], json!({"items":[],"total":0}));
    }
    Ok(())
}

#[tokio::test]
async fn http_full_worker_lifecycle_and_ce_quota_conflict() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, token) = http_fixture(dir.path(), None).await?;

    // 1. Pre-register worker 1
    let (status, created1) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({
            "name": "worker-alpha",
            "notes": "primary gpu",
            "tags": ["gpu", "tts"]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let worker1_id = created1["data"]["worker"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let raw_token = created1["data"]["enrollment_token"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(raw_token.starts_with("swe_"));
    assert_eq!(created1["data"]["worker"]["admin_state"], "pending");

    // Enrollment token listing MUST NEVER leak plaintext token
    let (status, tokens_resp) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker1_id}/enrollment-tokens"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!tokens_resp.to_string().contains(&raw_token));
    assert_eq!(tokens_resp["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(tokens_resp["data"]["items"][0]["status"], "active");

    // 2. Enroll & connect WS
    let (_stream1, _h1) = enroll_and_connect(&gw, &raw_token, "rt-alpha").await?;

    // 3. GET /api/v1/workers merged view & GET /api/v1/workers/{id} detail
    let (status, list_resp) = send_json(&app, &token, "GET", "/api/v1/workers", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_resp["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(list_resp["data"]["items"][0]["connection_state"], "online");
    assert_eq!(list_resp["data"]["items"][0]["installed_model_count"], 1);
    assert_eq!(
        list_resp["data"]["items"][0]["gpu_summary"]["primary_name"],
        "RTX 4080"
    );

    let (status, detail_resp) = send_json(
        &app,
        &token,
        "GET",
        &format!("/api/v1/workers/{worker1_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail_resp["data"]["connection_state"], "online");
    assert!(
        detail_resp["data"]["credentials"][0]
            .get("secret_hash")
            .is_none()
    );

    // 4. CE quota conflict on activate of worker 2
    let (status, created2) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "worker-beta" })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created2["data"]["quota_warning"]["active_online_worker"]["id"],
        worker1_id
    );
    let worker2_id = created2["data"]["worker"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, conflict_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker2_id}/activate"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict_resp["code"], "worker_quota_exceeded");
    assert_eq!(
        conflict_resp["params"]["current_online_worker"]["id"],
        worker1_id
    );
    assert_eq!(conflict_resp["params"]["max_online_workers"], 1);

    // 5. Rotate credentials -> Drain -> Activate -> Disable -> Revoke
    let (status, rot_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker1_id}/credentials/rotate"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rot_resp["data"]["credential"]["status"], "active");
    assert!(rot_resp["data"]["credential"].get("secret_hash").is_none());

    let (status, drain_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker1_id}/drain"),
        Some(serde_json::json!({ "reason": "upgrade" })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(drain_resp["data"]["admin_state"], "draining");

    let (status, act_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker1_id}/activate"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(act_resp["data"]["admin_state"], "active");

    let (status, dis_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker1_id}/disable"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dis_resp["data"]["admin_state"], "disabled");
    assert_eq!(dis_resp["data"]["connection_state"], "offline");

    let (status, rev_resp) = send_json(
        &app,
        &token,
        "POST",
        &format!("/api/v1/workers/{worker1_id}/revoke"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rev_resp["data"]["admin_state"], "revoked");
    assert!(
        rev_resp["data"]["credentials"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["status"] == "revoked")
    );

    Ok(())
}

#[tokio::test]
async fn http_delete_worker_returns_409_merged_blockers_then_204() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let guard = Arc::new(MockDeleteGuard {
        blockers: vec![ResourceBlocker {
            kind: "extension_profile".to_owned(),
            id: "prof-99".to_owned(),
            label: "named-profile".to_owned(),
            detail: Some("Pinned to worker".to_owned()),
        }],
    });
    let (gw, app, token) = http_fixture(dir.path(), Some(guard)).await?;

    let (status, created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "guarded-worker" })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let worker_id = created["data"]["worker"]["id"].as_str().unwrap().to_owned();

    let (_, other_created) = send_json(
        &app,
        &token,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "backup-worker" })),
    )
    .await?;
    let other_worker_id = other_created["data"]["worker"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Bind a DISABLED worker target to this worker (alongside an enabled target on backup-worker)
    gw.storage
        .routes()
        .put(PutRoute {
            id: None,
            model_id: RouteId::from("tts-route"),
            display_name: None,
            purpose: Some(RoutePurpose::AudioSpeech),
            default_thinking_level: None,
            billing: None,
            selection_strategy: "traffic_equalization".to_owned(),
            is_enabled: true,
            targets: Some(vec![
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(other_worker_id),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "kokoro-82m".to_owned(),
                    enabled: true,
                    priority: Some(2),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                },
                CreateTarget {
                    provider_id: String::new(),
                    worker_id: Some(worker_id.clone()),
                    worker_engine_id: Some("audio.cpp".to_owned()),
                    model: "kokoro-82m".to_owned(),
                    enabled: false,
                    priority: Some(1),
                    first_token_timeout_ms: Some(30_000),
                    target_retry_budget: Some(0),
                    target_cooldown_ms: Some(0),
                    max_queue_wait_ms: None,
                    config_mode: Some(TargetConfigMode::Shared),
                    thinking_level_map: vec![],
                },
            ]),
        })
        .await?;

    let (status, conflict) = send_json(
        &app,
        &token,
        "DELETE",
        &format!("/api/v1/workers/{worker_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "resource_in_use");
    let blockers = conflict["blockers"].as_array().unwrap();
    assert_eq!(blockers.len(), 2);
    assert!(blockers.iter().any(|b| b["kind"] == "route"));
    assert!(
        blockers
            .iter()
            .any(|b| b["kind"] == "extension_profile" && b["id"] == "prof-99")
    );

    // Now test deletion on a clean gateway without blockers -> 204
    let dir2 = tempfile::tempdir()?;
    let (_gw2, app2, token2) = http_fixture(dir2.path(), None).await?;
    let (_, created2) = send_json(
        &app2,
        &token2,
        "POST",
        "/api/v1/workers",
        Some(serde_json::json!({ "name": "clean-worker" })),
    )
    .await?;
    let wid2 = created2["data"]["worker"]["id"].as_str().unwrap();
    let (status, _) = send_json(
        &app2,
        &token2,
        "DELETE",
        &format!("/api/v1/workers/{wid2}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);

    Ok(())
}

#[tokio::test]
async fn oauth_worker_hub_preserves_clears_and_rejects_unknown_fields() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gw, app, native) = http_fixture(dir.path(), None).await?;
    let cli = crate::admin_routes::tests::desktop_cli_token(&gw, &native).await?;
    let path = "/api/v1/workers/hub-credentials";
    for (input, expected) in [
        (
            serde_json::json!({"hub":"huggingface","token":"fixture-value"}),
            true,
        ),
        (serde_json::json!({"hub":"huggingface"}), true),
        (serde_json::json!({"hub":"huggingface","token":null}), false),
    ] {
        let (status, body) = send_json(&app, &cli, "PUT", path, Some(input)).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["configured"], expected);
        assert!(!body.to_string().contains("fixture-value"));
        assert_eq!(
            stravia_worker::get_hub_credential_secret(
                gw.storage.settings(),
                stravia_worker_contract::HubKind::HuggingFace
            )
            .await?
            .is_some(),
            expected
        );
    }
    for (method, path, body) in [
        (
            "PUT",
            path,
            serde_json::json!({"hub":"huggingface","token":"fixture-value","extra":1}),
        ),
        (
            "PUT",
            "/api/v1/workers/download-settings",
            serde_json::json!({"extra":1}),
        ),
        (
            "POST",
            "/api/v1/workers/x/components/engine-audio/install",
            serde_json::json!({"source":{"kind":"local_offline_path","path":"x","extra":1}}),
        ),
        (
            "DELETE",
            "/api/v1/workers/x/components/engine-audio?force=true",
            serde_json::json!({"force":false}),
        ),
    ] {
        let (status, body) = send_json(&app, &cli, method, path, Some(body)).await?;
        assert!(
            matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "{path}: {status}"
        );
        assert!(!body.to_string().contains("fixture-value"));
    }
    Ok(())
}
