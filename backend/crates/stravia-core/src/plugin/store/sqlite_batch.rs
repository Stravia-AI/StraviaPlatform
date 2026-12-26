//! 仅合并同一存储实例等待同一 SQLite 写租约的请求，不设攒批延时。
use parking_lot::Mutex;
use sqlx::SqlitePool;
use std::sync::{Arc, Weak};
use tokio::sync::{Notify, oneshot};
use tracing::Instrument as _;

const LIMIT: usize = 8;

/// 单个保存点内的写入。合批时必须保留输入；若同组已写入的请求撤销，
/// 整组回滚后会为其余调用方分别重放（包括依赖前序写入的失败项）。
pub(crate) trait Job: Send + Sync + Sized + 'static {
    type Receipt: Send;
    type Error: Send + Sync;

    fn write_sqlite(
        &mut self,
        conn: &mut sqlx::SqliteConnection<'_>,
        grouped: bool,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn receipt(self) -> Self::Receipt;
    fn storage(error: impl std::error::Error + Send + Sync + 'static) -> Self::Error;
}

type Outcome<J> = Result<<J as Job>::Receipt, <J as Job>::Error>;
struct Request<J: Job> {
    payload: J,
    result: Option<Result<(), J::Error>>,
    reply: oneshot::Sender<Outcome<J>>,
    span: tracing::Span,
}

/// 每个实例只持有当前未封组队列的弱引用，必须始终与同一个池配对。
pub(crate) struct Groups<J: Job>(Mutex<Weak<Group<J>>>);

impl<J: Job> Default for Groups<J> {
    fn default() -> Self {
        Self(Mutex::new(Weak::new()))
    }
}

struct Group<J: Job> {
    // 取得租约后取走所有权，后续请求只能加入下一组。
    queued: Mutex<Option<Vec<Option<Request<J>>>>>,
    abandoned: Notify,
}

struct Ticket<J: Job> {
    group: Arc<Group<J>>,
    index: usize,
}

impl<J: Job> Drop for Ticket<J> {
    fn drop(&mut self) {
        let mut queue = self.group.queued.lock();
        if let Some(entries) = queue.as_mut() {
            // 不让取消请求的正文滞留到获得写锁。
            entries[self.index] = None;
            if entries.iter().all(Option::is_none) {
                *queue = None;
                self.group.abandoned.notify_one();
            }
        }
    }
}

impl<J: Job> Groups<J> {
    #[cfg(test)]
    pub(crate) fn queued_count(&self) -> usize {
        self.0.lock().upgrade().map_or(0, |group| {
            group
                .queued
                .lock()
                .as_ref()
                .map_or(0, |jobs| jobs.iter().flatten().count())
        })
    }

    /// 只在事务提交后返回成功；取消等待将撤回尚未进入提交阶段的写入。
    pub(crate) async fn submit(&self, pool: &SqlitePool, job: J) -> Outcome<J> {
        let (reply, receive) = oneshot::channel();
        let _ticket = self.enqueue(
            pool,
            Request {
                payload: job,
                result: None,
                reply,
                span: tracing::Span::current(),
            },
        );
        receive.await.map_err(J::storage)?
    }

    fn enqueue(&self, pool: &SqlitePool, request: Request<J>) -> Ticket<J> {
        let mut joining = self.0.lock();
        if let Some(group) = joining.upgrade() {
            let mut queue = group.queued.lock();
            if let Some(entries) = queue.as_mut().filter(|v| v.len() < LIMIT) {
                let index = entries.len();
                entries.push(Some(request));
                drop(queue);
                return Ticket { group, index };
            }
        }
        let group = Arc::new(Group {
            queued: Mutex::new(Some(vec![Some(request)])),
            abandoned: Notify::new(),
        });
        *joining = Arc::downgrade(&group);
        tokio::spawn(run(pool.clone(), group.clone()));
        Ticket { group, index: 0 }
    }
}

async fn run<J: Job>(pool: SqlitePool, group: Arc<Group<J>>) {
    let acquired = tokio::select! {
        biased;
        _ = group.abandoned.notified() => return,
        tx = pool.begin_write() => tx,
    };
    let Some(mut jobs) = group.queued.lock().take() else {
        return;
    };
    let result = match acquired {
        Ok(tx) => commit(tx, &mut jobs).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(Committed::Group) => {
            for mut job in jobs.into_iter().flatten() {
                if let Some(result) = job.result.take() {
                    job.respond(result);
                }
            }
        }
        Ok(Committed::Withdrawn) => resubmit(&pool, jobs).await,
        Err(error) => {
            tracing::warn!(%error, "SQLite write group failed");
            let mut active = jobs
                .into_iter()
                .flatten()
                .filter(|job| !job.reply.is_closed());
            if let Some(first) = active.next() {
                if let Some(second) = active.next() {
                    let error = Arc::new(error);
                    for job in [first, second].into_iter().chain(active) {
                        job.respond(Err(J::storage(error.clone())));
                    }
                } else {
                    first.respond(Err(J::storage(error)));
                }
            }
        }
    }
}

enum Committed {
    Group,
    Withdrawn,
}

// 整组已证实回滚。不能沿用依赖了已取消写入的中间结果。各自重新排队，
// 同时监听所有取消；某个请求等待写租约时不会扣住其他已取消请求的正文。
async fn resubmit<J: Job>(pool: &SqlitePool, jobs: Vec<Option<Request<J>>>) {
    futures::future::join_all(jobs.into_iter().flatten().map(|mut job| async move {
        let result = tokio::select! {
            biased;
            _ = job.reply.closed() => return,
            result = async {
                let mut tx = pool.begin_write().await.map_err(J::storage)?;
                job.payload.write_sqlite(&mut tx, false).await?;
                tx.commit().await.map_err(J::storage)
            }.instrument(job.span.clone())=>result,
        };
        job.respond(result);
    }))
    .await;
}

async fn commit<J: Job>(
    mut tx: sqlx::WriteTransaction<sqlx::Sqlite>,
    jobs: &mut [Option<Request<J>>],
) -> Result<Committed, sqlx::Error> {
    let grouped = jobs
        .iter()
        .flatten()
        .filter(|job| !job.reply.is_closed())
        .nth(1)
        .is_some();
    for job in jobs.iter_mut().flatten() {
        if job.reply.is_closed() {
            continue;
        }
        if grouped {
            let mut inner = tx.begin().await?;
            job.write(&mut inner, true).await;
            if matches!(job.result, Some(Ok(_))) {
                inner.commit().await?;
            } else {
                inner.rollback().await?;
            }
        } else {
            job.write(&mut tx, false).await;
        }
    }
    finish(tx, jobs).await
}

// RELEASE 保存点不表示调用方已接受成功。在发出 COMMIT 前最终确认每个已写入者仍在等待。
async fn finish<J: Job>(
    tx: sqlx::WriteTransaction<sqlx::Sqlite>,
    jobs: &[Option<Request<J>>],
) -> Result<Committed, sqlx::Error> {
    let mut written = false;
    for job in jobs
        .iter()
        .flatten()
        .filter(|job| matches!(job.result, Some(Ok(_))))
    {
        if job.reply.is_closed() {
            tx.rollback().await?;
            return Ok(Committed::Withdrawn);
        }
        written = true;
    }
    if written {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(Committed::Group)
}
impl<J: Job> Request<J> {
    fn respond(self, result: Result<(), J::Error>) {
        if self
            .reply
            .send(result.map(|()| self.payload.receipt()))
            .is_err()
        {
            tracing::debug!("SQLite caller left before commit receipt");
        }
    }

    async fn write(&mut self, conn: &mut sqlx::SqliteConnection<'_>, grouped: bool) {
        self.result = tokio::select! {
            biased;
            _ = self.reply.closed()=>None,
            result = self.payload.write_sqlite(conn, grouped).instrument(self.span.clone()) => Some(result),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::store::{PluginStorageError, admission::Admission};
    use crate::storage::PromptAdmission;

    fn admission(id: &str, expected_epoch: i64, parent: Option<&str>) -> Admission {
        Admission {
            prompt: PromptAdmission {
                id: id.into(),
                principal: "alice".into(),
                parent_id: None,
                atomic_lineage_created: true,
                ordinal: 0,
                context_window_id: None,
                context_window_index: None,
                user_turn_index: Some(0),
                dialogue_prompt_index: Some(0),
                created_at_ms: 100,
                conversation_id: "conversation".into(),
                conversation_created_at_ms: 100,
                user_prompt_id: None,
                user_prompt_created_at_ms: None,
                logical_turn_id: "turn".into(),
                logical_turn_created_at_ms: 100,
                history_count: 0,
                prefix_digest: id.into(),
                controls_digest: "controls".into(),
            },
            parent_checkpoint: parent.map(str::to_owned),
            lease: "lease".into(),
            expected_epoch,
            forked_parent: false,
        }
    }

    fn request(job: Admission) -> (Request<Admission>, oneshot::Receiver<Outcome<Admission>>) {
        let (reply, receive) = oneshot::channel();
        (
            Request {
                payload: job,
                result: None,
                reply,
                span: tracing::Span::none(),
            },
            receive,
        )
    }

    #[tokio::test]
    async fn failed_admissions_do_not_consume_forks_or_leases() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let groups = Groups::default();
        let mut tx = pool.begin_write().await?;
        let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms) VALUES('alice','parent','source','original',100)")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        let mut invalid = admission("bad", epoch, Some("parent"));
        invalid.prompt.parent_id = Some("absent".into());
        let mut duplicate = admission("first", epoch, None);
        duplicate.lease = "other".into();
        let lease = pool.begin_write().await?;
        let (bad, first, stale, missing, conflict, repeated, last, released) = tokio::join!(
            biased;
            groups.submit(&pool, invalid),
            groups.submit(&pool, admission("first", epoch, Some("parent"))),
            groups.submit(&pool, admission("old", epoch - 1, Some("parent"))),
            groups.submit(&pool, admission("missing", epoch, Some("absent"))),
            groups.submit(&pool, duplicate),
            groups.submit(&pool, admission("first", epoch, None)),
            groups.submit(&pool, admission("last", epoch, Some("parent"))),
            lease.rollback(),
        );
        released?;
        assert!(bad.is_err());
        let first = first?;
        assert_eq!(first.0.id, "first");
        assert!(first.2);
        assert_eq!(last?.0.id, "last");
        assert!(conflict.is_err());
        // checkpoint 已不存在与其他冲突分开报告，调用方才能只对前者换父节点重来。
        assert!(matches!(
            missing.unwrap_err().downcast_ref::<PluginStorageError>(),
            Some(PluginStorageError::MissingLineage)
        ));
        for outcome in [stale, repeated] {
            assert!(matches!(
                outcome.unwrap_err().downcast_ref::<PluginStorageError>(),
                Some(PluginStorageError::StaleOperation)
            ));
        }
        let forks: i64 = sqlx::query_scalar(
            "SELECT fork_count FROM vendor_atomic_checkpoints WHERE checkpoint_id='parent'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(forks, 2);
        let lineages: Vec<(String, bool)> = sqlx::query_as(
            "SELECT admission_id, branched FROM vendor_atomic_lineages ORDER BY admission_id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(lineages, [("first".into(), false), ("last".into(), true)]);
        let leases: Vec<String> = sqlx::query_scalar(
            "SELECT admission_id FROM vendor_atomic_leases ORDER BY admission_id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(leases, ["first", "last"]);
        let store = crate::plugin::store::PluginStore::sqlite(pool.clone());
        assert!(
            store
                .release_uncommitted_fork("alice", "first", "parent", &first.1)
                .await?
        );
        store
            .acquire_atomic_state_lease("alice", "first", "reopened")
            .await?;
        let retained: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM prompt_admissions WHERE id='first'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(retained, 1);
        Ok(())
    }

    #[tokio::test]
    async fn prompt_commit_failure_rejects_admissions_from_store_clones() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let store = crate::plugin::store::PluginStore::sqlite(pool.clone());
        let other = store.clone();
        let mut tx = pool.begin_write().await?;
        let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::raw_sql("CREATE TABLE absent(id INTEGER PRIMARY KEY); \
              CREATE TABLE deferred_check(id INTEGER REFERENCES absent(id) DEFERRABLE INITIALLY DEFERRED); \
              CREATE TRIGGER fail_group AFTER INSERT ON prompt_admissions WHEN NEW.id='second' BEGIN \
              INSERT INTO deferred_check VALUES(1); END;").execute(&mut *tx).await?;
        tx.commit().await?;
        let lease = pool.begin_write().await?;
        let first = admission("first", epoch, None);
        let second = admission("second", epoch, None);
        let (a, b, released) = tokio::join!(
            biased;
            store.fork_atomic_state_and_insert_prompt_admission(
                None, first.lease, epoch, first.prompt,
            ),
            other.fork_atomic_state_and_insert_prompt_admission(
                None, second.lease, epoch, second.prompt,
            ),
            lease.rollback(),
        );
        released?;
        assert!(a.is_err());
        assert!(b.is_err());
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM prompt_admissions), \
                    (SELECT COUNT(*) FROM vendor_atomic_lineages), \
                    (SELECT COUNT(*) FROM vendor_atomic_leases)",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (0, 0, 0));
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_while_waiting_abandons_the_entire_queue() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let lease = pool.begin_write().await?;
        let groups = Groups::default();
        let (job, receipt) = request(admission("cancelled", 0, None));
        let ticket = groups.enqueue(&pool, job);
        drop(ticket);
        assert!(receipt.await.is_err());
        lease.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn withdrawal_after_write_rechecks_conflicting_admission() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let mut tx = pool.begin_write().await?;
        let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
            .fetch_one(&mut *tx)
            .await?;
        let mut cancelled = admission("same", epoch, None);
        cancelled.prompt.prefix_digest = "withdrawn".into();
        let (mut first, a) = request(cancelled);
        let (mut second, b) = request(admission("same", epoch, None));
        first.write(&mut tx, true).await;
        second.write(&mut tx, true).await;
        assert!(matches!(second.result, Some(Err(_))));
        drop(a);
        let (mut third, c) = request(admission("survivor", epoch, None));
        third.write(&mut tx, true).await;
        let requests = vec![Some(first), Some(second), Some(third)];
        assert!(matches!(finish(tx, &requests).await?, Committed::Withdrawn));
        resubmit(&pool, requests).await;
        assert_eq!(b.await??.0.id, "same");
        assert_eq!(c.await??.0.id, "survivor");
        let visible: Vec<String> =
            sqlx::query_scalar("SELECT prefix_digest FROM prompt_admissions ORDER BY id")
                .fetch_all(&pool)
                .await?;
        assert_eq!(visible, ["same", "survivor"]);
        Ok(())
    }
}
