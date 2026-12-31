use super::*;
use crate::GatewayAdminExt;

#[tokio::test]
async fn deepseek_allowance_uses_real_tls_get_and_preserves_multi_currency_unknowns()
-> anyhow::Result<()> {
    let mut server = local_tls_server(1, |_| {
        LocalResponse::json(json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "12.50"},
                {"currency": "USD", "total_balance": "3.25"},
                {"total_balance": "4.75"}
            ]
        }))
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &[]).await?;
    let provider = create_vendor_provider(
        &gateway,
        "DeepSeek TLS allowance",
        "deepseek",
        "default",
        "openai-compatible",
        "https://api.deepseek.com",
        ProviderCredentialInput::ApiKey {
            value: "deepseek-contract-secret".into(),
        },
    )
    .await?;

    let snapshot = gateway
        .admin()
        .refresh_provider_allowance(&provider.id)
        .await?
        .expect("DeepSeek supports allowance");
    assert_eq!(snapshot.status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshot.allowances.len(), 3);
    for (key, value, currency) in [
        ("credits_balance_cny", 12.5, Some("CNY")),
        ("credits_balance_usd", 3.25, Some("USD")),
        ("credits_balance", 4.75, None),
    ] {
        let allowance = snapshot
            .allowances
            .iter()
            .find(|allowance| allowance.key == key)
            .unwrap_or_else(|| panic!("missing allowance {key}"));
        assert_eq!(allowance.kind, AllowanceKind::Balance);
        let remaining = allowance.remaining.as_ref().expect("remaining balance");
        assert_eq!(remaining.value, value);
        assert_eq!(remaining.currency.as_deref(), currency);
        assert_eq!(allowance.condition, None);
        assert_eq!(allowance.forecast.status, ExhaustionForecastStatus::Unknown);
    }

    let request = server.requests.recv().await.expect("DeepSeek request");
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/user/balance");
    assert_eq!(
        request.headers.get("host").map(String::as_str),
        Some(DEEPSEEK_HOST)
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer deepseek-contract-secret")
    );
    assert!(request.body.is_empty());
    server.task.await??;
    Ok(())
}

