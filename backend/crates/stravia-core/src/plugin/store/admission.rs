use super::{PluginStorageError, sqlite_batch::Job};
use crate::storage::PromptAdmission;

pub(super) struct Admission {
    pub(super) prompt: PromptAdmission,
    pub(super) parent_checkpoint: Option<String>,
    pub(super) lease: String,
    pub(super) expected_epoch: i64,
    pub(super) forked_parent: bool,
}

// 两库共享检查点继承、分支计数和租约写入规则；锁定与 epoch 检查由调用方完成。
macro_rules! fork_and_insert {
    ($job:expr, $conn:expr, $lineage_epoch:expr, $insert_fn:path) => {{
        let tx = $conn;
        let principal = $job.prompt.principal.as_str();
        let admission_id = $job.prompt.id.as_str();
        let current_epoch = $job.expected_epoch;
        if let Some(lineage_epoch) = $lineage_epoch {
            if lineage_epoch != current_epoch {
                return Err(PluginStorageError::StaleOperation.into());
            }
        } else {
            let mut boundary_head: Option<String> = None;
            let mut model_turn_cursor: Option<String> = None;
            let mut branched = false;
            if let Some(parent) = $job.parent_checkpoint.as_deref() {
                let found: Option<(Option<String>, Option<String>, i64)> = sqlx::query_as(
                    "UPDATE vendor_atomic_checkpoints SET fork_count=fork_count+1 WHERE principal=$1 AND checkpoint_id=$2 RETURNING boundary_head, model_turn_cursor, fork_count",
                )
                .bind(principal)
                .bind(parent)
                .fetch_optional(&mut *tx)
                .await?;
                // 与 epoch、租约冲突区分开：父 checkpoint 已不存在，且尚未写入任何内容。
                let (head, cursor, fork_count) =
                    found.ok_or(PluginStorageError::MissingLineage)?;
                boundary_head = head;
                model_turn_cursor = cursor;
                branched = fork_count > 1;
                sqlx::query(
                    "INSERT INTO vendor_atomic_cells(vendor_id,provider_id,principal,admission_id,cell_key,revision,payload,journal_head) SELECT vendor_id,provider_id,principal,$3,cell_key,revision,payload,journal_head FROM vendor_atomic_checkpoint_cells WHERE principal=$1 AND checkpoint_id=$2",
                )
                .bind(principal)
                .bind(parent)
                .bind(admission_id)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at_ms,history_epoch,boundary_head,model_turn_cursor,branched) VALUES($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(principal)
            .bind(admission_id)
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(current_epoch)
            .bind(boundary_head)
            .bind(model_turn_cursor)
            .bind(branched)
            .execute(&mut *tx)
            .await?;
        }
        let inserted = sqlx::query(
            "INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(principal)
        .bind(admission_id)
        .bind(&$job.lease)
        .bind(chrono::Utc::now().timestamp_millis() + 120_000)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted != 1 {
            return Err(PluginStorageError::StaleOperation.into());
        }
        $insert_fn(tx, &$job.prompt, current_epoch, false).await?;
        $job.forked_parent = $lineage_epoch.is_none() && $job.parent_checkpoint.is_some();
        Ok(())
    }};
}

impl Admission {
    pub(super) async fn write_postgres(
        &mut self,
        conn: &mut sqlx::PgConnection<'_>,
    ) -> anyhow::Result<()> {
        sqlx::query("SELECT pg_advisory_xact_lock_shared(7342179085017261)")
            .execute(&mut *conn)
            .await?;
        let epoch: i64 =
            sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1 FOR SHARE")
                .fetch_one(&mut *conn)
                .await?;
        if self.expected_epoch != epoch {
            return Err(PluginStorageError::StaleOperation.into());
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('lineage:' || $1),hashtext($2))")
            .bind(&self.prompt.principal)
            .bind(&self.prompt.id)
            .execute(&mut *conn)
            .await?;
        let lineage_epoch: Option<i64> = sqlx::query_scalar(
            "SELECT history_epoch FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
        )
        .bind(&self.prompt.principal)
        .bind(&self.prompt.id)
        .fetch_optional(&mut *conn)
        .await?;
        fork_and_insert!(
            self,
            conn,
            lineage_epoch,
            crate::storage::postgres::prompt_admissions::insert_in_tx
        )
    }
}

impl Job for Admission {
    type Receipt = (PromptAdmission, String, bool);
    type Error = anyhow::Error;

    async fn write_sqlite(
        &mut self,
        conn: &mut sqlx::SqliteConnection<'_>,
        _grouped: bool,
    ) -> anyhow::Result<()> {
        // begin_write 已执行 BEGIN IMMEDIATE，不需要空 UPDATE 升级锁。
        let (epoch, lineage_epoch): (i64, Option<i64>) = sqlx::query_as(
            "SELECT e.epoch, l.history_epoch FROM prompt_admission_epoch e \
             LEFT JOIN vendor_atomic_lineages l ON l.principal=$1 AND l.admission_id=$2 WHERE e.id=1",
        )
        .bind(&self.prompt.principal)
        .bind(&self.prompt.id)
        .fetch_one(&mut *conn)
        .await?;
        if self.expected_epoch != epoch {
            return Err(PluginStorageError::StaleOperation.into());
        }
        fork_and_insert!(
            self,
            conn,
            lineage_epoch,
            crate::storage::sqlite::prompt_admissions::insert_in_tx
        )
    }

    fn receipt(self) -> Self::Receipt {
        (self.prompt, self.lease, self.forked_parent)
    }

    fn storage(error: impl std::error::Error + Send + Sync + 'static) -> Self::Error {
        anyhow::Error::new(error)
    }
}
