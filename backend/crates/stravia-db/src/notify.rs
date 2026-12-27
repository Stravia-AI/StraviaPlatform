//! 基于独立 `PgListener` 长连接的 PostgreSQL `LISTEN/NOTIFY` 广播中心。
//!
//! 关键工程约束：
//! - 强制走 `effective_listen_url()`（绕过 PgBouncer `transaction` 池），不占用业务连接池；
//! - 关闭 `PgListener::eager_reconnect(false)`，并将全部重连逻辑移出 `tokio::select!`：
//!   只要连接断开或遇到任意错误（含 `57P01` 后端终结 / `57P03` / `PoolTimedOut`），立即释放旧连接、
//!   发出 [`PgNotifySignal::Disconnected`]，再以 `100ms -> 5s` 指数退避重建全新 `PgListener`、
//!   重订阅全部已注册频道，并发出 [`PgNotifySignal::Reconnected`]；
//! - 统一 `listen()` 返回 [`ListenStatus`]：健康连通时返回 [`ListenStatus::Active`]；若处于重连期或
//!   本次 `LISTEN` 触发断链重连，频道仍持久登记到订阅表并返回 [`ListenStatus::QueuedForReconnect`]
//!   （待重连后自动补发 `LISTEN` 并广播 [`PgNotifySignal::Reconnected`]），仅在频道非法或 Hub 已关闭时返回 `Err`；
//! - 停机路径先主动释放 `events_tx` 关闭广播通道（防止订阅者等待连接关闭时挂死），并对
//!   `ConnectedListener::close` 施加短超时（防止 TCP 黑洞卡死停机）。

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::config::{redact_url, validate_pg_url};
use crate::extension_tx::map_sqlx_error;

const DEFAULT_BROADCAST_CAPACITY: usize = 256;
const DEFAULT_LISTEN_APP_NAME: &str = "stravia-listen";
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
const LISTEN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const LISTEN_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_LISTENER_TIMEOUT: Duration = Duration::from_secs(2);

/// [`PgNotifyHub::listen`] 的频道订阅生效状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenStatus {
    /// 监听连接当前健康，已在服务端完成 `LISTEN` 并即时生效。
    Active,
    /// 监听连接正在断链重连中；频道已可靠登记至本地订阅表，将在重连恢复时自动执行 `LISTEN`
    /// 并广播 [`PgNotifySignal::Reconnected`]（调用方在此之前应维持短 TTL 兜底，勿误判为已即时生效或已丢弃）。
    QueuedForReconnect,
}

/// 单条 PostgreSQL `NOTIFY` 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgNotifyEvent {
    pub channel: String,
    pub payload: String,
}

/// 广播给订阅者的通知信号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgNotifySignal {
    /// 收到指定频道的实时通知载荷。
    Message(PgNotifyEvent),
    /// 监听连接已断开（订阅方可立即收缩缓存 TTL，等待自动重连恢复）。
    Disconnected,
    /// 监听连接已重建并重新订阅所有频道（订阅者应执行一次全量/增量兜底刷新以防漏事件）。
    Reconnected,
}

