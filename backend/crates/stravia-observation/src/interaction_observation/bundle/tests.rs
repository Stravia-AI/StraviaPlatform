use crate::interaction_observation::*;
use futures::StreamExt;
use serde_json::Value;
use std::io::Cursor;

async fn fixture() -> anyhow::Result<(tempfile::TempDir, sqlx::SqlitePool, InteractionObservation)>
{
    let directory = tempfile::tempdir()?;
    let pool = crate::test_db::migrated_sqlite_pool().await?;
    let observation = InteractionObservation::new(
        Some(pool.clone()),
        None,
        directory.path().to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::test_db::noop_generations(),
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

async fn concurrent_clear_and_claim(
    observation: InteractionObservation,
    peer: InteractionObservation,
) -> anyhow::Result<()> {
    observation
        .observe_ingress(IngressStart {
            id: "claim-rejected".into(),
            method: "POST".into(),
            path: "/responses".into(),
            protocol: "responses".into(),
        })
        .reject(RejectedOutcome {
            stage: "auth".into(),
            code: "denied".into(),
            status_code: 403,
            failure: None,
        });
    let run = admit(&observation, "claim", None);
    finish(&run, "completed", Some("root-generation"));
    let issued = ticket(&observation).await?;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let claim = || {
        let obs = observation.clone();
        let token = issued.download_url.rsplit('/').next().unwrap().to_owned();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            obs.consume_bundle_ticket(&token).await
        })
    };
    let (first, second) = tokio::join!(claim(), claim());
    let (mut archive, denied) = match (first?, second?) {
        (Ok(stream), Err(error)) | (Err(error), Ok(stream)) => (stream, error),
        _ => panic!("exactly one concurrent claim must succeed"),
    };
    assert!(denied.is::<super::TicketUnavailable>());
    let mut bytes = Vec::new();
    while let Some(chunk) = archive.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    assert!(bytes.starts_with(b"PK\x03\x04"));
    let (a, b, c, d) = tokio::try_join!(
        observation.clear_history(),
        peer.clear_history(),
        observation.clear_debug(),
        observation.clear_debug()
    )?;
    assert_eq!(a.deleted_interactions + b.deleted_interactions, 1);
    assert_eq!(a.deleted_rejections + b.deleted_rejections, 1);
    assert!(
        peer.query_rejections(Default::default())
            .await?
            .items
            .is_empty()
    );
    peer.shutdown().await;
    assert_eq!((c.pinned_error_count, d.pinned_error_count), (0, 0));
    assert!(
        observation
            .query_forest(ForestQuery::default())
            .await?
            .roots
            .is_empty()
    );
    observation.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_concurrent_clear_and_claim() -> anyhow::Result<()> {
    let (_dir, pool, observation) = fixture().await?;
    let peer_dir = tempfile::tempdir()?;
    let peer = InteractionObservation::new(
        Some(pool),
        None,
        peer_dir.path().to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::test_db::noop_generations(),
    )
    .await;
    concurrent_clear_and_claim(observation, peer).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated STRAVIA_TEST_POSTGRES_URL"]
async fn postgres_concurrent_clear_and_claim() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (db, pool) = crate::test_db::pg18_fixture(
        &std::env::var("STRAVIA_TEST_POSTGRES_URL")?,
        chrono::Utc::now().timestamp_millis(),
        3,
    )
    .await?;
    let obs = InteractionObservation::new(
        None,
        Some(pool.clone()),
        dir.path().to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::test_db::noop_generations(),
    )
    .await;
    let peer_dir = tempfile::tempdir()?;
    let peer = InteractionObservation::new(
        None,
        Some(pool.clone()),
        peer_dir.path().to_path_buf(),
        crate::history_retention::HistoryRetention::new(1),
        true,
        crate::test_db::noop_generations(),
    )
    .await;
    let result = concurrent_clear_and_claim(obs, peer).await;
    pool.close().await;
    db.cleanup().await?;
    result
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
    download_summary(observation, ticket, "interaction.json").await
}

async fn download_summary(
    observation: &InteractionObservation,
    ticket: &DownloadTicket,
    name: &str,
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
    let summary = serde_json::from_reader(archive.by_name(name)?)?;
    Ok((manifest, summary))
}

fn plugin_checkpoint() -> crate::flight_recorder::DecisionCheckpoint {
    use crate::flight_recorder::{DecisionCheckpoint, RuntimeSnapshot};
    DecisionCheckpoint::RuntimeSnapshot {
        runtime_snapshot: Box::new(RuntimeSnapshot {
            vendor_id: Some("profile".into()),
            plugin_id: Some("package".into()),
            plugin_version: Some("2.1.3".into()),
            plugin_digest: Some("ab".repeat(32)),
            ..RuntimeSnapshot::current()
        }),
    }
}

#[tokio::test]
async fn bundle_historical_watermark_excludes_later_fallback_plugin() -> anyhow::Result<()> {
    use crate::flight_recorder::{DecisionCheckpoint, RuntimeSnapshot};
    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "fallback-run", None);
    observation.flush().await?;
    run.record_checkpoint(plugin_checkpoint());
    let forest = observation.query_forest(ForestQuery::default()).await?;
    let id = forest.roots[0].interactions[0].id.clone();
    let through_a = forest.snapshot_sequence;
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "fallback-turn".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    observation.flush().await?;
    assert!(
        observation
            .query_forest(ForestQuery::default())
            .await?
            .snapshot_sequence
            > through_a
    );
    run.record_checkpoint(DecisionCheckpoint::RuntimeSnapshot {
        runtime_snapshot: Box::new(RuntimeSnapshot {
            plugin_id: Some("fallback".into()),
            plugin_version: Some("3.0.0".into()),
            plugin_digest: Some("cd".repeat(32)),
            ..RuntimeSnapshot::current()
        }),
    });
    finish(&run, "failed", None);
    drop(run);
    observation.flush().await?;
    for (through_sequence, expected, version) in [
        (Some(through_a), "package", "2.1.3"),
        (None, "fallback", "3.0.0"),
    ] {
        let issued = observation
            .issue_bundle_ticket(BundleRequest {
                kind: BundleResourceKind::Interaction,
                resource_id: id.clone(),
                through_sequence,
            })
            .await?;
        let (manifest, summary, _, records) = download_bundle_parts(&observation, &issued).await?;
        assert_eq!(manifest["runtime_snapshot"]["plugin_id"], expected);
        assert_eq!(summary["runtime_snapshot"]["plugin_version"], version);
        let last = records
            .iter()
            .rev()
            .find_map(|record| record["payload"].get("runtime_snapshot"))
            .unwrap();
        assert_eq!(last, &summary["runtime_snapshot"]);
    }
    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_preserves_platform_plugin_and_rejection_without_plugin() -> anyhow::Result<()> {
    use crate::flight_recorder::{OperationSink, PlatformOpHandle, RuntimeSnapshot};
    let (_directory, pool, observation) = fixture().await?;
    let op = PlatformOpHandle::start(
        observation.flight_recorder().clone(),
        "provider_model_sync",
        Some("connection".into()),
        None,
        1,
    );
    op.record_checkpoint(None, None, plugin_checkpoint());
    op.finish_error("failed", "operation failed", None, false)
        .await;
    let ticket = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::PlatformOp,
            resource_id: op.op_id().into(),
            through_sequence: None,
        })
        .await?;
    let (manifest, detail) = download_summary(&observation, &ticket, "platform-error.json").await?;
    assert_eq!(manifest["runtime_snapshot"], detail["runtime_snapshot"]);
    assert_eq!(detail["runtime_snapshot"]["plugin_version"], "2.1.3");
    assert_eq!(detail["runtime_snapshot"]["plugin_digest"], "ab".repeat(32));
    assert_eq!(detail["runtime_snapshot"]["provider_id"], "connection");
    let mut legacy = detail["runtime_snapshot"].clone();
    legacy.as_object_mut().unwrap().remove("plugin_version");
    assert_eq!(
        serde_json::from_value::<RuntimeSnapshot>(legacy)?.plugin_version,
        None
    );

    observation
        .observe_ingress(IngressStart {
            id: "rejection".into(),
            method: "POST".into(),
            path: "/v1/responses".into(),
            protocol: "responses".into(),
        })
        .reject(RejectedOutcome {
            stage: "parse".into(),
            code: "invalid_request".into(),
            status_code: 400,
            failure: None,
        });
    observation.flush().await?;
    let ticket = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::RejectedRequest,
            resource_id: "rejection".into(),
            through_sequence: None,
        })
        .await?;
    let (manifest, summary) =
        download_summary(&observation, &ticket, "rejected-request.json").await?;
    assert_eq!(manifest["runtime_snapshot"], summary["runtime_snapshot"]);
    assert_eq!(
        summary["runtime_snapshot"]["stravia_version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(summary["runtime_snapshot"]["plugin_version"].is_null());
    assert!(summary["runtime_snapshot"]["plugin_digest"].is_null());
    observation.shutdown().await;
    pool.close().await;
    Ok(())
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
        let name = entry.name()?.into_owned();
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
        backend_kind: crate::types::BackendKind::Provider,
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
    // 先让合并终态可见，再补一条修订，之后才分别申请历史与当前票据。
    observation.flush().await?;
    let forest = observation.query_forest(ForestQuery::default()).await?;
    let through = forest.snapshot_sequence;
    let interaction = &forest.roots.first().expect("fixture root").interactions[0];
    run.record(RunEvent::UsageConfirmed {
        model_turn_id: "turn".into(),
        attempt_id: "attempt".into(),
        usage: ConfirmedUsage {
            input_tokens: Some(31),
            ..Default::default()
        },
    });
    finish(&run, "completed", None);
    observation.flush().await?;
    let historical = observation
        .issue_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: interaction.id.clone(),
            through_sequence: Some(through),
        })
        .await?;
    let (_, before) = download(&observation, &historical).await?;
    assert_eq!(before["through_event_sequence"], through);
    assert_eq!(before["usage"]["input_tokens"], 24);
    assert_eq!(before["usage"]["output_tokens"], 7);
    let old = before["events"].as_array().unwrap().last().unwrap();
    assert_eq!(old["kind"], "model_turn_finished");
    assert_eq!(old["payload"]["attempt"]["usage"]["input_tokens"], 30);
    let issued = ticket(&observation).await?;
    let (manifest, summary) = download(&observation, &issued).await?;
    assert_eq!(manifest["through_event_sequence"], issued.through_sequence);
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["usage"]["input_tokens"], 25);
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
    assert!(finished["sequence"].as_i64().unwrap() > through);
    assert_eq!(finished["payload"]["usage"]["input_tokens"], 31);
    assert_eq!(finished["payload"]["attempt"]["usage"]["output_tokens"], 7);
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
            backend_kind: crate::types::BackendKind::Provider,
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
            backend_kind: crate::types::BackendKind::Provider,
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
        backend_kind: crate::types::BackendKind::Provider,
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
        backend_kind: crate::types::BackendKind::Provider,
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

