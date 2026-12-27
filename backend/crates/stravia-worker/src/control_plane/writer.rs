use super::*;

pub(super) async fn send_shutdown_going_away(sink: &mut dyn ControlFrameSink) {
    let close = ControlCloseFrame {
        code: 1001,
        reason: truncate_close_reason(SHUTDOWN_GOING_AWAY_REASON),
    };
    let frame_msg = PlatformToWorkerMessage::ServerGoingAway(ServerGoingAway {
        reconnect_after_ms: SHUTDOWN_GOING_AWAY_RECONNECT_AFTER_MS,
        reason: Some(SHUTDOWN_GOING_AWAY_REASON.to_owned()),
    });
    let encoded = encode_platform_message(&frame_msg).ok();
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        if let Some(text) = encoded {
            let _ = sink.send(ControlFrame::Text(text)).await;
        }
        let _ = sink.close(Some(close)).await;
    })
    .await;
}

pub(super) async fn run_writer(
    mut sink: Box<dyn ControlFrameSink>,
    mut outbound: mpsc::Receiver<OutboundCommand>,
    mut close_rx: watch::Receiver<Option<(u16, String)>>,
    shutdown: stravia_runtime_contract::CancellationToken,
) -> LoopExitReason {
    let signal = loop {
        if shutdown.is_cancelled() {
            break None;
        }
        let cmd = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break None,
            signal = recv_close_signal(&mut close_rx) => break Some(signal),
            cmd = outbound.recv() => cmd,
        };
        let frame = match cmd {
            Some(OutboundCommand::Frame(text)) => ControlFrame::Text(text),
            Some(OutboundCommand::Ping(payload)) => ControlFrame::Ping(payload),
            Some(OutboundCommand::Pong(payload)) => ControlFrame::Pong(payload),
            Some(OutboundCommand::SendAndClose { text, close, done }) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), async {
                    let _ = sink.send(ControlFrame::Text(text)).await;
                    let _ = sink.close(Some(close)).await;
                })
                .await;
                let _ = done.send(());
                return LoopExitReason::GracefulPlatformClose;
            }
            None => return LoopExitReason::IoError,
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break None,
            signal = recv_close_signal(&mut close_rx) => break Some(signal),
            res = sink.send(frame) => if res.is_err() {
                return LoopExitReason::IoError;
            },
        }
    };
    let Some((code, reason)) = signal else {
        send_shutdown_going_away(&mut *sink).await;
        return LoopExitReason::GracefulPlatformClose;
    };
    let close = ControlCloseFrame {
        code,
        reason: truncate_close_reason(&reason),
    };
    let _ = tokio::time::timeout(Duration::from_millis(200), sink.close(Some(close))).await;
    LoopExitReason::CloseSignaled
}

pub(super) fn check_writer_join(
    result: Result<LoopExitReason, tokio::task::JoinError>,
    aborted: bool,
    worker_id: &str,
    conn_id: u64,
) -> LoopExitReason {
    result.unwrap_or_else(|error| {
        if !aborted || !error.is_cancelled() {
            tracing::warn!(worker_id, conn_id, task_id = %error.id(), panicked = error.is_panic(), "worker control writer join failed");
        }
        LoopExitReason::IoError
    })
}

pub(super) async fn finish_writer(
    mut writer: tokio::task::JoinHandle<LoopExitReason>,
    exit: LoopExitReason,
    state: &parking_lot::RwLock<RegistryState>,
    worker_id: &str,
    conn_id: u64,
) {
    let signal = match exit {
        LoopExitReason::IoError => {
            writer.abort();
            check_writer_join(writer.await, true, worker_id, conn_id);
            return;
        }
        LoopExitReason::ProtocolViolation { code, reason } => Some((code, reason)),
        LoopExitReason::HeartbeatTimeout => Some((1001, "heartbeat inactivity timeout".to_owned())),
        LoopExitReason::ClientClosed => Some((1000, "peer closed".to_owned())),
        LoopExitReason::CloseSignaled | LoopExitReason::GracefulPlatformClose => None,
    };
    if let Some(signal) = signal
        && let Some(tx) = close_signal_sender_for_loop(state, worker_id, conn_id)
    {
        let _ = tx.send(Some(signal));
    }
    match tokio::time::timeout(Duration::from_millis(300), &mut writer).await {
        Ok(result) => check_writer_join(result, false, worker_id, conn_id),
        Err(_) => {
            writer.abort();
            check_writer_join(writer.await, true, worker_id, conn_id)
        }
    };
}

async fn recv_close_signal(rx: &mut watch::Receiver<Option<(u16, String)>>) -> (u16, String) {
    loop {
        if let Some(sig) = rx.borrow_and_update().clone() {
            return sig;
        }
        if rx.changed().await.is_err() {
            if let Some(sig) = rx.borrow_and_update().clone() {
                return sig;
            }
            std::future::pending::<()>().await;
        }
    }
}