enum ListenerCommand {
    Listen {
        channel: String,
        reply: oneshot::Sender<Result<ListenStatus, DbError>>,
    },
    Unlisten {
        channel: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
}

struct ConnectedListener {
    pool: PgPool,
    listener: PgListener,
}

impl ConnectedListener {
    async fn close(self) {
        drop(self.listener);
        close_pool_bounded(self.pool, "connected_listener_close").await;
    }
}

async fn close_pool_bounded(pool: PgPool, context: &'static str) {
    if tokio::time::timeout(CLOSE_LISTENER_TIMEOUT, pool.close())
        .await
        .is_err()
    {
        tracing::warn!(
            context,
            timeout_ms = CLOSE_LISTENER_TIMEOUT.as_millis() as u64,
            "pg notify hub timed out closing listener pool; detaching to avoid blocking shutdown"
        );
    }
}

enum ListenerIoOutcome {
    Ok,
    Failed(DbError),
    Shutdown,
}

async fn run_listener_io<F, T>(shutdown_rx: &mut watch::Receiver<bool>, fut: F) -> ListenerIoOutcome
where
    F: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    if *shutdown_rx.borrow() {
        return ListenerIoOutcome::Shutdown;
    }
    let timed = tokio::time::timeout(LISTEN_CMD_TIMEOUT, fut);
    tokio::pin!(timed);
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return ListenerIoOutcome::Shutdown;
                }
            }
            res = &mut timed => {
                return match res {
                    Ok(Ok(_)) => ListenerIoOutcome::Ok,
                    Ok(Err(err)) => ListenerIoOutcome::Failed(map_sqlx_error(err)),
                    Err(_) => ListenerIoOutcome::Failed(DbError::Connection(format!(
                        "pg notify listener command timed out after {}ms",
                        LISTEN_CMD_TIMEOUT.as_millis()
                    ))),
                };
            }
        }
    }
}

/// 单连接复用的 PostgreSQL `LISTEN/NOTIFY` Hub。
pub struct PgNotifyHub {
    cmd_tx: mpsc::Sender<ListenerCommand>,
    events_slot: Arc<Mutex<Option<broadcast::Sender<PgNotifySignal>>>>,
    shutdown_tx: watch::Sender<bool>,
    healthy: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl PgNotifyHub {
    /// 使用专用监听 URL（如 `config.effective_listen_url()`）建立独立 `PgListener` 连接并启动后台循环。
    pub async fn connect(listen_url: &str) -> Result<Self, DbError> {
        Self::connect_with_app_name(listen_url, DEFAULT_LISTEN_APP_NAME).await
    }

    /// 使用专用监听 URL 并透传 `application_name`（便于在 `pg_stat_activity` 识别监听长连接）。
    pub async fn connect_with_app_name(
        listen_url: &str,
        application_name: &str,
    ) -> Result<Self, DbError> {
        validate_pg_url("listen_url", listen_url)?;
        let app_name = if application_name.trim().is_empty() {
            DEFAULT_LISTEN_APP_NAME
        } else {
            application_name.trim()
        };
        let connect_options = PgConnectOptions::from_str(listen_url.trim())
            .map_err(|err| DbError::Connection(format!("invalid listen_url options: {err}")))?
            .application_name(app_name);

        let initial = connect_fresh_listener(&connect_options, &BTreeSet::new()).await?;

        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (events_tx, _) = broadcast::channel(DEFAULT_BROADCAST_CAPACITY);
        let events_slot = Arc::new(Mutex::new(Some(events_tx)));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let healthy = Arc::new(AtomicBool::new(true));

        let redacted_url = redact_url(listen_url);
        let task_events = Arc::clone(&events_slot);
        let task_healthy = Arc::clone(&healthy);
        let task = tokio::spawn(run_listener_loop(
            connect_options,
            redacted_url,
            initial,
            cmd_rx,
            task_events,
            shutdown_rx,
            task_healthy,
        ));

        Ok(Self {
            cmd_tx,
            events_slot,
            shutdown_tx,
            healthy,
            task,
        })
    }

    /// 返回当前监听连接是否健康连通（断链退避重连期间为 `false`）。
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// 订阅通知事件流（支持多消费者独立接收；若 Hub 已关闭，返回的接收端立即感知关闭）。
    pub fn subscribe(&self) -> broadcast::Receiver<PgNotifySignal> {
        let guard = self
            .events_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.as_ref() {
            tx.subscribe()
        } else {
            let (tx, rx) = broadcast::channel(1);
            drop(tx);
            rx
        }
    }

    /// 注册监听指定频道。
    ///
    /// 返回语义：
    /// - `Ok(ListenStatus::Active)`：监听连接当前健康，服务端已完成 `LISTEN`；
    /// - `Ok(ListenStatus::QueuedForReconnect)`：监听连接处于重连退避期或刚发生断链，
    ///   频道已登记至订阅表，将在重连恢复时自动执行 `LISTEN` 并广播 [`PgNotifySignal::Reconnected`]；
    /// - `Err(_)`：频道名称非法或 Hub 已经关闭停机。
    pub async fn listen(&self, channel: &str) -> Result<ListenStatus, DbError> {
        validate_channel_name(channel)?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::Listen {
                channel: channel.to_owned(),
                reply,
            })
            .await
            .map_err(|_| DbError::Connection("notify hub listener task has stopped".to_owned()))?;
        rx.await
            .map_err(|_| DbError::Connection("notify hub dropped listen reply".to_owned()))?
    }

