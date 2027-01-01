use super::*;
use stravia_admin_test_support::{seed_credential_mapping, seed_observation_input};

#[tokio::test]
async fn observation_scope_is_identical_for_cookie_and_oauth() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Scoped;
    #[async_trait::async_trait]
    impl AdminAuthorizer for Scoped {
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            action: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if action != AdminAction::Read
                || (resource.kind == "http_route"
                    && resource
                        .id
                        .is_some_and(|path| path.ends_with("/interactions/changes"))
                    && resource.project_id != Some("default"))
                || (resource.kind == "observation"
                    && (resource.project_id != Some("default") || resource.id == Some("denied")))
            {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            } else {
                Ok(())
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, _, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Server);
    auth.authorizer = Arc::new(Scoped);
    let app = crate::admin_entry::AdminEntryPolicy::new(&[], &[])?.protect(create_router(
        gateway,
        auth,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    ));
    for cli in [true, false] {
        for path in [
            "interactions",
            "contents?ids=1&interaction_ids=missing",
            "interactions/denied?project_id=default",
            "interactions/denied/events?project_id=default",
            "interactions/denied/live?project_id=default",
            "events",
            "client-errors/run/denied?project_id=default",
            "upstream-errors/denied?project_id=default",
            "rejections/denied?project_id=default",
            "client-errors",
            "client-error-groups",
            "upstream-errors",
            "rejections",
        ] {
            let req =
                Request::get(format!("/api/v1/observations/{path}")).header("host", "localhost");
            let req = if cli {
                req.header("authorization", format!("Bearer {token}"))
            } else {
                req.header("cookie", format!("stravia_access={native}"))
            };
            let response = app.clone().oneshot(req.body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{cli} {path}");
        }
        for (filters, csrf, status) in [
            ("{}", true, 403),
            (r#"{"project_id":"default"}"#, true, 200),
            (
                r#"{"project_id":"default"}"#,
                false,
                if cli { 200 } else { 403 },
            ),
        ] {
            let req = Request::post("/api/v1/observations/interactions/changes")
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json");
            let req = if cli {
                req.header("authorization", format!("Bearer {token}"))
            } else {
                req.header("cookie", format!("stravia_access={native}"))
            };
            let req = if csrf {
                req.header("x-stravia-csrf", "1")
            } else {
                req
            };
            let response = app
                .clone()
                .oneshot(req.body(Body::from(format!(r#"{{"filters":{filters},"roots":[]}}"#)))?)
                .await?;
            assert_eq!(response.status().as_u16(), status, "{cli} {filters} {csrf}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn observation_oauth_reads_registered_project_and_global_targets() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    for project in [None, Some("default")] {
        for (path, expected) in [
            ("interactions", 200),
            ("contents?ids=1&interaction_ids=missing", 200),
            ("interactions/missing", 404),
            ("interactions/missing/events", 404),
            // 全局订阅允许监听尚未落库的交互；项目订阅必须先验证历史归属。
            (
                "interactions/missing/live",
                if project.is_some() { 404 } else { 200 },
            ),
            ("events", 200),
            ("client-errors/run/missing", 404),
            ("upstream-errors/missing", 404),
            ("rejections/missing", 404),
            ("client-errors", 200),
            (
                "client-error-groups",
                if project.is_some() { 200 } else { 400 },
            ),
            ("upstream-errors", 200),
            ("rejections", 200),
        ] {
            let mut uri = format!("/api/v1/observations/{path}");
            if let Some(id) = project {
                uri.push(if path.contains('?') { '&' } else { '?' });
                uri.push_str(&format!("project_id={id}"));
            }
            let response = app
                .clone()
                .oneshot(
                    Request::get(uri)
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status().as_u16(), expected, "{project:?} {path}");
            if path == "events" || (path.ends_with("/live") && expected == 200) {
                assert_eq!(response.headers()["content-type"], "text/event-stream");
            }
            if path.starts_with("contents") {
                assert_eq!(response.headers()["cache-control"], "private, no-cache");
                let url = if project.is_some() {
                    "/api/v1/observations/contents?ids=1&interaction_ids=missing&project_id=default"
                } else {
                    "/api/v1/observations/contents?ids=1&interaction_ids=missing"
                };
                let cached = app
                    .clone()
                    .oneshot(
                        Request::get(url)
                            .header("authorization", format!("Bearer {token}"))
                            .header("if-none-match", &response.headers()["etag"])
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(cached.status(), 304);
                assert_eq!(cached.headers()["cache-control"], "private, no-cache");
                assert_eq!(cached.headers()["etag"], response.headers()["etag"]);
            }
        }
        let body = serde_json::json!({"filters":{"project_id":project},"roots":[]});
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/v1/observations/interactions/changes")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), 200);
    }
    Ok(())
}

async fn get_contents(
    app: &axum::Router,
    token: &str,
    interactions: &[String],
    ids: &[i64],
    if_none_match: Option<&str>,
) -> anyhow::Result<(StatusCode, Option<String>, serde_json::Value)> {
    let joined = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let mut request = Request::get(format!(
        "/api/v1/observations/contents?ids={joined}&interaction_ids={}",
        interactions.join(",")
    ))
    .header("authorization", format!("Bearer {token}"));
    if let Some(value) = if_none_match {
        request = request.header("if-none-match", value);
    }
    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
    let status = response.status();
    let etag = response
        .headers()
        .get("etag")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?;
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, etag, body))
}

#[tokio::test]
async fn project_observation_requests_exclude_unattributed_history() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let seeded = seed_observation_input(&gateway, "unknown", "unassigned").await?;
    let id = seeded.interaction_id;
    for (path, status) in [
        (
            format!("interactions/{id}?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("interactions/{id}/events?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("interactions/{id}/live?project_id=default"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "contents?ids={}&interaction_id={id}&project_id=default",
                seeded.input_content_ids[0]
            ),
            StatusCode::OK,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/observations/{path}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
        if status == StatusCode::OK {
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            assert_eq!(body["data"]["contents"], serde_json::json!([]));
        }
    }
    Ok(())
}

const CONTENT_SECRET: &str = "sk-live-abcdefghijklmnopqrstuvwxyz";
const CONTENT_SECRET_ROTATED: &str = "sk-live-0123456789abcdefghijklmnop";

#[tokio::test]
async fn observation_contents_scope_visibility_and_mask_per_owner() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let text = format!("use {CONTENT_SECRET} for the call");
    let owner = seed_observation_input(&gateway, "owner-a", &text).await?;
    let other = seed_observation_input(&gateway, "owner-b", &text).await?;
    seed_credential_mapping(&gateway, "owner-a", CONTENT_SECRET).await?;
    let scope = [owner.interaction_id, other.interaction_id];
    let owner_id = owner.input_content_ids[0];
    let other_id = other.input_content_ids[0];
    assert_ne!(owner_id, other_id, "不同主体的相同正文不共享内容行");

    // 未知 id 被静默省略，顺序遵循请求，且不泄露存在性。
    let (status, _, body) = get_contents(
        &app,
        &token,
        &scope,
        &[other_id, 9_000_000_000, owner_id],
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let contents = body["data"]["contents"].as_array().expect("contents");
    let ids: Vec<i64> = contents
        .iter()
        .map(|content| content["content_id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, vec![other_id, owner_id]);
    assert_eq!(contents[0]["body"], text, "没有映射的主体不遮蔽");
    assert_eq!(contents[0]["format"], "text");
    assert_eq!(contents[0]["raw_len"], text.len());
    let masked = contents[1]["body"].as_str().expect("masked text");
    assert!(!masked.contains(CONTENT_SECRET), "{masked}");
    assert!(masked.contains("***"), "{masked}");
    assert!(
        contents[1].get("digest").is_none(),
        "digest 只用于 ETag，不进入响应"
    );

    // 全部不可见时返回空集合而不是 404。
    let (status, _, body) = get_contents(&app, &token, &scope, &[9_000_000_001], None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["contents"], serde_json::json!([]));
    Ok(())
}

#[tokio::test]
async fn observation_contents_enforce_owner_before_cache_validation() -> anyhow::Result<()> {
    use stravia_admin::identity::{
        AdminAction, AdminAuthorizer, AdminPrincipal, AdminResourceRef, AuthorizationDenied,
    };
    struct Deny(String);
    #[async_trait::async_trait]
    impl AdminAuthorizer for Deny {
        fn allows_unfiltered_reports(&self, _: &AdminPrincipal) -> bool {
            true
        }
        async fn authorize(
            &self,
            _: &AdminPrincipal,
            _: AdminAction,
            resource: &AdminResourceRef<'_>,
        ) -> Result<(), AuthorizationDenied> {
            if resource.kind == "observation" && resource.id == Some(&self.0) {
                Err(AuthorizationDenied::forbidden("denied", "Access denied"))
            } else {
                Ok(())
            }
        }
    }
    let dir = tempfile::tempdir()?;
    let (gateway, app, native) = contents_fixture(dir.path()).await?;
    let token = desktop_cli_token(&gateway, &native).await?;
    let admin = gateway.admin();
    let denied = seed_observation_input(&gateway, "a", "X-Auth-Token private").await?;
    let other = seed_observation_input(&gateway, "b", "public").await?;
    let ids = denied.input_content_ids;
    let scope = [denied.interaction_id.clone(), other.interaction_id];
    let old = format!(
        "\"{}\"",
        admin.observation_contents(&ids, &scope, None).await?.etag
    );
    let (status, etag, body) = get_contents(&app, &token, &scope, &ids, Some(&old)).await?;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["contents"][0]["body"], "X-Auth-Token private");
    assert_eq!(
        get_contents(&app, &token, &scope, &ids, etag.as_deref())
            .await?
            .0,
        304
    );
    let mut auth =
        AdminHttpState::single_admin(AdminAuth::new(gateway.storage.clone()), AdminMode::Server);
    auth.authorizer = Arc::new(Deny(denied.interaction_id));
    let restricted = create_router(
        gateway,
        auth,
        Arc::new(CeCapabilityProvider),
        None,
        None,
        None,
    );
    assert_eq!(
        get_contents(
            &restricted,
            &token,
            &scope[1..],
            &other.input_content_ids,
            None
        )
        .await?
        .0,
        200
    );
    for requested in [&other.input_content_ids[..], &[i64::MAX][..]] {
        assert_eq!(
            get_contents(&restricted, &token, &scope, requested, None)
                .await?
                .0,
            403
        );
    }
    assert_eq!(
        get_contents(&restricted, &token, &scope, &ids, etag.as_deref())
            .await?
            .0,
        403
    );
    assert_eq!(
        get_contents(
            &restricted,
            &token,
            &scope,
            &[other.input_content_ids[0], ids[0]],
            None
        )
        .await?
        .0,
        403
    );
    Ok(())
}

#[tokio::test]
async fn observation_contents_etag_tracks_bodies_and_mapping_version() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let seeded =
        seed_observation_input(&gateway, "owner-a", &format!("use {CONTENT_SECRET}")).await?;
    seed_credential_mapping(&gateway, "owner-a", CONTENT_SECRET).await?;
    let ids = seeded.input_content_ids;
    let scope = [seeded.interaction_id];

    let (status, etag, first) = get_contents(&app, &token, &scope, &ids, None).await?;
    assert_eq!(status, StatusCode::OK);
    let etag = etag.expect("etag header");
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    let stale = etag.replace("obs-v5-", "obs-v4-");
    assert_eq!(
        get_contents(&app, &token, &scope, &ids, Some(&stale))
            .await?
            .0,
        StatusCode::OK
    );

    // 同样的正文与映射：重复请求得到同一 ETag，带 If-None-Match 时 304 且无正文。
    let (status, again, repeated) = get_contents(&app, &token, &scope, &ids, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again.as_deref(), Some(etag.as_str()));
    assert_eq!(repeated, first);
    let (status, _, empty) = get_contents(&app, &token, &scope, &ids, Some(&etag)).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(empty.is_null());
    let (status, _, _) = get_contents(&app, &token, &scope, &ids, Some("\"stale\"")).await?;
    assert_eq!(status, StatusCode::OK, "不匹配的 ETag 必须返回完整响应");
    let listed = format!("\"other\", {etag}");
    let (status, _, _) = get_contents(&app, &token, &scope, &ids, Some(&listed)).await?;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "If-None-Match 列表中任一命中即 304"
    );
    let weak = format!("W/{etag}");
    let (status, _, empty) = get_contents(&app, &token, &scope, &ids, Some(&weak)).await?;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "反向代理压缩生成的弱 ETag 必须按 RFC 9110 弱比较命中 304"
    );
    assert!(empty.is_null());
    let weak_listed = format!("W/\"other\", W/{etag}");
    let (status, _, _) = get_contents(&app, &token, &scope, &ids, Some(&weak_listed)).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let (status, _, _) = get_contents(&app, &token, &scope, &ids, Some("W/\"stale\"")).await?;
    assert_eq!(status, StatusCode::OK, "不匹配的弱 ETag 必须返回完整响应");
    let (status, _, _) = get_contents(&app, &token, &scope, &ids, Some("*")).await?;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    // 映射版本变化后，旧 ETag 失效，客户端必须重新拉取遮蔽后的正文。
    seed_credential_mapping(&gateway, "owner-a", CONTENT_SECRET_ROTATED).await?;
    let (status, changed, _) = get_contents(&app, &token, &scope, &ids, Some(&etag)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(changed.as_deref(), Some(etag.as_str()));
    Ok(())
}

#[tokio::test]
async fn observation_contents_responses_require_revalidation_before_reuse() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (gateway, app, token) = contents_fixture(directory.path()).await?;
    let seeded = seed_observation_input(&gateway, "owner-a", "cacheable body").await?;
    let uri = format!(
        "/api/v1/observations/contents?ids={}&interaction_id={}",
        seeded.input_content_ids[0], seeded.interaction_id
    );
    let request = |if_none_match: Option<&str>| -> anyhow::Result<Request<Body>> {
        let mut request = Request::get(&uri).header("authorization", format!("Bearer {token}"));
        if let Some(etag) = if_none_match {
            request = request.header("if-none-match", etag);
        }
        Ok(request.body(Body::empty())?)
    };

    let full = app.clone().oneshot(request(None)?).await?;
    assert_eq!(full.status(), StatusCode::OK);
    let etag = full
        .headers()
        .get("etag")
        .expect("etag header")
        .to_str()?
        .to_owned();
    assert_eq!(
        full.headers().get("cache-control").expect("cache-control"),
        "private, no-cache",
        "正文随凭据映射变化，必须每次重新验证"
    );

    let not_modified = app.clone().oneshot(request(Some(&etag))?).await?;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        not_modified
            .headers()
            .get("etag")
            .expect("304 必须回带 ETag"),
        etag.as_str()
    );
    assert_eq!(
        not_modified
            .headers()
            .get("cache-control")
            .expect("cache-control"),
        "private, no-cache"
    );
    Ok(())
}

#[tokio::test]
async fn observation_contents_accepts_the_id_cap_and_requires_admin() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let (_gateway, app, token) = contents_fixture(directory.path()).await?;
    let at_cap: Vec<i64> = (1..=256).collect();
    let (status, _, body) = get_contents(&app, &token, &["missing".into()], &at_cap, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["contents"], serde_json::json!([]));

    let denied = app
        .oneshot(Request::get("/api/v1/observations/contents?ids=1").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn platform_errors_and_debug_routes_enforce_auth_and_contract() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway.clone(), auth.clone());
    let tokens = auth.login_native().await?;

    // 未鉴权访问平台错误列表必须返回 401。
    let denied = app
        .clone()
        .oneshot(Request::get("/api/v1/observations/platform-errors").body(Body::empty())?)
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // 鉴权后可查询常驻飞行记录器状态。
    let debug_state = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/debug")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(debug_state.status(), StatusCode::OK);
    let debug_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(debug_state.into_body(), usize::MAX).await?)?;
    assert_eq!(debug_json["data"]["always_on"], true);

    // 平台错误列表与过滤参数可正常响应，未知 op_id 返回 404。
    let list = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/platform-errors?domain=mcp")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(list.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(list.into_body(), usize::MAX).await?)?;
    assert!(list_json["data"]["items"].is_array());

    let missing = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/platform-errors/nonexistent-op")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 清空调试数据端点正常工作。
    let cleared = app
        .oneshot(
            Request::delete("/api/v1/observations/debug")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(cleared.status(), StatusCode::OK);

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn observation_contents_rejects_invalid_ids_with_stable_code() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let app = desktop_admin_router(gateway, auth.clone());
    let tokens = auth.login_native().await?;
    for filter in [
        "",
        "&interaction_ids=",
        "&interaction_ids=a,,b",
        "&interaction_id=bad%20id",
        "&interaction_ids=a&interaction_id=b",
        "&interaction_ids=a&interaction_ids=b",
        &format!(
            "&interaction_ids={}",
            (1..=65)
                .map(|n| format!("i{n}"))
                .collect::<Vec<_>>()
                .join(",")
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/observations/contents?ids=1{filter}"))
                    .header("authorization", format!("Bearer {}", tokens.access_token))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{filter}");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["code"], "invalid_observation_filter", "{filter}");
    }
    let too_many = (1..=257)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    for query in [
        "",
        "?ids=",
        "?ids=1,,2",
        "?ids=0",
        "?ids=-3",
        "?ids=abc",
        "?ids=01",
        "?ids=%2B1",
        "?ids=%201",
        "?ids=1,02",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(format!("?ids={too_many}")))
    {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/api/v1/observations/contents?interaction_ids=missing&{}",
                    query.trim_start_matches('?')
                ))
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["code"], "invalid_observation_ids", "{query}");
    }
    Ok(())
}

#[tokio::test]
async fn observation_sse_streams_close_promptly_on_request_shutdown() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);
    let server = crate::start_http_server(("127.0.0.1", 0), app).await?;
    let base = format!("http://{}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;

    let events = client
        .get(format!("{base}/api/v1/observations/events?after=0"))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(events.status(), StatusCode::OK);

    let live = client
        .get(format!(
            "{base}/api/v1/observations/interactions/missing/live"
        ))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(live.status(), StatusCode::OK);

    server.handle().shutdown();
    gateway.request_shutdown();

    tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
        .await
        .expect("HTTP server must drain promptly once observation SSE streams close")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), events.text())
        .await
        .expect("observation events SSE must reach EOF")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), live.text())
        .await
        .expect("interaction live SSE must reach EOF")?;

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn worker_events_sse_stream_closes_promptly_on_request_shutdown() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let directory = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: directory.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);
    let server = crate::start_http_server(("127.0.0.1", 0), app).await?;
    let base = format!("http://{}", server.local_addr());
    let client = reqwest::Client::builder().no_proxy().build()?;

    let events = client
        .get(format!("{base}/api/v1/workers/events"))
        .header("authorization", format!("Bearer {}", tokens.access_token))
        .send()
        .await?;
    assert_eq!(events.status(), StatusCode::OK);

    server.handle().shutdown();
    gateway.request_shutdown();

    tokio::time::timeout(std::time::Duration::from_secs(2), server.shutdown())
        .await
        .expect("HTTP server must drain promptly once worker events SSE stream closes")?;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), events.text())
        .await
        .expect("worker events SSE must reach EOF")?;

    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn worker_stats_and_observation_worker_filter_http_endpoints() -> anyhow::Result<()> {
    stravia_core::test_support::enable_shared_test_cache();
    let data_dir = tempfile::tempdir()?;
    let gateway = Gateway::new(GatewayConfig {
        data_dir: data_dir.path().to_path_buf(),
        ..Default::default()
    })
    .await?;
    let auth = AdminAuth::new(gateway.storage.clone());
    auth.ensure_native_admin().await?;
    let tokens = auth.login_native().await?;
    let app = desktop_admin_router(gateway.clone(), auth);

    // 1) GET /api/v1/stats/workers returns 200 with empty list on MemoryStorage
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/workers")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await?)?;
    assert_eq!(body["data"], serde_json::json!([]));

    // 2) GET /api/v1/stats/workers rejects non-15m aligned window with 400
    let bad_window = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/workers?start_at=1000&end_at=2000")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(bad_window.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(bad_window.into_body(), 4096).await?)?;
    assert_eq!(body["params"]["alignment_ms"], 900000);
    assert_eq!(body["params"]["suggested"]["start_at"], 900000);
    assert_eq!(body["params"]["suggested"]["end_at"], 1800000);

    // 3) GET /api/v1/stats/overview?worker_ids=w1 and /stats/series?worker_ids=w1 succeed
    let overview = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/overview?worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(overview.status(), StatusCode::OK);

    let series = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/series?worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(series.status(), StatusCode::OK);

    // 4) Mutual exclusion: provider_ids + worker_ids => 400; api_key_ids + worker_ids => 400
    let conflict_pw = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/overview?provider_ids=p1&worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(conflict_pw.status(), StatusCode::BAD_REQUEST);

    let conflict_kw = app
        .clone()
        .oneshot(
            Request::get("/api/v1/stats/series?api_key_ids=k1&worker_ids=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(conflict_kw.status(), StatusCode::BAD_REQUEST);

    // 5) /api/v1/observations/* accepts ?worker= query param cleanly
    let obs_forest = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/interactions?worker=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(obs_forest.status(), StatusCode::OK);

    let obs_upstream = app
        .clone()
        .oneshot(
            Request::get("/api/v1/observations/upstream-errors?worker=w1")
                .header("authorization", format!("Bearer {}", tokens.access_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(obs_upstream.status(), StatusCode::OK);

    gateway.shutdown().await;
    Ok(())
}
