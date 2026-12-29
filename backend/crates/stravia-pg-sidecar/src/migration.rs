//! 暂存集群只在验证通过且干净停机后才可交给宿主发布。
use crate::{PgSidecarSupervisor, ShutdownOutcome};
use std::sync::atomic::{AtomicBool, Ordering};
use stravia_v1_to_v2::{
    MigrationError, Progress,
    orchestrator::{DiskSpace, TargetKind, UpgradeOutcome, run_seamless_upgrade},
};
use uuid::Uuid;

#[derive(Debug)]
pub enum StageError {
    Migration(MigrationError),
    Sidecar(anyhow::Error),
}

/// 只有经过完整校验并干净停机的集群才能获得一次发布资格。
#[must_use]
pub struct StagedUpgrade<'a> {
    pg: &'a PgSidecarSupervisor,
    id: Uuid,
    outcome: UpgradeOutcome,
}

impl StagedUpgrade<'_> {
    pub async fn publish_and_start(self) -> anyhow::Result<()> {
        self.pg.publish_migration(self.id, &self.outcome).await
    }

    pub async fn publish_stopped(self, cancelled: &AtomicBool) -> anyhow::Result<()> {
        self.pg
            .publish_stopped(self.id, &self.outcome, cancelled)
            .await
    }
}

/// 调用者在发布前始终持有实例锁；失败时保留原库和备份，重试前清理暂存集群。
pub async fn stage_upgrade<'a>(
    pg: &'a PgSidecarSupervisor,
    cancelled: &AtomicBool,
    progress: &mut Progress<'_>,
    sqlite: &dyn stravia_v1_to_v2::SqliteUpgrade,
    space: &(dyn DiskSpace + Sync),
) -> Result<StagedUpgrade<'a>, StageError> {
    let root = &pg.root;
    #[cfg(unix)]
    crate::Config::socket_path(
        &std::path::absolute(root)
            .map_err(|error| StageError::Migration(error.into()))?
            .join("pg-run"),
    )
    .map_err(StageError::Sidecar)?;
    if !pg.prepare_migration().await.map_err(StageError::Sidecar)? {
        return Err(StageError::Migration(MigrationError::TargetNotEmpty));
    }
    let id = Uuid::new_v4();
    let mut init_error = None;
    let result = run_seamless_upgrade(
        root,
        TargetKind::Embedded,
        sqlite,
        space,
        progress,
        || async {
            pg.start_migration(id)
                .await
                .map(|endpoint| endpoint.expose_dsn().to_owned())
                .map_err(|error| {
                    init_error = Some(error);
                    MigrationError::Database {
                        table: None,
                        message: "pg_sidecar".into(),
                    }
                })
        },
    )
    .await;
    let result = result.and_then(|outcome| {
        if outcome.report.ok {
            Ok(outcome)
        } else {
            Err(MigrationError::Unsupported {
                message: "Verification failed".into(),
            })
        }
    });
    let discard = result.is_err() || cancelled.load(Ordering::Acquire);
    let stopped = if discard {
        pg.discard_migration().await
    } else {
        pg.shutdown().await
    };
    if stopped.is_err() || (!discard && matches!(stopped, Ok(ShutdownOutcome::Immediate))) {
        tracing::warn!("Temporary PostgreSQL shutdown was not clean");
    }
    if let Some(error) = init_error {
        return Err(StageError::Sidecar(error));
    }
    let outcome = finish_staging(result, stopped, cancelled.load(Ordering::Acquire))?;
    Ok(StagedUpgrade { pg, id, outcome })
}

fn finish_staging<T>(
    result: Result<T, MigrationError>,
    stopped: anyhow::Result<ShutdownOutcome>,
    cancelled: bool,
) -> Result<T, StageError> {
    let outcome = result.map_err(StageError::Migration)?;
    if cancelled {
        return Err(StageError::Migration(MigrationError::Cancelled));
    }
    if stopped.map_err(StageError::Sidecar)? != ShutdownOutcome::Clean {
        return Err(StageError::Sidecar(anyhow::anyhow!(
            "Temporary PostgreSQL did not stop cleanly"
        )));
    }
    Ok(outcome)
}

#[test]
fn staging_cleanup_preserves_primary_error_and_requires_clean_cutover() {
    for stopped in [
        Ok(ShutdownOutcome::Immediate),
        Err(anyhow::anyhow!("stop failed")),
    ] {
        assert!(matches!(
            finish_staging::<()>(Err(MigrationError::Cancelled), stopped, true),
            Err(StageError::Migration(MigrationError::Cancelled))
        ));
    }
    let failed = MigrationError::VerifyFailed {
        table: "test".into(),
        message: "mismatch".into(),
    };
    assert!(matches!(
        finish_staging::<()>(Err(failed), Ok(ShutdownOutcome::Immediate), false),
        Err(StageError::Migration(MigrationError::VerifyFailed { .. }))
    ));
    assert!(matches!(
        finish_staging(Ok(()), Ok(ShutdownOutcome::Immediate), true),
        Err(StageError::Migration(MigrationError::Cancelled))
    ));
    for outcome in [ShutdownOutcome::Immediate, ShutdownOutcome::AlreadyStopped] {
        assert!(matches!(
            finish_staging(Ok(()), Ok(outcome), false),
            Err(StageError::Sidecar(_))
        ));
    }
}