async fn download_bundle_parts(
    observation: &InteractionObservation,
    ticket: &DownloadTicket,
) -> anyhow::Result<(Value, Value, String, Vec<Value>)> {
    use std::io::Read;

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
    let mut readme = String::new();
    archive.by_name("README.txt")?.read_to_string(&mut readme)?;
    let mut records = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if !entry.name()?.ends_with("events.jsonl") {
            continue;
        }
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        for line in text.lines() {
            records.push(serde_json::from_str(line)?);
        }
    }
    Ok((manifest, summary, readme, records))
}

#[tokio::test]
async fn bundle_exports_operation_sink_reconciliation_scoped_checkpoints_and_redaction_contract()
-> anyhow::Result<()> {
    use crate::flight_recorder::{
        DecisionCheckpoint, OperationSink, OperationWireEvent, WireHeaders,
    };

    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "sink-reconciliation-run", None);
    OperationSink::record_checkpoint(
        &run,
        Some("turn-sink".into()),
        Some("att-sink".into()),
        plugin_checkpoint(),
    );
    OperationSink::record_checkpoint(
        &run,
        Some("turn-sink".into()),
        Some("att-sink".into()),
        DecisionCheckpoint::TimingAndHeaders {
            milestones: Vec::new(),
            troubleshooting_headers: vec![(
                "x-cloudaicompanion-trace-id".into(),
                "1c1d3ab2817f271".into(),
            )],
        },
    );
    OperationSink::record_wire(
        &run,
        OperationWireEvent {
            model_turn_id: Some("turn-sink".into()),
            attempt_id: Some("att-sink".into()),
            direction: "upstream_response".into(),
            transport: "http".into(),
            protocol: "google-gemini/generate-content/v1beta".into(),
            message_type: "response_headers".into(),
            status_code: Some(200),
            url: Some("https://daily-cloudcode-pa.googleapis.com".into()),
            headers: WireHeaders::Empty,
            payload_encoding: "json",
            payload: WirePayload::Json(Value::Null),
        },
    );
    OperationSink::record_wire(
        &run,
        OperationWireEvent {
            model_turn_id: Some("turn-sink".into()),
            attempt_id: Some("att-sink".into()),
            direction: "upstream_response".into(),
            transport: "http".into(),
            protocol: "google-gemini/generate-content/v1beta".into(),
            message_type: "body_chunk".into(),
            status_code: None,
            url: None,
            headers: WireHeaders::Empty,
            payload_encoding: "json",
            payload: WirePayload::Bytes(bytes::Bytes::from_static(b"data: {\"ok\":true}\n\n")),
        },
    );
    run.record_debug(|| RunEvent::Wire {
        model_turn_id: None,
        attempt_id: None,
        direction: "platform_to_client".into(),
        transport: "http".into(),
        protocol: "responses".into(),
        message_type: "response_head".into(),
        status_code: Some(200),
        url: None,
        headers: WireHeaders::Empty,
        payload: WirePayload::Json(Value::Null),
    });
    run.record_debug(|| RunEvent::Wire {
        model_turn_id: None,
        attempt_id: None,
        direction: "platform_to_client".into(),
        transport: "http".into(),
        protocol: "responses".into(),
        message_type: "body_chunk".into(),
        status_code: None,
        url: None,
        headers: WireHeaders::Empty,
        payload: WirePayload::Bytes(bytes::Bytes::from_static(b"data: [DONE]\n\n")),
    });
    finish(&run, "completed", Some("sink-gen"));
    drop(run);

    let issued = ticket(&observation).await?;
    let (manifest, summary, readme, records) = download_bundle_parts(&observation, &issued).await?;
    assert_eq!(manifest["stravia_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["runtime_snapshot"], summary["runtime_snapshot"]);
    assert_eq!(
        manifest["runs"][0]["runtime_snapshot"],
        summary["runtime_snapshot"]
    );
    assert_eq!(summary["runtime_snapshot"]["plugin_version"], "2.1.3");
    assert_eq!(
        summary["runtime_snapshot"]["plugin_digest"],
        "ab".repeat(32)
    );
    assert!(
        records
            .iter()
            .any(|record| record["attempt_id"] == "att-sink"
                && record["payload"]["runtime_snapshot"] == summary["runtime_snapshot"])
    );

    assert_eq!(
        manifest["redaction"]["replacement"],
        "<REDACTED:{kind}:len={len}:fp={fp}>"
    );
    assert!(readme.contains("<REDACTED:{kind}:len={len}:fp={fp}>"));
    assert!(!readme.contains("replaced with ***"));

    let scoped_headers = records
        .iter()
        .find(|r| {
            r["layer"] == "checkpoint"
                && r["payload"]["checkpoint"] == "timing_and_headers"
                && r["payload"]["troubleshooting_headers"].is_array()
        })
        .expect("troubleshooting_headers checkpoint");
    assert_eq!(scoped_headers["model_turn_id"], "turn-sink");
    assert_eq!(scoped_headers["attempt_id"], "att-sink");

    let reconciliation = records
        .iter()
        .find(|r| {
            r["layer"] == "checkpoint" && r["payload"]["checkpoint"] == "protocol_and_projection"
        })
        .expect("protocol_and_projection checkpoint")["payload"]["stream_event_reconciliation"]
        .clone();
    assert_eq!(
        reconciliation["upstream_counts"],
        serde_json::json!({"body_chunk": 1, "response_headers": 1})
    );
    assert_eq!(
        reconciliation["client_projected_counts"],
        serde_json::json!({"body_chunk": 1, "response_head": 1})
    );

    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_recovered_request_serves_full_rolling_then_marks_partial_after_sweep()
-> anyhow::Result<()> {
    use crate::flight_recorder::{OperationSink, OperationWireEvent, WireHeaders};

    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "recovered-bundle-run", None);
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "turn-rec".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn-rec".into(),
        attempt_id: "att-fail".into(),
        target_id: "target-1".into(),
        backend_kind: crate::types::BackendKind::Provider,
        provider_id: Some("prov-1".into()),
        provider_name: Some("Prov 1".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "google-gemini/generate-content/v1beta".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    OperationSink::record_wire(
        &run,
        OperationWireEvent {
            model_turn_id: Some("turn-rec".into()),
            attempt_id: Some("att-fail".into()),
            direction: "upstream_response".into(),
            transport: "http".into(),
            protocol: "google-gemini/generate-content/v1beta".into(),
            message_type: "body_chunk".into(),
            status_code: Some(403),
            url: Some("http://127.0.0.1".into()),
            headers: WireHeaders::Empty,
            payload_encoding: "json",
            payload: WirePayload::Bytes(bytes::Bytes::from_static(b"{\"error\":\"held\"}")),
        },
    );
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn-rec".into(),
        attempt_id: "att-fail".into(),
        status: "failed".into(),
        status_code: Some(403),
        error_code: Some("provider_account_held".into()),
        error: None,
        duration_ms: 10,
        first_token_ms: None,
        usage: None,
        amounts: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn-rec".into(),
        attempt_id: "att-ok".into(),
        target_id: "target-2".into(),
        backend_kind: crate::types::BackendKind::Provider,
        provider_id: Some("prov-2".into()),
        provider_name: Some("Prov 2".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "google-gemini/generate-content/v1beta".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    OperationSink::record_wire(
        &run,
        OperationWireEvent {
            model_turn_id: Some("turn-rec".into()),
            attempt_id: Some("att-ok".into()),
            direction: "upstream_response".into(),
            transport: "http".into(),
            protocol: "google-gemini/generate-content/v1beta".into(),
            message_type: "body_chunk".into(),
            status_code: None,
            url: None,
            headers: WireHeaders::Empty,
            payload_encoding: "json",
            payload: WirePayload::Bytes(bytes::Bytes::from_static(b"data: {\"ok\":true}\n\n")),
        },
    );
    run.record_debug(|| RunEvent::Wire {
        model_turn_id: None,
        attempt_id: None,
        direction: "platform_to_client".into(),
        transport: "http".into(),
        protocol: "responses".into(),
        message_type: "body_chunk".into(),
        status_code: None,
        url: None,
        headers: WireHeaders::Empty,
        payload: WirePayload::Bytes(bytes::Bytes::from_static(b"data: {\"type\":\"done\"}\n\n")),
    });
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn-rec".into(),
        attempt_id: "att-ok".into(),
        status: "completed".into(),
        status_code: Some(200),
        error_code: None,
        error: None,
        duration_ms: 15,
        first_token_ms: Some(5),
        usage: None,
        amounts: None,
    });
    run.record(RunEvent::ModelTurnFinished {
        retention_detached: false,
        model_turn_id: "turn-rec".into(),
        status: "completed".into(),
    });
    finish(&run, "completed", Some("rec-gen"));
    // RunObserver 在 Drop 时才发送 WriterCommand::Finalize 触发 trace.finish() 与 RecoveredRequest 固化。
    drop(run);

    // 1. Rolling 窗口内导出：保留完整 attempt 2 上游响应与客户端 body_chunk，completeness 为 complete。
    let live_ticket = ticket(&observation).await?;
    let (live_manifest, _, _, live_records) =
        download_bundle_parts(&observation, &live_ticket).await?;
    assert_eq!(live_manifest["completeness"], "complete");
    assert_eq!(live_manifest["runs"][0]["capture_status"], "complete");
    assert_eq!(live_manifest["runs"][0]["reasons"], serde_json::json!([]));
    assert!(live_records.iter().any(|r| r["attempt_id"] == "att-fail"));
    assert!(live_records.iter().any(|r| r["attempt_id"] == "att-ok"));
    assert!(
        live_records.iter().any(|r| {
            r["direction"] == "platform_to_client" && r["message_type"] == "body_chunk"
        })
    );

    // 2. Rolling 窗口淘汰后导出：回退至裁剪版 Pinned 副本，如实标为 partial + recovered_attempt_trimmed。
    let future_ms = chrono::Utc::now().timestamp_millis() + 3 * 60 * 60 * 1000;
    let removed = observation
        .inner
        .flight_recorder
        .sweep_rolling(future_ms)
        .await?;
    assert!(removed >= 1);
    let trimmed_ticket = ticket(&observation).await?;
    let (trimmed_manifest, _, _, trimmed_records) =
        download_bundle_parts(&observation, &trimmed_ticket).await?;
    assert_eq!(trimmed_manifest["completeness"], "partial");
    assert_eq!(trimmed_manifest["runs"][0]["capture_status"], "partial");
    assert_eq!(
        trimmed_manifest["runs"][0]["reasons"],
        serde_json::json!(["recovered_attempt_trimmed"])
    );
    assert!(
        trimmed_records
            .iter()
            .any(|r| r["attempt_id"] == "att-fail")
    );
    assert!(!trimmed_records.iter().any(|r| r["attempt_id"] == "att-ok"));
    assert!(
        !trimmed_records.iter().any(|r| {
            r["direction"] == "platform_to_client" && r["message_type"] == "body_chunk"
        })
    );

    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn interrupted_observer_dropped_with_aborted_attempt_is_not_promoted_as_recovered()
-> anyhow::Result<()> {
    let (directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "observer-dropped-aborted-run", None);
    run.record(RunEvent::ModelTurnStarted {
        retention_detached: false,
        model_turn_id: "turn-drop".into(),
        route_id: "route".into(),
        route_purpose: None,
        model_display_name: None,
        estimated_input_tokens: None,
    });
    run.record(RunEvent::TargetAttemptStarted {
        model_turn_id: "turn-drop".into(),
        attempt_id: "att-aborted".into(),
        target_id: "target-1".into(),
        backend_kind: crate::types::BackendKind::Provider,
        provider_id: Some("prov-1".into()),
        provider_name: Some("Prov 1".into()),
        worker_id: None,
        worker_name: None,
        engine_id: None,
        route_purpose: None,
        upstream_model: "model".into(),
        protocol: "google-gemini/generate-content/v1beta".into(),
        upstream_url: "http://127.0.0.1".into(),
        cost_basis: None,
    });
    run.record(RunEvent::TargetAttemptFinished {
        model_turn_id: "turn-drop".into(),
        attempt_id: "att-aborted".into(),
        status: "failed".into(),
        status_code: None,
        error_code: Some("attempt_aborted".into()),
        error: None,
        duration_ms: 10,
        first_token_ms: None,
        usage: None,
        amounts: None,
    });
    // 模拟客户端在首字节前断开：未调用 finish() 即 Drop，触发 interrupted / observer_dropped。
    drop(run);
    observation.flush().await?;

    let manifests_dir = directory
        .path()
        .join("observation-debug")
        .join("pinned")
        .join("manifests");
    let pinned_count = std::fs::read_dir(&manifests_dir)?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count();
    assert_eq!(
        pinned_count, 0,
        "interrupted observer_dropped run must not be promoted as RecoveredRequest"
    );

    observation.shutdown().await;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn bundle_exports_prefix_diagnostics_checkpoint_without_plaintext_leakage()
-> anyhow::Result<()> {
    use crate::flight_recorder::{DecisionCheckpoint, OperationSink};

    let (_directory, pool, observation) = fixture().await?;
    let run = admit(&observation, "prefix-diag-run", None);
    let sentinel_prompt = "TOP_SECRET_USER_PROMPT_MUST_NOT_APPEAR_IN_PREFIX_DIAGNOSTICS";
    OperationSink::record_checkpoint(
        &run,
        Some("turn-pd-1".into()),
        Some("att-pd-1".into()),
        DecisionCheckpoint::PrefixDiagnostics {
            controls_hash_prefix: "a1b2c3d4e5f60708".into(),
            total_items: 6,
            matched_prefix_units: Some(8),
            total_units: 10,
            divergence_item_index: Some(4),
            affinity_source: Some("prefix_cache".into()),
            trajectory_epoch: 1,
            provider_switched: true,
            protected_reasoning_stripped_count: 2,
            mid_conv_system_downgraded_count: Some(1),
            configuration_updates_removed_count: 1,
            inline_boundary_preserved: true,
            continuation_trimmed_items: 0,
        },
    );
    finish(&run, "completed", Some("prefix-diag-gen"));
    drop(run);

    let issued = ticket(&observation).await?;
    let (manifest, _summary, _readme, records) =
        download_bundle_parts(&observation, &issued).await?;
    assert_eq!(manifest["schema_version"], 1);

    let prefix_diag_records: Vec<&Value> = records
        .iter()
        .filter(|record| {
            record["layer"] == "checkpoint"
                && record["payload"]["checkpoint"] == "prefix_diagnostics"
        })
        .collect();
    assert_eq!(
        prefix_diag_records.len(),
        1,
        "bundle must export PrefixDiagnostics checkpoint in events.jsonl"
    );
    assert_eq!(prefix_diag_records[0]["model_turn_id"], "turn-pd-1");
    assert_eq!(prefix_diag_records[0]["attempt_id"], "att-pd-1");
    let cp = &prefix_diag_records[0]["payload"];
    assert_eq!(cp["controls_hash_prefix"], "a1b2c3d4e5f60708");
    assert_eq!(cp["total_items"], 6);
    assert_eq!(cp["matched_prefix_units"], 8);
    assert_eq!(cp["total_units"], 10);
    assert_eq!(cp["divergence_item_index"], 4);
    assert_eq!(cp["affinity_source"], "prefix_cache");
    assert_eq!(cp["trajectory_epoch"], 1);
    assert_eq!(cp["provider_switched"], true);
    assert_eq!(cp["protected_reasoning_stripped_count"], 2);
    assert_eq!(cp["mid_conv_system_downgraded_count"], 1);
    assert_eq!(cp["configuration_updates_removed_count"], 1);
    assert_eq!(cp["inline_boundary_preserved"], true);
    assert_eq!(cp["continuation_trimmed_items"], 0);
    assert!(
        !cp.to_string().contains(sentinel_prompt),
        "PrefixDiagnostics checkpoint must never leak prompt plaintext"
    );

    // 详情查询必须通过 RunDetail.prefix_diagnostics 真实投影 FlightRecorder 中的检查点。
    let forest = observation.query_forest(ForestQuery::default()).await?;
    let interaction_id = forest
        .roots
        .first()
        .and_then(|root| root.interactions.first())
        .expect("fixture interaction must exist")
        .id
        .clone();
    let detail = observation
        .get_interaction(&interaction_id, ForestQuery::default())
        .await?
        .expect("interaction detail must exist");
    assert_eq!(detail.runs.len(), 1);
    assert_eq!(detail.runs[0].prefix_diagnostics.len(), 1);
    assert_eq!(
        serde_json::to_value(&detail.runs[0].prefix_diagnostics[0])?,
        *cp
    );

    // 清理 FlightRecorder trace 后详情查询必须 fail-open 返回空列表而不报错。
    observation.clear_debug().await?;
    let after_clear = observation
        .get_interaction(&interaction_id, ForestQuery::default())
        .await?
        .expect("interaction detail remains readable without trace");
    assert_eq!(after_clear.runs.len(), 1);
    assert!(after_clear.runs[0].prefix_diagnostics.is_empty());

    observation.shutdown().await;
    pool.close().await;
    Ok(())
}
