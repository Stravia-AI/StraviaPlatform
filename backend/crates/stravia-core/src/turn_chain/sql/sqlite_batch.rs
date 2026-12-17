use super::{CommitConnection, PreparedTurn, TurnCommitError, TurnNodeId, commit_storage};
use crate::plugin::store::sqlite_batch;

pub(super) type Groups = sqlite_batch::Groups<Box<PreparedTurn>>;

impl sqlite_batch::Job for Box<PreparedTurn> {
    type Receipt = TurnNodeId;
    type Error = TurnCommitError;

    async fn write_sqlite(
        &mut self,
        conn: &mut sqlx::SqliteConnection<'_>,
        grouped: bool,
    ) -> Result<(), Self::Error> {
        self.write(CommitConnection::Sqlite(conn), grouped).await
    }

    fn receipt(self) -> TurnNodeId {
        self.commit.id
    }

    fn storage(error: impl std::error::Error + Send + Sync + 'static) -> TurnCommitError {
        commit_storage(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_chain::content;
    use stravia_runtime_contract::{
        Principal,
        turn_chain::{TurnCommit, TurnNodeKind},
    };

    fn request(id: &str, missing: bool) -> Box<PreparedTurn> {
        let owner = Principal::new("test");
        let prepared = PreparedTurn {
            principal: owner.continuation_key(),
            now: chrono::Utc::now().timestamp_millis(),
            encoded: content::encode(serde_json::json!({"message": id})).unwrap(),
            inline_checkpoint: None,
            commit: TurnCommit {
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: owner,
                payload_version: 1,
                payload: serde_json::Value::Null,
                marker_references: Vec::new(),
                redaction_references: if missing {
                    vec!["unknown".to_owned()]
                } else {
                    vec![]
                },
                compaction_record_ids: Vec::new(),
                atomic_checkpoint_id: None,
                reusable_prefix: None,
            },
        };
        Box::new(prepared)
    }
    #[tokio::test]
    async fn failed_dependency_and_cancelled_call_are_isolated() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let groups = Groups::default();
        let lease = pool.begin_write().await?;
        let mut cancelled = Box::pin(groups.submit(&pool, request("cancelled", false)));
        assert!(futures::poll!(&mut cancelled).is_pending());
        let (a, b, c, release) = tokio::join!(
            biased;
            groups.submit(&pool, request("first", false)),
            groups.submit(&pool, request("bad", true)),
            groups.submit(&pool, request("last", false)),
            async move {
                drop(cancelled);
                lease.rollback().await
            },
        );
        release?;
        assert_eq!(a?.as_str(), "first");
        assert_eq!(b, Err(TurnCommitError::DependencyUnavailable));
        assert_eq!(c?.as_str(), "last");
        let visible: Vec<String> = sqlx::query_scalar("SELECT id FROM turn_nodes ORDER BY id")
            .fetch_all(&pool)
            .await?;
        assert_eq!(visible, ["first", "last"]);
        Ok(())
    }

    #[tokio::test]
    async fn deferred_constraint_failure_rejects_every_receipt() -> anyhow::Result<()> {
        let pool = crate::test_support::migrated_sqlite_pool().await?;
        let mut tx = pool.begin_write().await?;
        sqlx::raw_sql("CREATE TABLE absent(id INTEGER PRIMARY KEY); \
              CREATE TABLE deferred_check(id INTEGER REFERENCES absent(id) DEFERRABLE INITIALLY DEFERRED); \
              CREATE TRIGGER fail_group AFTER INSERT ON turn_nodes WHEN NEW.id='second' BEGIN \
              INSERT INTO deferred_check VALUES(1); END;").execute(&mut *tx).await?;
        tx.commit().await?;
        let groups = Groups::default();
        let lease = pool.begin_write().await?;
        let (a, b, release) = tokio::join!(
            biased;
            groups.submit(&pool, request("first", false)),
            groups.submit(&pool, request("second", false)),
            lease.rollback(),
        );
        release?;
        for outcome in [a, b] {
            assert!(matches!(outcome, Err(TurnCommitError::Storage(_))));
        }
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM turn_nodes")
            .fetch_one(&pool)
            .await?;
        assert_eq!(remaining, 0);
        Ok(())
    }
}
