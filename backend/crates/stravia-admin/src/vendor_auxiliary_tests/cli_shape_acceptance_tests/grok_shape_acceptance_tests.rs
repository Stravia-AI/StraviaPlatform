use super::*;

fn connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

async fn h2_cursor_bidi_capture_server(
    hostname: &str,
    model: &str,
    text: &str,
) -> anyhow::Result<(LocalTlsServer, tokio::sync::oneshot::Receiver<CapturedH2>)> {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![hostname.to_owned()])?;
    let certificate_der = cert.der().to_vec();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], key)?;
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (capture_tx, capture_rx) = tokio::sync::oneshot::channel();
    let (_request_tx, requests) = mpsc::unbounded_channel();
    let model = model.to_owned();
    let text = text.to_owned();
    let task = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await?;
        let mut record = [0; 5];
        tcp.read_exact(&mut record).await?;
        anyhow::ensure!(record[0] == 22, "expected ClientHello record");
        let len = usize::from(u16::from_be_bytes([record[3], record[4]]));
        anyhow::ensure!((4..=16384).contains(&len), "invalid ClientHello record");
        let mut hello = record.to_vec();
        hello.resize(5 + len, 0);
        tcp.read_exact(&mut hello[5..]).await?;
        let (reader, writer) = tcp.into_split();
        let replay = std::io::Cursor::new(hello.clone()).chain(reader);
        let mut socket = acceptor.accept(tokio::io::join(replay, writer)).await?;
        let mut preface = [0; 24];
        socket.read_exact(&mut preface).await?;
        anyhow::ensure!(
            &preface == b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            "invalid HTTP/2 preface"
        );
        write_h2_frame(&mut socket, 4, 0, 0, &[]).await?;

        let mut settings = Vec::new();
        let mut windows = Vec::new();
        let mut hpack = rama_http_types::proto::h2::hpack::Decoder::new(4096);
        let mut header_blocks: std::collections::HashMap<u32, bytes::BytesMut> =
            std::collections::HashMap::new();
        let mut stream_fields: std::collections::HashMap<u32, Vec<(String, String)>> =
            std::collections::HashMap::new();
        let mut stream_bodies: std::collections::HashMap<u32, Vec<u8>> =
            std::collections::HashMap::new();
        let mut sse_stream: Option<u32> = None;
        let mut sse_fields: Option<Vec<(String, String)>> = None;
        let mut sse_body: Vec<u8> = Vec::new();
        let mut append_count = 0usize;
        let mut first_frame = true;

        loop {
            let mut header = [0; 9];
            if socket.read_exact(&mut header).await.is_err() {
                break;
            }
            let length = (usize::from(header[0]) << 16)
                | (usize::from(header[1]) << 8)
                | usize::from(header[2]);
            anyhow::ensure!(length <= 65536, "oversized HTTP/2 frame");
            let (kind, flags) = (header[3], header[4]);
            let stream = u32::from_be_bytes(header[5..9].try_into()?) & 0x7fff_ffff;
            if first_frame {
                anyhow::ensure!(
                    (kind, flags, stream) == (4, 0, 0),
                    "expected initial SETTINGS"
                );
                first_frame = false;
            }
            let mut payload = vec![0; length];
            socket.read_exact(&mut payload).await?;
            match kind {
                4 if flags & 1 == 0 => {
                    anyhow::ensure!(stream == 0 && length % 6 == 0, "invalid SETTINGS");
                    for setting in payload.as_chunks::<6>().0 {
                        settings.push((
                            u16::from_be_bytes(setting[..2].try_into()?),
                            u32::from_be_bytes(setting[2..].try_into()?),
                        ));
                    }
                    write_h2_frame(&mut socket, 4, 1, 0, &[]).await?;
                }
                4 => {}
                8 => {
                    anyhow::ensure!(length == 4, "invalid WINDOW_UPDATE");
                    if append_count == 0 && sse_stream.is_none() {
                        windows.push((
                            stream,
                            u32::from_be_bytes(payload.as_slice().try_into()?) & 0x7fff_ffff,
                        ));
                    }
                }
                1 | 9 => {
                    let block = header_blocks.entry(stream).or_default();
                    block.extend_from_slice(&payload);
                    if flags & 4 != 0 {
                        let mut raw_block = header_blocks.remove(&stream).unwrap_or_default();
                        let mut decoded = Vec::new();
                        hpack
                            .decode(&mut std::io::Cursor::new(&mut raw_block), |field| {
                                decoded.push((
                                    String::from_utf8_lossy(field.name().as_slice()).into_owned(),
                                    String::from_utf8_lossy(field.value_slice()).into_owned(),
                                ));
                                std::ops::ControlFlow::Continue(())
                            })
                            .map_err(|err| anyhow::anyhow!("decode HPACK: {err:?}"))?;
                        stream_fields.insert(stream, decoded);
                    }
                }
                0 => {
                    stream_bodies
                        .entry(stream)
                        .or_default()
                        .extend_from_slice(&payload);
                    if flags & 1 != 0 {
                        let fields = stream_fields.remove(&stream).unwrap_or_default();
                        let body = stream_bodies.remove(&stream).unwrap_or_default();
                        let path = fields
                            .iter()
                            .find(|(k, _)| k == ":path")
                            .map(|(_, v)| v.as_str())
                            .unwrap_or("");
                        if path == "/aiserver.v1.BidiService/BidiAppend" {
                            append_count += 1;
                            // 200 OK, content-type: application/proto, empty body
                            let mut rh = vec![0x88, 0x0f, 0x10, 17];
                            rh.extend_from_slice(b"application/proto");
                            write_h2_frame(&mut socket, 1, 5, stream, &rh).await?;
                            if append_count == 2
                                && let Some(sid) = sse_stream
                            {
                                let text_part = proto_len(1, text.as_bytes());
                                let stream_resp = proto_len(1, &text_part);
                                let mut inv_resp = proto_len(1, b"inv-1");
                                inv_resp.extend(proto_len(2, &stream_resp));
                                let msg2 = proto_len(3, &inv_resp);

                                let inv_end = proto_len(1, b"inv-1");
                                let msg3 = proto_len(4, &inv_end);

                                let mut out = connect_frame(0x00, &msg2);
                                out.extend(connect_frame(0x00, &msg3));
                                out.extend(connect_frame(0x02, b"{}"));
                                write_h2_frame(&mut socket, 0, 1, sid, &out).await?;
                            }
                            if append_count >= 3 {
                                break;
                            }
                        } else if path == "/aiserver.v1.InferenceService/RunInferenceSSE" {
                            sse_stream = Some(stream);
                            sse_fields = Some(fields);
                            sse_body = body;
                            // 200 OK, content-type: application/connect+proto
                            let mut rh = vec![0x88, 0x0f, 0x10, 25];
                            rh.extend_from_slice(b"application/connect+proto");
                            write_h2_frame(&mut socket, 1, 4, stream, &rh).await?;
                            // Send RunInferenceRunReady (RunInferenceServerMessage.f2)
                            let req_model = proto_len(1, model.as_bytes());
                            let mut run_ready = proto_len(1, &req_model);
                            run_ready.extend(proto_len(17, b"local-fp"));
                            let msg1 = proto_len(2, &run_ready);
                            write_h2_frame(&mut socket, 0, 0, stream, &connect_frame(0x00, &msg1))
                                .await?;
                        }
                    }
                }
                6 if flags & 1 == 0 => {
                    write_h2_frame(&mut socket, 6, 1, 0, &payload).await?;
                }
                _ => {}
            }
        }
        let fields = sse_fields.ok_or_else(|| anyhow::anyhow!("missing RunInferenceSSE stream"))?;
        capture_tx
            .send(CapturedH2 {
                hello,
                fields,
                settings,
                windows,
                body: sse_body,
            })
            .map_err(|_| anyhow::anyhow!("H2 capture receiver dropped"))?;
        Ok(Vec::new())
    });
    Ok((
        LocalTlsServer {
            address,
            certificate_der,
            requests,
            task,
        },
        capture_rx,
    ))
}

