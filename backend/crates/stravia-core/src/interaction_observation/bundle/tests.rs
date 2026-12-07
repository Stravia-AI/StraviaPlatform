use crate::interaction_observation::*;
use futures::StreamExt;
use serde_json::Value;
use std::io::Cursor;

async fn fixture() -> anyhow::Result<(tempfile::TempDir, sqlx::SqlitePool, InteractionObservation)>
{
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let observation = InteractionObservation::new(
        Some(pool.clone()),
        None,
        directory.path().to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::generation_chain::test_chain().await,
    )
    .await;
    Ok((directory, pool, observation))
}

fn admit(observation: &InteractionObservation, id: &str, parent: Option<&str>) -> RunObserver {
    observation
        .observe_ingress(IngressStart {
            id: id.into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        })
        .admit(
            RunStart {
                id: id.into(),
                principal: "bundle-owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: "route".into(),
                model_display_name: None,
                ingress_protocol: "responses".into(),
            },
            AdmissionFacts {
                client_request: stravia_runtime_contract::protocol::ir::AiRequest::new(
                    "model",
                    Vec::new(),
                )
                .into(),
                has_new_user: parent.is_none(),
                has_matching_pending_tool_result: false,
                generation_root_id: parent.map(|_| "root-generation".into()),
                generation_parent_id: parent.map(str::to_owned),
            },
        )
}

fn finish(run: &RunObserver, status: &str, generation: Option<&str>) {
    run.finish(RunOutcome {
        client_output_committed: status == "completed" || status == "waiting_client",
        delivery: None,
        delivery_completed_at: Some(super::super::writer::now()),
        status: status.into(),
        terminal_reason: None,
        generation_node_id: generation.map(str::to_owned),
        generation_root_id: generation.map(|_| "root-generation".into()),
    });
}

async fn ticket(observation: &InteractionObservation) -> anyhow::Result<DownloadTicket> {
    observation.flush().await?;
    let forest = observation.query_forest(ForestQuery::default()).await?;
    let interaction = &forest.roots.first().expect("fixture root").interactions[0];
    observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: interaction.id.clone(),
            through_sequence: Some(forest.snapshot_sequence),
        })
        .await
}

#[tokio::test(start_paused = true)]
async fn bundle_tickets_are_single_use_and_expire() -> anyhow::Result<()> {
    // Set up the SQLite fixture with its normal I/O timeouts.
    tokio::time::resume();
    let (_directory, _pool, observation) = fixture().await?;
    let run = admit(&observation, "ticket-run", None);
    finish(&run, "completed", Some("root-generation"));
    let valid = ticket(&observation).await?;
    let expiring = ticket(&observation).await?;
    tokio::time::pause();

    let valid_token = valid.download_url.rsplit('/').next().expect("ticket token");
    let expiring_token = expiring
        .download_url
        .rsplit('/')
        .next()
        .expect("ticket token");
    drop(observation.consume_bundle_ticket(valid_token).await?);
    assert!(matches!(
        observation.consume_bundle_ticket(valid_token).await,
        Err(error) if error.is::<super::TicketUnavailable>()
    ));

    tokio::time::advance(super::TICKET_TTL).await;
    let unknown_token = "0".repeat(64);
    for token in [expiring_token, unknown_token.as_str()] {
        assert!(matches!(
            observation.consume_bundle_ticket(token).await,
            Err(error) if error.is::<super::TicketUnavailable>()
        ));
    }
    Ok(())
}

/// 带新用户输入、生成父节点为 `generation_parent` 的请求。
fn admit_user_turn(
    observation: &InteractionObservation,
    id: &str,
    route_id: &str,
    model_display_name: Option<&str>,
    generation_parent: &str,
) -> RunObserver {
    observation
        .observe_ingress(IngressStart {
            id: id.into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        })
        .admit(
            RunStart {
                id: id.into(),
                principal: "bundle-owner".into(),
                api_key_id: None,
                api_key_name: None,
                route_id: route_id.into(),
                model_display_name: model_display_name.map(str::to_owned),
                ingress_protocol: "responses".into(),
            },
            AdmissionFacts {
                client_request: stravia_runtime_contract::protocol::ir::AiRequest::new(
                    "model",
                    Vec::new(),
                )
                .into(),
                has_new_user: true,
                has_matching_pending_tool_result: false,
                generation_root_id: Some("root-generation".into()),
                generation_parent_id: Some(generation_parent.into()),
            },
        )
}