    /// 取消监听指定频道（重连态下同样从订阅表移除，重连恢复后不再重新订阅）。
    pub async fn unlisten(&self, channel: &str) -> Result<(), DbError> {
        validate_channel_name(channel)?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ListenerCommand::Unlisten {
                channel: channel.to_owned(),
                reply,
            })
            .await
            .map_err(|_| DbError::Connection("notify hub listener task has stopped".to_owned()))?;
        rx.await
            .map_err(|_| DbError::Connection("notify hub dropped unlisten reply".to_owned()))?
    }

    /// 通过给定连接池发送 `pg_notify($1, $2)`（推荐在写事务提交前调用，避免未提交通知提前发出）。
    pub async fn notify(pool: &PgPool, channel: &str, payload: &str) -> Result<(), DbError> {
        validate_channel_name(channel)?;
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(channel)
            .bind(payload)
            .execute(pool)
            .await
            .map_err(map_sqlx_error)?;
        Ok(())
    }

    /// 优雅停止后台监听任务并关闭监听连接。
    ///
    /// 先主动释放 `events_tx` 关闭广播通道，让所有订阅者立即感知 `RecvError::Closed`
    /// 而不受底层连接关闭超时阻塞；再唤醒后台任务在有界超时内关闭连接。
    pub async fn shutdown(self) {
        self.healthy.store(false, Ordering::Release);
        close_broadcast_channel(&self.events_slot);
        let _ = self.shutdown_tx.send(true);
        if let Err(err) = self.task.await {
            tracing::warn!(%err, "pg notify hub listener task exited with join error");
        }
    }
}

async fn connect_fresh_listener(
    connect_options: &PgConnectOptions,
    channels: &BTreeSet<String>,
) -> Result<ConnectedListener, DbError> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .max_lifetime(None)
        .idle_timeout(None)
        .acquire_timeout(LISTEN_CONNECT_TIMEOUT)
        .connect_with(connect_options.clone())
        .await
        .map_err(map_sqlx_error)?;

    let mut listener =
        match tokio::time::timeout(LISTEN_CONNECT_TIMEOUT, PgListener::connect_with(&pool)).await {
            Ok(Ok(l)) => l,
            Ok(Err(err)) => {
                close_pool_bounded(pool, "connect_listener_error").await;
                return Err(map_sqlx_error(err));
            }
            Err(_) => {
                close_pool_bounded(pool, "connect_listener_timeout").await;
                return Err(DbError::Connection(format!(
                    "pg notify listener connect timed out after {}ms",
                    LISTEN_CONNECT_TIMEOUT.as_millis()
                )));
            }
        };
    // 禁用 sqlx 内置自动重连，避免在 select! 取消时损坏 buffer_tx 或吞掉 Reconnected 语义。
    listener.eager_reconnect(false);

    if !channels.is_empty() {
        let listen_res = tokio::time::timeout(
            LISTEN_CMD_TIMEOUT,
            listener.listen_all(channels.iter().map(String::as_str)),
        )
        .await;
        match listen_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                drop(listener);
                close_pool_bounded(pool, "connect_listen_all_error").await;
                return Err(map_sqlx_error(err));
            }
            Err(_) => {
                drop(listener);
                close_pool_bounded(pool, "connect_listen_all_timeout").await;
                return Err(DbError::Connection(format!(
                    "pg notify listen_all timed out after {}ms",
                    LISTEN_CMD_TIMEOUT.as_millis()
                )));
            }
        }
    }

    Ok(ConnectedListener { pool, listener })
}