#[tokio::test]
async fn grok_real_wasm_inference_matches_interactive_tls_and_http2() -> anyhow::Result<()> {
    let (mut server, mut capture) =
        h2_cursor_bidi_capture_server("api2.cursor.sh", "grok-4.6", "wire accepted").await?;
    let (_directory, gateway) = inference_gateway(&server, "xai-grok").await?;
    let provider = gateway
        .storage
        .providers()
        .create(stravia_core::db::models::CreateProviderRecord {
            name: "Grok wire fixture".into(),
            vendor: Some("xai-grok".into()),
            protocol: "cursor-run-inference-v1".into(),
            base_url: "https://api2.cursor.sh".into(),
            preset_key: None,
            channel: Some("grok".into()),
            models_source: None,
            static_models: None,
            api_key: String::new(),
            adapter_credentials: "{}".into(),
            vendor_options: "{}".into(),
            auth_mode: "oauth".into(),
            rpm_limit: None,
            proxy_mode: "none".into(),
        })
        .await?;
    gateway
        .storage
        .oauth_credentials()
        .upsert(
            &provider.id,
            stravia_core::db::models::UpsertOAuthCredential {
                driver_key: "xai-grok".into(),
                scheme: "Bearer".into(),
                access_token: "local-fixture".into(),
                expires_at: Some("2099-01-01T00:00:00Z".into()),
                meta: Some(json!({"user_id":"local-test"}).to_string()),
                ..Default::default()
            },
        )
        .await?;
    let key = route_key(&gateway, &provider.id, "grok-4.6", "grok-wire").await?;
    let before = chrono::Utc::now().date_naive();
    let response = with_real_time_limit(
        stravia_core::proxy::server::create_router(gateway).oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"grok-wire","input":"reply wire accepted","stream":true})
                        .to_string(),
                ))?,
        ),
    )
    .await??;
    let status = response.status();
    let response_body = to_bytes(response.into_body(), 1024 * 1024).await?;
    if !status.is_success() {
        if let Err(tokio::sync::oneshot::error::TryRecvError::Closed) = capture.try_recv() {
            match with_real_time_limit(&mut server.task).await? {
                Ok(Err(error)) => anyhow::bail!(
                    "{status}: {}; H2 fixture failed: {error:#}",
                    String::from_utf8_lossy(&response_body)
                ),
                Err(error) => anyhow::bail!(
                    "{status}: {}; H2 fixture task failed: {error}",
                    String::from_utf8_lossy(&response_body)
                ),
                Ok(Ok(_)) => {}
            }
        }
        anyhow::bail!("{status}: {}", String::from_utf8_lossy(&response_body));
    }
    assert!(String::from_utf8_lossy(&response_body).contains("wire accepted"));
    let captured = with_real_time_limit(capture).await??;
    let fixture =
        include_str!("../../../../stravia-vendor-grok/tests/fixtures/grok-interactive.json");
    stravia_core::plugin::network::shape::tests::assert_wire_matches_fixture(
        "grok",
        &captured.hello,
        fixture,
        false,
    );
    let expected: Value = serde_json::from_str(fixture)?;
    let settings = expected["h2"]["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frame| frame["type"] == 4 && frame["flags"] == 0)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&captured.settings)?,
        settings["settings"]
    );
    assert!(captured.windows.is_empty(), "{:?}", captured.windows);
    let fields = expected["h2"]["headers"].as_array().unwrap();
    assert_eq!(captured.fields.len(), fields.len(), "{:?}", captured.fields);
    for ((name, value), field) in captured.fields.iter().zip(fields) {
        assert_eq!(name, field["name"].as_str().unwrap());
        match name.as_str() {
            ":path" => assert_eq!(value, "/aiserver.v1.InferenceService/RunInferenceSSE"),
            ":authority" => assert!(value == "api2.cursor.sh" || value == "api2.cursor.sh:443"),
            "authorization" => assert_eq!(value, "Bearer local-fixture"),
            "traceparent" | "backend-traceparent" => {
                let parts: Vec<_> = value.split('-').collect();
                assert_eq!(parts.len(), 4);
                assert_eq!(parts[0], "00");
                assert_eq!(parts[3], "01");
                assert_eq!(parts[1].len(), 32);
                assert_eq!(parts[2].len(), 16);
                assert!(
                    parts[1..3]
                        .iter()
                        .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()))
                );
            }
            "x-cursor-client-version" => {
                // 运行时 UTC 日期，不是历史 TLS 样本的采集日；请求可能跨过午夜。
                let date = chrono::NaiveDate::parse_from_str(value, "cli-%Y.%m.%d-agent-host")?;
                assert!((before..=chrono::Utc::now().date_naive()).contains(&date));
            }
            "x-cursor-client-key" => {
                assert_eq!(value.len(), 64);
                assert!(value.bytes().all(|b| b.is_ascii_hexdigit()));
            }
            "cookie" => assert!(value.is_empty()),
            "x-request-id" | "x-original-request-id" => {
                uuid::Uuid::parse_str(value)?;
            }
            _ => assert_eq!(value, field["value"].as_str().unwrap(), "{name}"),
        }
    }
    // Verify Connect envelope prefix on RunInferenceSSE body
    assert!(captured.body.len() > 5);
    assert_eq!(captured.body[0], 0x00);
    with_real_time_limit(server.task).await???;
    Ok(())
}