#[tokio::test]
async fn bundle_summary_reports_parent_and_first_route_of_the_interaction() -> anyhow::Result<()> {
    let (_directory, pool, observation) = fixture().await?;
    let parent = admit(&observation, "parent", None);
    finish(&parent, "completed", Some("root-generation"));
    observation.flush().await?;
    // 同一生成节点的首次续写在交付后 2 秒内仍属于原交互；再次从该节点出发的新输入才分出子交互。
    let resend = admit_user_turn(&observation, "resend", "route", None, "root-generation");
    finish(&resend, "completed", Some("resend-generation"));
    observation.flush().await?;
    let branch = admit_user_turn(
        &observation,
        "branch",
        "branch-route",
        Some("Fast"),
        "root-generation",
    );
    finish(&branch, "completed", Some("branch-generation"));
    observation.flush().await?;

    let forest = observation.query_forest(ForestQuery::default()).await?;
    let interactions: Vec<_> = forest
        .roots
        .iter()
        .flat_map(|root| &root.interactions)
        .collect();
    let child = interactions
        .iter()
        .find(|interaction| interaction.first_route_id == "branch-route")
        .expect("branch interaction");
    let parent_id = child
        .parent_interaction_id
        .clone()
        .expect("branch links its parent interaction");
    let ticket = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: child.id.clone(),
            through_sequence: Some(forest.snapshot_sequence),
        })
        .await?;
    let (_, summary) = download(&observation, &ticket).await?;
    assert_eq!(summary["interaction_id"], child.id.as_str());
    assert_eq!(summary["parent_interaction_id"], parent_id.as_str());
    assert_eq!(summary["first_route_id"], "branch-route");
    assert_eq!(summary["first_model_display_name"], "Fast");

    let root_ticket = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: parent_id,
            through_sequence: Some(forest.snapshot_sequence),
        })
        .await?;
    let (_, root) = download(&observation, &root_ticket).await?;
    assert_eq!(root["parent_interaction_id"], Value::Null);
    assert_eq!(root["first_route_id"], "route");
    assert_eq!(root["first_model_display_name"], Value::Null);

    drop((parent, resend, branch));
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

async fn download(
    observation: &InteractionObservation,
    ticket: &DownloadTicket,
) -> anyhow::Result<(Value, Value)> {
    let token = ticket
        .download_url
        .rsplit('/')
        .next()
        .expect("ticket token");
    let mut stream = observation.consume_bundle_ticket(token).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let manifest = serde_json::from_reader(archive.by_name("manifest.json")?)?;
    let summary = serde_json::from_reader(archive.by_name("interaction.json")?)?;
    Ok((manifest, summary))
}