fn emit_signal(
    events_slot: &Arc<Mutex<Option<broadcast::Sender<PgNotifySignal>>>>,
    signal: PgNotifySignal,
) {
    let guard = events_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(tx) = guard.as_ref() {
        let _ = tx.send(signal);
    }
}

fn close_broadcast_channel(events_slot: &Arc<Mutex<Option<broadcast::Sender<PgNotifySignal>>>>) {
    let mut guard = events_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = guard.take();
}

async fn run_listener_loop(
    connect_options: PgConnectOptions,
    redacted_url: String,
    initial: ConnectedListener,
    mut cmd_rx: mpsc::Receiver<ListenerCommand>,
    events_slot: Arc<Mutex<Option<broadcast::Sender<PgNotifySignal>>>>,
    mut shutdown_rx: watch::Receiver<bool>,
    healthy: Arc<AtomicBool>,
) {
    let mut active = Some(initial);
    let mut channels = BTreeSet::<String>::new();
    let mut backoff = INITIAL_RECONNECT_BACKOFF;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if let Some(mut conn) = active.take() {
            let mut disconnected_announced = false;
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            healthy.store(false, Ordering::Release);
                            close_broadcast_channel(&events_slot);
                            conn.close().await;
                            return;
                        }
                    }
                    maybe_cmd = cmd_rx.recv() => {
                        let Some(cmd) = maybe_cmd else {
                            healthy.store(false, Ordering::Release);
                            close_broadcast_channel(&events_slot);
                            conn.close().await;
                            return;
                        };
                        match cmd {
                            ListenerCommand::Listen { channel, reply } => {
                                if channels.contains(&channel) {
                                    let _ = reply.send(Ok(ListenStatus::Active));
                                    continue;
                                }
                                match run_listener_io(&mut shutdown_rx, conn.listener.listen(&channel)).await {
                                    ListenerIoOutcome::Ok => {
                                        channels.insert(channel);
                                        let _ = reply.send(Ok(ListenStatus::Active));
                                    }
                                    ListenerIoOutcome::Failed(mapped) => {
                                        tracing::warn!(
                                            url = %redacted_url,
                                            channel = %channel,
                                            error = %mapped,
                                            "pg notify hub LISTEN failed or timed out; queuing channel and scheduling reconnect"
                                        );
                                        channels.insert(channel);
                                        healthy.store(false, Ordering::Release);
                                        emit_signal(&events_slot, PgNotifySignal::Disconnected);
                                        disconnected_announced = true;
                                        let _ = reply.send(Ok(ListenStatus::QueuedForReconnect));
                                        break;
                                    }
                                    ListenerIoOutcome::Shutdown => {
                                        healthy.store(false, Ordering::Release);
                                        close_broadcast_channel(&events_slot);
                                        let _ = reply.send(Err(DbError::Connection(
                                            "notify hub is shutting down".to_owned(),
                                        )));
                                        conn.close().await;
                                        return;
                                    }
                                }
                            }
                            ListenerCommand::Unlisten { channel, reply } => {
                                if !channels.remove(&channel) {
                                    let _ = reply.send(Ok(()));
                                    continue;
                                }
                                match run_listener_io(&mut shutdown_rx, conn.listener.unlisten(&channel)).await {
                                    ListenerIoOutcome::Ok => {
                                        let _ = reply.send(Ok(()));
                                    }
                                    ListenerIoOutcome::Failed(mapped) => {
                                        tracing::warn!(
                                            url = %redacted_url,
                                            channel = %channel,
                                            error = %mapped,
                                            "pg notify hub UNLISTEN failed or timed out after local removal; scheduling reconnect"
                                        );
                                        healthy.store(false, Ordering::Release);
                                        emit_signal(&events_slot, PgNotifySignal::Disconnected);
                                        disconnected_announced = true;
                                        let _ = reply.send(Ok(()));
                                        break;
                                    }
                                    ListenerIoOutcome::Shutdown => {
                                        healthy.store(false, Ordering::Release);
                                        close_broadcast_channel(&events_slot);
                                        let _ = reply.send(Err(DbError::Connection(
                                            "notify hub is shutting down".to_owned(),
                                        )));
                                        conn.close().await;
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    recv_res = conn.listener.try_recv() => {
                        match recv_res {
                            Ok(Some(notification)) => {
                                emit_signal(&events_slot, PgNotifySignal::Message(PgNotifyEvent {
                                    channel: notification.channel().to_owned(),
                                    payload: notification.payload().to_owned(),
                                }));
                            }
                            Ok(None) => {
                                tracing::warn!(
                                    url = %redacted_url,
                                    "pg notify hub lost connection; entering reconnect state machine"
                                );
                                break;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    url = %redacted_url,
                                    %err,
                                    "pg notify hub recv failed; entering reconnect state machine"
                                );
                                break;
                            }
                        }
                    }
                }
            }

            healthy.store(false, Ordering::Release);
            if !disconnected_announced {
                emit_signal(&events_slot, PgNotifySignal::Disconnected);
            }
            conn.close().await;
            continue;
        }

        // 重连阶段（完全脱离 PgListener::try_recv 所在的 select!，100% cancel-safe）：
        // 1. 指数退避等待（期间允许 shutdown 立即退出并处理控制命令）。
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        healthy.store(false, Ordering::Release);
                        close_broadcast_channel(&events_slot);
                        return;
                    }
                }
                () = &mut sleep => break,
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        healthy.store(false, Ordering::Release);
                        close_broadcast_channel(&events_slot);
                        return;
                    };
                    apply_offline_command(&mut channels, cmd);
                }
            }
        }

        // 2. 重建全新单连接池 + PgListener 并重订阅全部已注册频道；期间仍响应 shutdown 与命令队列，
        // 避免慢速 TCP 建连阻塞调用方 listen()/unlisten()。
        let connect_snapshot = channels.clone();
        let connect_fut = connect_fresh_listener(&connect_options, &connect_snapshot);
        tokio::pin!(connect_fut);
        let attempt = loop {
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        healthy.store(false, Ordering::Release);
                        close_broadcast_channel(&events_slot);
                        return;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        healthy.store(false, Ordering::Release);
                        close_broadcast_channel(&events_slot);
                        return;
                    };
                    apply_offline_command(&mut channels, cmd);
                }
                res = &mut connect_fut => break res,
            }
        };

        match attempt {
            Ok(mut fresh) => {
                // 同步建连期间新增/移除的频道差异，保证订阅集合严格一致且受超时与停机中断保护。
                let mut delta_err: Option<DbError> = None;
                let mut shutdown_requested = false;
                for added in channels.difference(&connect_snapshot) {
                    match run_listener_io(&mut shutdown_rx, fresh.listener.listen(added)).await {
                        ListenerIoOutcome::Ok => {}
                        ListenerIoOutcome::Failed(err) => {
                            delta_err = Some(err);
                            break;
                        }
                        ListenerIoOutcome::Shutdown => {
                            shutdown_requested = true;
                            break;
                        }
                    }
                }
                if !shutdown_requested && delta_err.is_none() {
                    for removed in connect_snapshot.difference(&channels) {
                        match run_listener_io(&mut shutdown_rx, fresh.listener.unlisten(removed))
                            .await
                        {
                            ListenerIoOutcome::Ok => {}
                            ListenerIoOutcome::Failed(err) => {
                                delta_err = Some(err);
                                break;
                            }
                            ListenerIoOutcome::Shutdown => {
                                shutdown_requested = true;
                                break;
                            }
                        }
                    }
                }
                if shutdown_requested {
                    healthy.store(false, Ordering::Release);
                    close_broadcast_channel(&events_slot);
                    fresh.close().await;
                    return;
                }
                if let Some(err) = delta_err {
                    tracing::warn!(
                        url = %redacted_url,
                        %err,
                        "pg notify hub failed to reconcile channel delta after reconnect; retrying"
                    );
                    fresh.close().await;
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }

                backoff = INITIAL_RECONNECT_BACKOFF;
                healthy.store(true, Ordering::Release);
                tracing::info!(
                    url = %redacted_url,
                    resubscribed_channels = channels.len(),
                    "pg notify hub reconnected and resubscribed channels"
                );
                emit_signal(&events_slot, PgNotifySignal::Reconnected);
                active = Some(fresh);
            }
            Err(err) => {
                tracing::warn!(
                    url = %redacted_url,
                    backoff_ms = backoff.as_millis() as u64,
                    %err,
                    "pg notify hub reconnect failed; backing off"
                );
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
            }
        }
    }

    healthy.store(false, Ordering::Release);
    close_broadcast_channel(&events_slot);
    if let Some(conn) = active.take() {
        conn.close().await;
    }
}