#[tokio::test]
async fn list_provider_allowances_does_not_head_of_line_block_behind_a_slow_provider()
-> anyhow::Result<()> {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed([DEEPSEEK_HOST.to_string()])?;
    let certificate_der = cert.der().to_vec();
    let private_key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], private_key)?;
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_config));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;

    let release_slow = Arc::new(Notify::new());
    let release_slow_for_server = release_slow.clone();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
    let server_task = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for _ in 0..5 {
            let (socket, _) = listener.accept().await?;
            let acceptor = acceptor.clone();
            let release_slow = release_slow_for_server.clone();
            let seen_tx = seen_tx.clone();
            handlers.push(tokio::spawn(async move {
                let mut socket = acceptor.accept(socket).await?;
                let request = read_http_request(&mut socket).await?;
                let auth = request
                    .headers
                    .get("authorization")
                    .cloned()
                    .unwrap_or_default();
                let _ = seen_tx.send(auth.clone());
                let reply = match auth.as_str() {
                    "Bearer deepseek-key-1" => LocalResponse {
                        release: Some(release_slow),
                        ..LocalResponse::json(json!({
                            "is_available": true,
                            "balance_infos": [{"currency": "USD", "total_balance": "1.00"}]
                        }))
                    },
                    "Bearer deepseek-key-2" => LocalResponse {
                        status: "500 Internal Server Error",
                        ..LocalResponse::json(json!({"error": "upstream boom"}))
                    },
                    _ => LocalResponse::json(json!({
                        "is_available": true,
                        "balance_infos": [{"currency": "USD", "total_balance": "5.00"}]
                    })),
                };
                write_local_response(&mut socket, reply).await?;
                Ok::<_, anyhow::Error>(())
            }));
        }
        for handler in handlers {
            handler.await??;
        }
        Ok::<_, anyhow::Error>(())
    });

    let server = LocalTlsServer {
        address,
        certificate_der,
        requests: mpsc::unbounded_channel().1,
        task: tokio::spawn(async { Ok(Vec::new()) }),
    };
    let (_directory, gateway) = gateway_for(&server, &[]).await?;
    for index in 1..=5 {
        create_vendor_provider(
            &gateway,
            &format!("DeepSeek Batch {index}"),
            "deepseek",
            "default",
            "openai-compatible",
            "https://api.deepseek.com",
            ProviderCredentialInput::ApiKey {
                value: format!("deepseek-key-{index}"),
            },
        )
        .await?;
    }

    let admin = gateway.admin();
    let batch = tokio::spawn(async move { admin.list_provider_allowances().await });

    // Provider #5 must be dispatched while provider #1 is still blocked in slot 0.
    let mut saw_fifth = false;
    with_real_time_limit(async {
        while let Some(auth) = seen_rx.recv().await {
            if auth == "Bearer deepseek-key-5" {
                saw_fifth = true;
                break;
            }
        }
    })
    .await?;
    assert!(
        saw_fifth,
        "5th provider must start without waiting for blocked 1st provider"
    );

    release_slow.notify_waiters();
    let snapshots = with_real_time_limit(batch).await???;
    with_real_time_limit(server_task).await???;

    let names: Vec<_> = snapshots
        .iter()
        .map(|snapshot| snapshot.provider_name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "DeepSeek Batch 1",
            "DeepSeek Batch 2",
            "DeepSeek Batch 3",
            "DeepSeek Batch 4",
            "DeepSeek Batch 5",
        ]
    );
    assert_eq!(snapshots[0].status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshots[1].status, ProviderAllowanceStatus::Error);
    assert_eq!(snapshots[2].status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshots[3].status, ProviderAllowanceStatus::Fresh);
    assert_eq!(snapshots[4].status, ProviderAllowanceStatus::Fresh);
    Ok(())
}