#[tokio::test]
async fn platform_tool_remote_bytes_and_header_redaction_survive_bundle_export()
-> anyhow::Result<()> {
    use axum::{body::Bytes, response::IntoResponse};
    use base64::Engine;
    use std::io::Read;

    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "platform-http", None);
    let request_body = br#"{"Authorization":"body-value-is-not-a-header"}"#;
    let response_body = [0, 255, 128, 13, 10];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/remote-tool", listener.local_addr()?);
    let app = axum::Router::new().route(
        "/remote-tool",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: Bytes| async move {
                assert_eq!(headers["authorization"], "Bearer request-header-secret");
                assert_eq!(body.as_ref(), request_body);
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    [("authorization", "response-header-secret")],
                    Bytes::copy_from_slice(&response_body),
                )
                    .into_response()
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let client = reqwest::Client::builder().no_proxy().build()?;
    let request = client
        .post(&url)
        .header("Authorization", "Bearer request-header-secret")
        .body(request_body.to_vec());
    let (response, body) = scope::scope(Some(run.clone()), async {
        let (response, exchange) = stravia_web_access::wire::send(
            request,
            stravia_runtime_contract::wire_debug::current(),
            "web-access/http",
        )
        .await?;
        let status = response.status();
        let body = stravia_web_access::wire::body(response, exchange).await?;
        Ok::<_, reqwest::Error>((status, body))
    })
    .await?;
    assert_eq!(response.as_u16(), 503);
    assert_eq!(body, response_body);
    finish(&run, "completed", Some("platform-generation"));
    let ticket = ticket(&observation).await?;
    let token = ticket.download_url.rsplit('/').next().unwrap();
    let mut stream = observation.consume_bundle_ticket(token).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut records = Vec::<Value>::new();
    let mut manifest = None::<Value>;
    let mut readme = None::<String>;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?.to_owned();
        if name == "manifest.json" {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            manifest = Some(serde_json::from_str(&text)?);
            continue;
        }
        if name == "README.txt" {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            readme = Some(text);
            continue;
        }
        if !name.ends_with("events.jsonl") {
            continue;
        }
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        assert!(!text.contains("request-header-secret"));
        assert!(!text.contains("response-header-secret"));
        for line in text.lines() {
            records.push(serde_json::from_str(line)?);
        }
    }
    let manifest = manifest.expect("bundle manifest.json");
    assert_eq!(
        manifest["redaction"]["replacement"],
        "<REDACTED:{kind}:len={len}:fp={fp}>"
    );
    let readme = readme.expect("bundle README.txt");
    assert!(readme.contains("<REDACTED:{kind}:len={len}:fp={fp}>"));
    assert!(!readme.contains("replaced with ***"));
    let outgoing = records
        .iter()
        .filter(|record| record["direction"] == "upstream_request")
        .filter_map(|record| record["payload"].as_str())
        .collect::<String>();
    assert_eq!(outgoing.as_bytes(), request_body);
    let incoming = records
        .iter()
        .filter(|record| {
            record["direction"] == "upstream_response" && record["message_type"] == "body_chunk"
        })
        .flat_map(|record| {
            assert_eq!(record["payload_encoding"], "base64");
            base64::engine::general_purpose::STANDARD
                .decode(record["payload"].as_str().unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(incoming, response_body);
    assert!(records.iter().any(|record| {
        record["status_code"] == 503
            && record["headers"]["authorization"]
                .as_str()
                .is_some_and(|v| {
                    v.starts_with("<REDACTED:authorization:len=") && !v.contains("secret")
                })
    }));
    assert!(
        records
            .iter()
            .all(|record| record["run_id"] == "platform-http")
    );
    server.abort();
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_usage_revision_preserves_reported_fields() -> anyhow::Result<()> {
    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "usage-run", None);
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "turn".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        target_id: "target".into(),
        backend_kind: crate::db::identity::BackendKind::Provider,
        provider_id: Some("provider".into()),
        provider_name: Some("Provider".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "responses".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    run.record(RunEvent::UsageConfirmed {
        model_turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        usage: ConfirmedUsage {
            input_tokens: Some(20),
            output_tokens: Some(7),
            cache_read_tokens: Some(4),
            cache_write_tokens: Some(0),
            ..Default::default()
        },
    });
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        status: "completed".into(),
        status_code: Some(200),
        error_code: None,
        error: None,
        duration_ms: 100,
        first_token_ms: Some(10),
        usage: None,
        amounts: None,
    });
    run.record(RunEvent::UsageConfirmed {
        model_turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        usage: ConfirmedUsage {
            input_tokens: Some(30),
            cache_read_tokens: Some(6),
            ..Default::default()
        },
    });
    run.record(RunEvent::ModelTurnFinished {
        retention_detached: false,
        model_turn_id: "turn".into(),
        status: "completed".into(),
    });
    finish(&run, "completed", None);
    // 用量修订在 Turn 收尾前并入合并后的尾事件，不再追加行；导出只反映修订后的事实。
    let issued = ticket(&observation).await?;
    let (manifest, summary) = download(&observation, &issued).await?;
    assert_eq!(manifest["through_event_sequence"], issued.through_sequence);
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["usage"]["input_tokens"], 24);
    assert_eq!(summary["usage"]["output_tokens"], 7);
    assert_eq!(summary["usage"]["cache_write_tokens"], 0);
    assert_eq!(summary["usage"]["reasoning_tokens"], Value::Null);
    let coverage = &summary["usage"]["coverage"];
    assert_eq!(coverage["attempt_count"], 1);
    assert_eq!(coverage["missing_input_tokens"], 0);
    assert_eq!(coverage["missing_output_tokens"], 0);
    assert_eq!(coverage["missing_cache_read_tokens"], 0);
    assert_eq!(coverage["missing_cache_write_tokens"], 0);
    assert_eq!(coverage["missing_reasoning_tokens"], 1);
    let events = summary["events"].as_array().expect("exported events");
    assert!(
        events
            .iter()
            .all(|event| event["sequence"].as_i64().unwrap() <= issued.through_sequence)
    );
    let finished = events
        .iter()
        .rev()
        .find(|event| event["kind"] == "model_turn_finished")
        .expect("merged turn terminal");
    assert_eq!(finished["payload"]["usage"]["input_tokens"], 30);
    drop(run);
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_net_input_clamps_attempts_and_preserves_unknown_operands() -> anyhow::Result<()> {
    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "net-usage-run", None);
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "net-turn".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    for (attempt, input, cache_read) in [
        ("reported", Some(12), Some(5)),
        ("overcached", Some(3), Some(9)),
        ("unknown-cache", Some(8), None),
        ("unknown-input", None, Some(0)),
    ] {
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: "net-turn".into(),
            attempt_id: attempt.into(),
            target_id: "target".into(),
            backend_kind: crate::db::identity::BackendKind::Provider,
            provider_id: Some("provider".into()),
            provider_name: Some("Provider".into()),
            worker_id: None,
            worker_name: None,
            engine_id: None,
            route_purpose: None,
            upstream_model: "model".into(),
            protocol: "responses".into(),
            upstream_url: "http://127.0.0.1".into(),
            cost_basis: None,
        });
        run.record(RunEvent::TargetAttemptFinished {
            model_turn_id: "net-turn".into(),
            attempt_id: attempt.into(),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 100,
            first_token_ms: None,
            usage: Some(ConfirmedUsage {
                input_tokens: input,
                cache_read_tokens: cache_read,
                cache_write_tokens: Some(100),
                ..Default::default()
            }),
            amounts: None,
        });
    }
    run.record(RunEvent::ModelTurnFinished {
        retention_detached: false,
        model_turn_id: "net-turn".into(),
        status: "completed".into(),
    });
    finish(&run, "completed", None);
    let issued = ticket(&observation).await?;
    let (_, summary) = download(&observation, &issued).await?;
    assert_eq!(summary["usage"]["input_tokens"], 7);
    assert_eq!(summary["usage"]["coverage"]["attempt_count"], 4);
    assert_eq!(summary["usage"]["coverage"]["missing_input_tokens"], 2);
    let raw_reported = summary["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| {
            event["kind"] == "target_attempt_finished"
                && event["payload"]["attempt_id"] == "reported"
        })
        .unwrap();
    assert_eq!(raw_reported["payload"]["usage"]["input_tokens"], 12);
    assert_eq!(raw_reported["payload"]["usage"]["cache_read_tokens"], 5);
    drop(run);
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