pub(super) fn close_signal_tx_clone_for_loop(
    state: &parking_lot::RwLock<RegistryState>,
    worker_id: &str,
    conn_id: u64,
) -> Option<mpsc::Sender<OutboundCommand>> {
    state
        .read()
        .workers
        .get(worker_id)
        .and_then(|s| s.active_conn.as_ref())
        .filter(|c| c.conn_id == conn_id)
        .map(|c| c.outbound_tx.clone())
}

fn close_signal_sender_for_loop(
    state: &parking_lot::RwLock<RegistryState>,
    worker_id: &str,
    conn_id: u64,
) -> Option<watch::Sender<Option<(u16, String)>>> {
    state
        .read()
        .workers
        .get(worker_id)
        .and_then(|s| s.active_conn.as_ref())
        .filter(|c| c.conn_id == conn_id)
        .map(|c| c.close_signal_tx.clone())
}

pub(super) fn truncate_close_reason(reason: &str) -> String {
    if reason.len() <= MAX_WS_CLOSE_REASON_BYTES {
        return reason.to_owned();
    }
    let mut end = MAX_WS_CLOSE_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    reason[..end].to_owned()
}

#[cfg(test)]
mod writer_tests {
    use super::*;
    use stravia_runtime_contract::CancellationToken;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn shutdown_preempts_close_and_blocked_send() {
        for cmd in [
            OutboundCommand::Frame("blocked".into()),
            OutboundCommand::Ping(Bytes::new()),
            OutboundCommand::Pong(Bytes::new()),
        ] {
            let (mut stream, mut peer) = WorkerControlStream::duplex(1);
            let filler = ControlFrame::Binary(Bytes::new());
            stream.sink.send(filler.clone()).await.unwrap();
            let (tx, rx) = mpsc::channel(1);
            tx.send(cmd).await.unwrap();
            let (close_tx, close_rx) = watch::channel(None);
            let shutdown = CancellationToken::new();
            let writer = run_writer(stream.sink, rx, close_rx, shutdown.clone());
            tokio::pin!(writer);
            assert!(futures::poll!(&mut writer).is_pending());
            assert_eq!(tx.capacity(), 1);
            close_tx.send(Some((1000, "peer closed".into()))).unwrap();
            shutdown.cancel();
            assert_eq!(peer.source.recv().await.unwrap(), Some(filler));
            let (exit, ()) = tokio::join!(writer, async {
                assert!(
                    matches!(peer.source.recv().await.unwrap(), Some(ControlFrame::Text(text)) if text.contains(SHUTDOWN_GOING_AWAY_REASON))
                );
                assert!(
                    matches!(peer.source.recv().await.unwrap(), Some(ControlFrame::Close(Some(close))) if close.code == 1001)
                );
            });
            assert!(matches!(exit, LoopExitReason::GracefulPlatformClose));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn peer_close_only_signals_matching_connection() {
        let mut slot = WorkerSlotState::new(&WorkerRecord {
            id: "worker".into(),
            deployment_mode: DeploymentMode::Remote,
            name: String::new(),
            notes: String::new(),
            tags: vec![],
            admin_state: WorkerAdminState::Active,
            node_policy: Default::default(),
            cost_config_json: None,
            hardware_snapshot: None,
            runtime_snapshot: None,
            last_seen_at: None,
            created_at: 0,
            updated_at: 0,
        });
        let (outbound_tx, rx) = mpsc::channel(1);
        let (close_signal_tx, close_rx) = watch::channel(None);
        slot.active_conn = Some(ActiveConnectionHandle {
            conn_id: 2,
            paused: false,
            runtime_id: RuntimeId::new("rt"),
            outbound_tx,
            close_signal_tx,
        });
        let state = parking_lot::RwLock::new(RegistryState::default());
        state.write().workers.insert("worker".into(), slot);
        let (stream, mut peer) = WorkerControlStream::duplex(1);
        let writer = tokio::spawn(run_writer(
            stream.sink,
            rx,
            close_rx,
            CancellationToken::new(),
        ));
        let old = tokio::spawn(std::future::pending());
        let old_handle = old.abort_handle();
        let start = Instant::now();
        finish_writer(old, LoopExitReason::ClientClosed, &state, "worker", 1).await;
        assert!(old_handle.is_finished());
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        assert!(!writer.is_finished());
        finish_writer(writer, LoopExitReason::ClientClosed, &state, "worker", 2).await;
        assert_eq!(
            peer.source.recv().await.unwrap(),
            Some(ControlFrame::Close(Some(ControlCloseFrame {
                code: 1000,
                reason: "peer closed".into()
            })))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_close_times_out_before_reader_abort() {
        let (mut stream, _peer) = WorkerControlStream::duplex(1);
        stream
            .sink
            .send(ControlFrame::Ping(Bytes::new()))
            .await
            .unwrap();
        let (_tx, rx) = mpsc::channel(1);
        let (_close_tx, close_rx) =
            watch::channel(Some((1001, "heartbeat inactivity timeout".into())));
        let start = Instant::now();
        let exit = run_writer(stream.sink, rx, close_rx, CancellationToken::new()).await;
        assert!(matches!(exit, LoopExitReason::CloseSignaled));
        assert_eq!(start.elapsed(), Duration::from_millis(200));
    }
}
