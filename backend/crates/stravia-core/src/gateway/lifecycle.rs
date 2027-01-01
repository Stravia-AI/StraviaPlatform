use super::*;

/// 仅由 [`Gateway::shutdown`] 调用：宿主已排空 HTTP，Gateway 已等待受管任务退出，
/// 观测和底层存储仍可用。`request_shutdown` 和取消令牌不触发此回调。
/// 按注册顺序逐个等待，每个最多 10 秒；错误、超时和 panic 会记录警告并继续。
/// 实现应可取消，不得阻塞执行线程、递归调用 shutdown 或依赖已停止的后台任务。
#[async_trait::async_trait]
pub trait GatewayShutdownHook: Send + Sync {
    async fn shutdown(&self) -> anyhow::Result<()>;
}

#[derive(Default)]
pub(super) struct FinalDrain {
    pub(super) hooks: Vec<Arc<dyn GatewayShutdownHook>>,
    pub(super) complete: tokio::sync::OnceCell<()>,
}

impl FinalDrain {
    pub(super) async fn run(&self) {
        use futures::FutureExt;
        for (index, hook) in self.hooks.iter().enumerate() {
            let drain =
                std::panic::AssertUnwindSafe(async { hook.shutdown().await }).catch_unwind();
            match tokio::time::timeout(Duration::from_secs(10), drain).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => tracing::warn!(index, %error, "gateway shutdown hook failed"),
                Ok(Err(_)) => tracing::warn!(index, "gateway shutdown hook panicked"),
                Err(_) => tracing::warn!(index, "gateway shutdown hook timed out"),
            }
        }
    }
}

pub struct GatewayLifecycle {
    pub cancellation: stravia_runtime_contract::CancellationToken,
    // request_shutdown 后宿主仍在排空在途请求；这段时间不能让副本租约过期。
    pub(super) lease_cancellation: stravia_runtime_contract::CancellationToken,
    owners: AtomicUsize,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl GatewayLifecycle {
    pub(super) fn new() -> Self {
        Self {
            cancellation: stravia_runtime_contract::CancellationToken::new(),
            lease_cancellation: stravia_runtime_contract::CancellationToken::new(),
            owners: AtomicUsize::new(1),
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn add_owner(&self) {
        self.owners.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn release_owner(&self) -> bool {
        self.owners.fetch_sub(1, Ordering::AcqRel) == 1
    }

    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(task);
        let mut tasks = self.tasks.lock();
        // 周期维护不断启动有限任务；完成的句柄不应随实例运行时间累积。
        tasks.retain_mut(|task| {
            if !task.is_finished() {
                return true;
            }
            match futures::FutureExt::now_or_never(task) {
                Some(Ok(())) => false,
                Some(Err(error)) => {
                    tracing::warn!(%error, "gateway background task failed");
                    false
                }
                None => true,
            }
        });
        tasks.push(handle);
    }

    pub(super) fn abort_tasks(&self) {
        self.cancellation.cancel();
        let tasks = self.tasks.lock();
        for task in tasks.iter() {
            task.abort();
        }
    }

    /// Request cooperative shutdown and join every tracked task. Started finite
    /// operations drain normally.
    pub(super) async fn shutdown(&self) {
        self.cancellation.cancel();
        self.lease_cancellation.cancel();
        loop {
            let tasks = {
                let mut tasks = self.tasks.lock();
                std::mem::take(&mut *tasks)
            };
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                if let Err(error) = task.await {
                    tracing::debug!(%error, "gateway task failed during shutdown");
                }
            }
        }
    }
}

impl Drop for GatewayLifecycle {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let tasks = self.tasks.get_mut();
        for task in tasks.drain(..) {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn final_drain_continues_in_order_after_error_panic_and_timeout() {
        struct Step(usize, Arc<Mutex<Vec<usize>>>);
        #[async_trait::async_trait]
        impl GatewayShutdownHook for Step {
            async fn shutdown(&self) -> anyhow::Result<()> {
                self.1.lock().push(self.0);
                match self.0 {
                    1 => anyhow::bail!("failed"),
                    2 => panic!("failed"),
                    3 => std::future::pending().await,
                    _ => Ok(()),
                }
            }
        }
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut drain = FinalDrain::default();
        for step in 1..=4 {
            drain.hooks.push(Arc::new(Step(step, order.clone())));
        }
        let start = tokio::time::Instant::now();
        drain.run().await;
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert_eq!(*order.lock(), [1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn ordinary_shutdown_finishes_started_task_before_returning() {
        let lifecycle = GatewayLifecycle::new();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        lifecycle.spawn(async move {
            entered_tx.send(()).expect("announce started operation");
            release_rx.await.expect("release started operation");
            completed_tx.send(()).expect("record completed operation");
        });
        entered_rx.await.expect("operation has started");
        let mut shutdown = Box::pin(lifecycle.shutdown());
        // Poll shutdown through cancellation and into joining the blocked task.
        // This is a controlled barrier, not a scheduler delay or timing assumption.
        std::future::poll_fn(|cx| {
            assert!(shutdown.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(lifecycle.cancellation.is_cancelled());
        release_tx
            .send(())
            .expect("ordinary shutdown preserves operation");
        shutdown.await;
        completed_rx
            .await
            .expect("operation completes before shutdown returns");
    }
}