fn apply_offline_command(channels: &mut BTreeSet<String>, cmd: ListenerCommand) {
    match cmd {
        ListenerCommand::Listen { channel, reply } => {
            channels.insert(channel);
            let _ = reply.send(Ok(ListenStatus::QueuedForReconnect));
        }
        ListenerCommand::Unlisten { channel, reply } => {
            channels.remove(&channel);
            let _ = reply.send(Ok(()));
        }
    }
}

fn validate_channel_name(channel: &str) -> Result<(), DbError> {
    if channel.is_empty() || channel.len() > 63 {
        return Err(DbError::Other(format!(
            "invalid LISTEN/NOTIFY channel length: '{}'",
            channel
        )));
    }
    if !channel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(DbError::Other(format!(
            "invalid LISTEN/NOTIFY channel name '{}': only ASCII alphanumeric and '_' are allowed",
            channel
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_name_validation_rejects_unsafe_characters() {
        assert!(validate_channel_name("ee_grant_changed").is_ok());
        assert!(validate_channel_name("config_sync_1").is_ok());
        assert!(validate_channel_name("").is_err());
        assert!(validate_channel_name("bad;drop table").is_err());
        assert!(validate_channel_name(&"a".repeat(64)).is_err());
    }

    #[test]
    fn offline_commands_update_subscriptions_even_if_the_caller_left() {
        let mut channels = BTreeSet::new();
        for closed in [false, true] {
            let (reply, mut rx) = oneshot::channel();
            if closed {
                rx.close();
            }
            apply_offline_command(
                &mut channels,
                ListenerCommand::Listen {
                    channel: "updates".into(),
                    reply,
                },
            );
            assert!(channels.contains("updates"));
            if !closed {
                assert_eq!(
                    rx.try_recv().unwrap().unwrap(),
                    ListenStatus::QueuedForReconnect
                );
            }

            let (reply, mut rx) = oneshot::channel();
            if closed {
                rx.close();
            }
            apply_offline_command(
                &mut channels,
                ListenerCommand::Unlisten {
                    channel: "updates".into(),
                    reply,
                },
            );
            assert!(channels.is_empty());
            if !closed {
                rx.try_recv().unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn run_listener_io_unblocks_immediately_on_shutdown_even_when_io_hangs() {
        let (tx, mut rx) = watch::channel(false);
        let (started, polled) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let mut started = Some(started);
            let io = std::future::poll_fn(move |_| {
                if let Some(started) = started.take() {
                    started.send(()).expect("poll observer");
                }
                std::task::Poll::<Result<(), sqlx::Error>>::Pending
            });
            run_listener_io(&mut rx, io).await
        });
        tokio::time::timeout(Duration::from_secs(1), polled)
            .await
            .expect("listener I/O must start")
            .expect("first poll");
        tx.send(true).expect("listener must still be running");
        let outcome = tokio::time::timeout(Duration::from_millis(300), handle)
            .await
            .expect("shutdown must interrupt hanging listener I/O immediately")
            .expect("join");
        assert!(matches!(outcome, ListenerIoOutcome::Shutdown));
    }
}