/// 批量 `client_tool_result` 事件的 `results[]` 中是否含指定工具结果。
fn tool_result_present(event: &Value, tool_id: &str, is_error: Option<bool>) -> bool {
    event["kind"] == "client_tool_result"
        && event["payload"]["results"]
            .as_array()
            .is_some_and(|results| {
                results.iter().any(|result| {
                    result["tool_id"] == tool_id
                        && is_error.is_none_or(|expected| result["is_error"] == expected)
                })
            })
}

#[tokio::test]
async fn bundle_partial_public_tool_returns_keep_waiting_until_error_result_arrives()
-> anyhow::Result<()> {
    for sibling_status in ["completed", "failed"] {
        let (_directory, pool, observation) = fixture().await?;
        let parent = admit(&observation, "parent", None);
        parent.record(RunEvent::ClientToolHandoff {
            tool_id: "root-call".into(),
            name: "probe".into(),
            input: None,
        });
        finish(&parent, "waiting_client", Some("root-generation"));
        observation.flush().await?;
        let waiting = admit(&observation, "waiting", Some("root-generation"));
        for id in ["a", "b"] {
            waiting.record(RunEvent::ClientToolHandoff {
                tool_id: id.into(),
                name: "probe".into(),
                input: None,
            });
        }
        finish(&waiting, "waiting_client", Some("waiting-generation"));
        observation.flush().await?;
        let sibling = admit(&observation, "sibling", Some("root-generation"));
        sibling.record(RunEvent::ClientToolResult {
            tool_id: "a".into(),
            content: serde_json::json!("first result"),
            is_error: false,
        });
        finish(&sibling, sibling_status, Some("sibling-generation"));
        let partial = ticket(&observation).await?;
        sibling.record(RunEvent::ClientToolResult {
            tool_id: "b".into(),
            content: serde_json::json!("tool failed"),
            is_error: true,
        });
        let returned = ticket(&observation).await?;
        let (_, old) = download(&observation, &partial).await?;
        let (_, new) = download(&observation, &returned).await?;
        assert_eq!(old["status"], "waiting_client");
        assert_eq!(
            new["status"],
            if sibling_status == "completed" {
                "completed"
            } else {
                "interrupted"
            }
        );
        assert!(
            !old["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| tool_result_present(event, "b", None))
        );
        assert!(
            new["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| tool_result_present(event, "b", Some(true)))
        );
        drop((parent, waiting, sibling));
        observation.shutdown().await;
        pool.close().await;
    }
    Ok(())
}

#[tokio::test]
async fn bundle_detached_activity_outlives_child_delivery_at_ticket_watermark() -> anyhow::Result<()>
{
    let (_directory, pool, observation) = fixture().await?;
    let parent = admit(&observation, "parent", None);
    parent.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "turn".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    parent.record(RunEvent::PlatformToolStarted {
        model_turn_id: "turn".into(),
        tool_id: "background".into(),
        name: "probe".into(),
        input: None,
    });
    parent.record(RunEvent::ClientToolHandoff {
        tool_id: "client".into(),
        name: "probe".into(),
        input: None,
    });
    parent.record(RunEvent::ModelTurnFinished {
        retention_detached: false,
        model_turn_id: "turn".into(),
        status: "completed".into(),
    });
    let background = parent.clone();
    finish(&parent, "waiting_client", Some("root-generation"));
    drop(parent);
    observation.flush().await?;
    let child = admit(&observation, "child", Some("root-generation"));
    finish(&child, "completed", Some("child-generation"));
    let active = ticket(&observation).await?;
    background.record(RunEvent::PlatformToolFinished {
        model_turn_id: "turn".into(),
        tool_id: "background".into(),
        status: "completed".into(),
        duration_ms: 1,
        content: None,
        diagnostics: None,
    });
    let finished = ticket(&observation).await?;
    let (old_manifest, old) = download(&observation, &active).await?;
    let (new_manifest, new) = download(&observation, &finished).await?;
    assert_eq!(old_manifest["status"], "running");
    assert_eq!(old["status"], "running");
    assert_eq!(new_manifest["status"], "completed");
    assert_eq!(new["status"], "completed");
    assert!(
        !old["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "platform_tool_finished")
    );
    assert!(
        new["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "platform_tool_finished"
                && event["payload"]["tool_id"] == "background")
    );
    drop((background, child));
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_exports_full_visible_output_and_expands_content_refs() -> anyhow::Result<()> {
    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "visible-run", None);
    let first = format!("first:{}", "a".repeat(6000));
    let second = format!("second:{}", "b".repeat(6000));
    for (turn, answer) in [("turn-1", &first), ("turn-2", &second)] {
        run.record(RunEvent::ModelTurnStarted {
            retention_detached: false,
            model_turn_id: turn.into(),
            route_id: "route".into(),
            route_purpose: None,
            model_display_name: None,
            estimated_input_tokens: None,
        });
        run.record(RunEvent::TargetAttemptStarted {
            model_turn_id: turn.into(),
            attempt_id: format!("{turn}-attempt"),
            target_id: "target".into(),
            backend_kind: crate::db::identity::BackendKind::Provider,
            provider_id: Some("provider".into()),
            provider_name: Some("Provider".into()),
            worker_id: None,
            worker_name: None,
            engine_id: None,
            route_purpose: None,
            upstream_model: "model".into(),
            protocol: "responses".into(),
            upstream_url: "http://127.0.0.1".into(),
            cost_basis: None,
        });
        run.record(RunEvent::ClientVisibleContent {
            text: answer.clone(),
            parts: vec![serde_json::json!({"type": "text", "text": answer})],
            block_id: crate::interaction_observation::types::canonical_item_block_id(
                &format!("{turn}-block"),
                0,
            ),
            item: serde_json::json!({"id": format!("{turn}-block"), "role": "assistant", "content": answer}),
            complete: true,
        });
        run.record(RunEvent::TargetAttemptFinished {
            model_turn_id: turn.into(),
            attempt_id: format!("{turn}-attempt"),
            status: "completed".into(),
            status_code: Some(200),
            error_code: None,
            error: None,
            duration_ms: 10,
            first_token_ms: Some(1),
            usage: None,
            amounts: None,
        });
        run.record(RunEvent::ModelTurnFinished {
            retention_detached: false,
            model_turn_id: turn.into(),
            status: "completed".into(),
        });
    }
    finish(&run, "completed", None);
    let issued = ticket(&observation).await?;
    let (_, summary) = download(&observation, &issued).await?;

    // 摘要给出最近一个可见块的完整正文；旧的截断字段不存在。
    assert_eq!(summary["latest_output_text"], second);
    assert!(summary.get("visible_tail").is_none());
    // 事件里的正文引用已展开为调用方可读的文本。
    let events = summary["events"].as_array().expect("exported events");
    let texts: Vec<&str> = events
        .iter()
        .filter(|event| event["kind"] == "client_visible_content")
        .filter_map(|event| event["payload"]["text"].as_str())
        .collect();
    assert_eq!(texts, vec![first.as_str(), second.as_str()]);
    drop(run);
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_status_completes_when_retried_attempt_folds_into_model_turn_finished()
-> anyhow::Result<()> {
    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "retry-run", None);
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "turn-retry".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn-retry".into(),
        attempt_id: "attempt-1".into(),
        target_id: "target".into(),
        backend_kind: crate::db::identity::BackendKind::Provider,
        provider_id: Some("provider".into()),
        provider_name: Some("Provider".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "responses".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn-retry".into(),
        attempt_id: "attempt-1".into(),
        status: "failed".into(),
        status_code: Some(502),
        error_code: Some("upstream_error".into()),
        error: None,
        duration_ms: 10,
        first_token_ms: None,
        usage: None,
        amounts: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn-retry".into(),
        attempt_id: "attempt-2".into(),
        target_id: "target".into(),
        backend_kind: crate::db::identity::BackendKind::Provider,
        provider_id: Some("provider".into()),
        provider_name: Some("Provider".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "responses".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn-retry".into(),
        attempt_id: "attempt-2".into(),
        status: "completed".into(),
        status_code: Some(200),
        error_code: None,
        error: None,
        duration_ms: 12,
        first_token_ms: Some(2),
        usage: None,
        amounts: None,
    });
    run.record(RunEvent::ModelTurnFinished {
        retention_detached: false,
        model_turn_id: "turn-retry".into(),
        status: "completed".into(),
    });
    finish(&run, "completed", None);
    let issued = ticket(&observation).await?;
    let (manifest, summary) = download(&observation, &issued).await?;

    assert_eq!(manifest["status"], "completed");
    assert_eq!(summary["status"], "completed");
    drop(run);
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}