#[tokio::test]
async fn paginated_discovery_exhausts_one_minute_without_replacing_inventory() -> anyhow::Result<()>
{
    let first_page = Arc::new(Notify::new());
    let second_page = Arc::new(Notify::new());
    let first_release = Arc::clone(&first_page);
    let second_release = Arc::clone(&second_page);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = Arc::clone(&calls);
    let mut server = local_tls_server(3, move |request| {
        let call = server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(request.method, "GET");
        match call {
            0 => {
                assert_eq!(request.path, "/v1/models");
                LocalResponse::json(json!({"data": [{"id": "confirmed-model"}]}))
            }
            1 => {
                assert_eq!(request.path, "/v1/models");
                let mut response = LocalResponse::json(json!({
                    "data": [{"id": "unconfirmed-first-page"}],
                    "next_cursor": "second-page"
                }));
                response.release = Some(Arc::clone(&first_release));
                response
            }
            2 => {
                assert_eq!(request.path, "/v1/models?after=second-page");
                let mut response = LocalResponse::json(json!({
                    "data": [{"id": "unconfirmed-second-page"}]
                }));
                response.release = Some(Arc::clone(&second_release));
                response
            }
            _ => unreachable!("unexpected discovery request"),
        }
    })
    .await?;
    let (_directory, gateway) = gateway_for(&server, &[]).await?;
    let provider = create_vendor_provider(
        &gateway,
        "Custom shared pagination budget",
        "custom",
        "default",
        "openai-compatible",
        "https://api.deepseek.com",
        ProviderCredentialInput::ApiKey {
            value: "deepseek-pagination-secret".into(),
        },
    )
    .await?;
    let confirmed = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(
        confirmed.outcome,
        stravia_core::provider_models::ModelChangeOutcome::Success
    );
    let before = gateway.admin().list_provider_models(&provider.id).await?;
    assert_eq!(before.models.len(), 1);
    assert_eq!(before.models[0].id, "confirmed-model");
    server
        .requests
        .recv()
        .await
        .expect("confirmed discovery request");

    tokio::time::pause();
    let sync_gateway = gateway.clone();
    let provider_id = provider.id.clone();
    let started_at = tokio::time::Instant::now();
    let mut sync = tokio::spawn(async move {
        let result = sync_gateway
            .admin()
            .sync_provider_models(&provider_id)
            .await;
        (started_at.elapsed(), result)
    });
    // Drive real TLS I/O without letting Tokio auto-advance past the request barriers.
    with_real_time_limit(server.requests.recv())
        .await?
        .expect("first discovery page request");
    tokio::time::advance(Duration::from_secs(31)).await;
    first_page.notify_one();
    with_real_time_limit(server.requests.recv())
        .await?
        .expect("second discovery page request");

    // The second page shares the first page's budget rather than starting a new one.
    tokio::time::advance(Duration::from_secs(28)).await;
    assert!(
        !sync.is_finished(),
        "discovery must still be pending at 59 seconds"
    );
    tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
    let completed = with_real_time_limit(&mut sync).await;
    second_page.notify_one();
    with_real_time_limit(server.task).await???;
    tokio::time::resume();
    let (elapsed, result) =
        completed.context("paginated discovery must fail within its single 60-second budget")??;
    let error = result.expect_err("an unfinished final page must be an explicit discovery failure");
    let failure = error
        .downcast_ref::<stravia_core::provider_models::ProviderModelSyncFailure>()
        .context("admin API must expose a persisted sync failure summary")?;
    assert_eq!(
        failure.summary.outcome,
        stravia_core::provider_models::ModelChangeOutcome::Failure
    );
    assert!(
        elapsed >= Duration::from_secs(60),
        "discovery must retain its full one-minute budget"
    );
    let state = gateway
        .admin()
        .provider_model_sync_state(&provider.id)
        .await?;
    assert_eq!(state.last_check.as_ref(), Some(&failure.summary));
    let after = gateway.admin().list_provider_models(&provider.id).await?;
    assert_eq!(
        serde_json::to_value(&after.models)?,
        serde_json::to_value(&before.models)?
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    gateway.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn model_sync_recovers_missing_model_when_route_keeps_stale_overridden_effort_and_unknown_status()
-> anyhow::Result<()> {
    use stravia_core::db::models::{CreateRoute, CreateTarget, RoutePurpose};
    use stravia_core::provider_models::ProviderModelPresence;
    use stravia_core::thinking::{
        ThinkingLevelMapping, ThinkingMappingSource, mapping_control,
        resolve_runtime_thinking_level,
    };
    use stravia_runtime_contract::thinking::{TargetThinkingControl, ThinkingLevel};

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_calls = Arc::clone(&calls);
    let server = local_tls_server(3, move |request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/v1/models");
        match server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => LocalResponse::json(json!({
                "data": [
                    {
                        "id": "gpt-6.2-sol",
                        "status": "active",
                        "operations": ["infer"],
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "reasoning_efforts": ["low", "medium", "high", "xhigh", "max", "ultra"]
                    },
                    { "id": "gpt-5.4" }
                ]
            })),
            // 模拟订阅降级后模型从上游清单短暂消失。
            1 => LocalResponse::json(json!({
                "data": [{ "id": "gpt-5.4" }]
            })),
            // 模拟恢复订阅且插件升级后收窄 reasoning_efforts（移除 ultra），同时带有大写 status。
            2 => LocalResponse::json(json!({
                "data": [
                    {
                        "id": "gpt-6.2-sol",
                        "status": "BETA",
                        "operations": ["infer"],
                        "modalities": { "input": ["text"], "output": ["text"] },
                        "reasoning_efforts": ["low", "medium", "high", "xhigh", "max"]
                    },
                    { "id": "gpt-5.4" }
                ]
            })),
            _ => unreachable!("unexpected discovery request"),
        }
    })
    .await?;

    let (_directory, gateway) = gateway_for(&server, &[]).await?;
    let provider = create_vendor_provider(
        &gateway,
        "Narrowed effort recovery",
        "custom",
        "default",
        "open-responses",
        "https://api.deepseek.com",
        ProviderCredentialInput::ApiKey {
            value: "sync-recovery-secret".into(),
        },
    )
    .await?;

    let first = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(first.added, 2);
    let initial_model = gateway
        .admin()
        .get_provider_model(&provider.id, "gpt-6.2-sol")
        .await?;
    assert_eq!(initial_model.metadata.status, None);

    // 绑定路由并在旧规格下写入 Overridden 映射 effort("ultra")。
    gateway
        .admin()
        .create_model(CreateRoute {
            purpose: RoutePurpose::Inference,
            model_id: "gpt-6.2-sol-route".into(),
            display_name: None,
            balance: None,
            targets: vec![CreateTarget {
                provider_id: provider.id.clone(),
                worker_id: None,
                worker_engine_id: None,
                model: "gpt-6.2-sol".into(),
                enabled: true,
                priority: Some(0),
                first_token_timeout_ms: None,
                target_retry_budget: None,
                target_cooldown_ms: None,
                max_queue_wait_ms: None,
                config_mode: None,
                thinking_level_map: vec![ThinkingLevelMapping {
                    level: ThinkingLevel::Max,
                    control: TargetThinkingControl::Effort {
                        value: "ultra".into(),
                    },
                    source: ThinkingMappingSource::Overridden,
                }],
            }],
            default_thinking_level: None,
            billing: None,
        })
        .await?;

    let dropped = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(dropped.missing, 1);
    assert!(
        !gateway
            .admin()
            .get_provider_model(&provider.id, "gpt-6.2-sol")
            .await?
            .available
    );
    assert_eq!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "gpt-6.2-sol")
            .await?
            .expect("missing provider model")
            .presence,
        ProviderModelPresence::Missing
    );

    // 恢复后即使 Route 保留旧的 Overridden ultra，模型同步仍须成功并恢复 present。
    let restored = gateway.admin().sync_provider_models(&provider.id).await?;
    assert_eq!(restored.restored, 1);
    assert_eq!(restored.specification_updated, 1);

    let after_model = gateway
        .admin()
        .get_provider_model(&provider.id, "gpt-6.2-sol")
        .await?;
    assert!(after_model.available);
    assert_eq!(
        gateway
            .storage
            .provider_models()
            .get(&provider.id, "gpt-6.2-sol")
            .await?
            .expect("restored provider model")
            .presence,
        ProviderModelPresence::Present
    );
    assert_eq!(after_model.metadata.status.as_deref(), Some("beta"));
    assert_eq!(
        after_model.metadata.reasoning_efforts.as_deref(),
        Some(
            &[
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ][..]
        )
    );

    let route = gateway.admin().get_model("gpt-6.2-sol-route").await?;
    let map = &route.targets[0].thinking_level_map;
    // Overridden 行原样保留；Generated 行按新规格刷新；运行期跳过失效 Overridden 并安全 clamp。
    assert_eq!(
        mapping_control(map, ThinkingLevel::Max),
        Some(&TargetThinkingControl::Effort {
            value: "ultra".into()
        })
    );
    assert_eq!(
        mapping_control(map, ThinkingLevel::Off),
        Some(&TargetThinkingControl::Hidden)
    );
    assert_eq!(
        mapping_control(map, ThinkingLevel::Xhigh),
        Some(&TargetThinkingControl::Effort {
            value: "xhigh".into()
        })
    );
    assert_eq!(
        resolve_runtime_thinking_level(
            map,
            ThinkingLevel::Max,
            &after_model.metadata,
            Some("open-responses"),
        ),
        Some((
            ThinkingLevel::Xhigh,
            &TargetThinkingControl::Effort {
                value: "xhigh".into()
            }
        ))
    );

    gateway.shutdown().await;
    server.task.await??;
    Ok(())
}
