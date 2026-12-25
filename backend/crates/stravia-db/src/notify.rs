//! 基于独立 `PgListener` 长连接的 PostgreSQL `LISTEN/NOTIFY` 广播中心。
//!
//! 强制走 `effective_listen_url()`（绕过 PgBouncer `transaction` 池），不占用业务连接池；
//! 断线重连后通过 [`PgNotifySignal::Reconnected`] 通知上层执行状态兜底刷新。

use std::collections::HashSet;

use sqlx::PgPool;
use sqlx::postgres::PgListener;
use sqlx_pg as sqlx;
use stravia_runtime_contract::db::DbError;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::extension_tx::map_sqlx_error;

const DEFAULT_BROADCAST_CAPACITY: usize = 256;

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
    /// 监听连接曾断开并自动恢复，订阅者应执行一次全量/增量兜底刷新以防漏事件。
    Reconnected,
}

enum ListenerCommand {
    Listen {
        channel: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Unlisten {
        channel: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
}

/// 单连接复用的 PostgreSQL `LISTEN/NOTIFY` Hub。
pub struct PgNotifyHub {
    cmd_tx: mpsc::Sender<ListenerCommand>,
    events_tx: broadcast::Sender<PgNotifySignal>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl PgNotifyHub {
    /// 使用专用监听 URL（如 `config.effective_listen_url()`）建立独立 `PgListener` 连接并启动后台循环。
    pub async fn connect(listen_url: &str) -> Result<Self, DbError> {
        let listener = PgListener::connect(listen_url)
            .await
            .map_err(map_sqlx_error)?;
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (events_tx, _) = broadcast::channel(DEFAULT_BROADCAST_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task_events_tx = events_tx.clone();
        let task = tokio::spawn(run_listener_loop(
            listener,
            cmd_rx,
            task_events_tx,
            shutdown_rx,
        ));

        Ok(Self {
            cmd_tx,
            events_tx,
            shutdown_tx,
            task,
        })
    }

    /// 订阅通知事件流（支持多消费者独立接收）。
    pub fn subscribe(&self) -> broadcast::Receiver<PgNotifySignal> {
        self.events_tx.subscribe()
    }

    /// 注册监听指定频道；待底层执行完 `LISTEN` 后返回。
    pub async fn listen(&self, channel: &str) -> Result<(), DbError> {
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

    /// 取消监听指定频道。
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
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        if let Err(err) = self.task.await {
            tracing::warn!(%err, "pg notify hub listener task exited with join error");
        }
    }
}

async fn run_listener_loop(
    mut listener: PgListener,
    mut cmd_rx: mpsc::Receiver<ListenerCommand>,
    events_tx: broadcast::Sender<PgNotifySignal>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut channels = HashSet::<String>::new();
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    ListenerCommand::Listen { channel, reply } => {
                        let res = if channels.contains(&channel) {
                            Ok(())
                        } else {
                            match listener.listen(&channel).await {
                                Ok(()) => {
                                    channels.insert(channel);
                                    Ok(())
                                }
                                Err(err) => Err(map_sqlx_error(err)),
                            }
                        };
                        let _ = reply.send(res);
                    }
                    ListenerCommand::Unlisten { channel, reply } => {
                        let res = if !channels.contains(&channel) {
                            Ok(())
                        } else {
                            match listener.unlisten(&channel).await {
                                Ok(()) => {
                                    channels.remove(&channel);
                                    Ok(())
                                }
                                Err(err) => Err(map_sqlx_error(err)),
                            }
                        };
                        let _ = reply.send(res);
                    }
                }
            }
            recv_res = listener.try_recv() => {
                match recv_res {
                    Ok(Some(notification)) => {
                        let _ = events_tx.send(PgNotifySignal::Message(PgNotifyEvent {
                            channel: notification.channel().to_owned(),
                            payload: notification.payload().to_owned(),
                        }));
                    }
                    Ok(None) => {
                        // sqlx PgListener 断线并自动重连后返回 None，广播重连信号触发上层兜底刷新。
                        let _ = events_tx.send(PgNotifySignal::Reconnected);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "pg notify hub try_recv failed; stopping listener loop");
                        break;
                    }
                }
            }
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
}
