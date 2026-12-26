use super::*;

async fn ensure_download_slot(
    conn: &mut Connection,
    worker_id: &str,
    engine_id: &str,
    model: &str,
) -> anyhow::Result<()> {
    if let Some((id, status)) = sqlx::query_as::<_, (String, String)>(
        "SELECT id, status FROM worker_model_download_jobs \
         WHERE worker_id = $1 AND engine_id = $2 AND worker_model_id = $3 \
           AND status IN ('queued', 'running', 'paused')",
    )
    .bind(worker_id)
    .bind(engine_id)
    .bind(model)
    .fetch_optional(conn)
    .await
    .map_err(map_sqlx_error)?
    {
        return Err(crate::storage::active_download_conflict(model, id, status).into());
    }
    Ok(())
}

pub(super) async fn create_download_job(
    store: &Pg18DomainStore,
    input: CreateWorkerModelDownloadJob,
    now: i64,
) -> anyhow::Result<WorkerModelDownloadJobRecord> {
    let worker_id = normalize_non_empty(&input.worker_id, "worker_id")?;
    let engine_id = normalize_non_empty(&input.engine_id, "engine_id")?;
    let worker_model_id = normalize_non_empty(&input.worker_model_id, "worker_model_id")?;
    validate_download_request_spec(&input.request_spec_json)?;
    let selected_mirror = input
        .selected_mirror
        .map(|m| normalize_non_empty(&m, "selected_mirror"))
        .transpose()?;
    let total_bytes = i64::try_from(input.total_bytes).context("total_bytes overflow")?;

    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    // 创建和失败重试都先锁节点，再检查活跃任务；部分唯一索引兜底。
    let worker_exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM workers WHERE id = $1 FOR NO KEY UPDATE")
            .bind(&worker_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
    anyhow::ensure!(worker_exists.is_some(), "worker not found: {worker_id}");

    let id = new_uuid_v7();
    let row = sqlx::query_as::<_, DownloadJobRow>(concat!("INSERT INTO worker_model_download_jobs \
             (id, worker_id, engine_id, worker_model_id, status, stage, request_spec_json, \
              total_bytes, downloaded_bytes, selected_mirror, retry_count, error_code, \
              error_message, created_at, updated_at, finished_at) \
             VALUES ($1, $2, $3, $4, 'queued', 'preflight', $5, $6, 0, $7, 0, NULL, NULL, $8, $9, NULL) \
             ON CONFLICT (worker_id, engine_id, worker_model_id) \
             WHERE status IN ('queued', 'running', 'paused') DO NOTHING \
             RETURNING ", download_job_columns!()))
        .bind(&id)
        .bind(&worker_id)
        .bind(&engine_id)
        .bind(&worker_model_id)
        .bind(Json(&input.request_spec_json))
        .bind(total_bytes)
        .bind(&selected_mirror)
        .bind(utc(now)?)
        .bind(utc(now)?)
        .fetch_optional(&mut *tx)
        .await.map_err(map_sqlx_error)?;
    let Some(row) = row else {
        // 唯一索引只仲裁同模型活跃任务。另一事务可能已在两条语句之间结束任务。
        ensure_download_slot(&mut tx, &worker_id, &engine_id, &worker_model_id).await?;
        return Err(
            ResourceInUseError::new("download job already active for model", vec![]).into(),
        );
    };
    tx.commit().await.map_err(map_sqlx_error)?;
    row.try_into_record()
}

pub(super) async fn update_download_job_progress(
    store: &Pg18DomainStore,
    job_id: &str,
    progress: UpdateDownloadJobProgress,
    now: i64,
) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
    let mirror_patch = match progress.selected_mirror {
        Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "selected_mirror")?)),
        Some(None) => Some(None),
        None => None,
    };
    let downloaded_bytes =
        i64::try_from(progress.downloaded_bytes).context("downloaded_bytes overflow")?;
    let total_bytes_patch = progress
        .total_bytes
        .map(i64::try_from)
        .transpose()
        .context("total_bytes overflow")?;

    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    let Some(row) = sqlx::query_as::<_, DownloadJobRow>(concat!(
        "SELECT ",
        download_job_columns!(),
        " FROM worker_model_download_jobs WHERE id = $1 FOR UPDATE"
    ))
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx_error)?
    else {
        return Ok(None);
    };
    let current = row.try_into_record()?;
    let next_stage = progress.stage.or(current.stage);
    let next_total = total_bytes_patch.unwrap_or(current.total_bytes as i64);
    let next_mirror = mirror_patch.unwrap_or(current.selected_mirror);

    let updated = sqlx::query_as::<_, DownloadJobRow>(concat!("UPDATE worker_model_download_jobs \
             SET stage = $1, downloaded_bytes = $2, total_bytes = $3, selected_mirror = $4, updated_at = $5 \
             WHERE id = $6 \
             RETURNING ", download_job_columns!()))
        .bind(next_stage.map(WorkerDownloadJobStage::as_str))
        .bind(downloaded_bytes)
        .bind(next_total)
        .bind(next_mirror)
        .bind(utc(now)?)
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await.map_err(map_sqlx_error)?;
    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(Some(updated.try_into_record()?))
}

pub(super) async fn transition_download_job(
    store: &Pg18DomainStore,
    job_id: &str,
    transition: TransitionDownloadJob,
    now: i64,
) -> anyhow::Result<Option<WorkerModelDownloadJobRecord>> {
    let mirror_patch = match transition.selected_mirror {
        Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "selected_mirror")?)),
        Some(None) => Some(None),
        None => None,
    };
    let error_code_patch = match transition.error_code {
        Some(Some(raw)) => Some(Some(normalize_non_empty(&raw, "error_code")?)),
        Some(None) => Some(None),
        None => None,
    };
    let downloaded_patch = transition
        .downloaded_bytes
        .map(i64::try_from)
        .transpose()
        .context("downloaded_bytes overflow")?;
    let total_patch = transition
        .total_bytes
        .map(i64::try_from)
        .transpose()
        .context("total_bytes overflow")?;

    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    if transition
        .expected_statuses
        .contains(&WorkerDownloadJobStatus::Failed)
        && transition.next_status.is_active()
    {
        // 与入队保持相同锁序；后续语句在 READ COMMITTED 下可见先行事务提交的活跃任务。
        sqlx::query("SELECT id FROM workers WHERE id = (SELECT worker_id FROM worker_model_download_jobs WHERE id = $1) FOR NO KEY UPDATE")
                .bind(job_id).fetch_optional(&mut *tx).await.map_err(map_sqlx_error)?;
    }
    let Some(row) = sqlx::query_as::<_, DownloadJobRow>(concat!(
        "SELECT ",
        download_job_columns!(),
        " FROM worker_model_download_jobs WHERE id = $1 FOR UPDATE"
    ))
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx_error)?
    else {
        return Ok(None);
    };
    let current = row.try_into_record()?;
    if transition.expected_statuses == [WorkerDownloadJobStatus::Failed]
        && current.status != WorkerDownloadJobStatus::Failed
    {
        return Ok(None);
    }
    anyhow::ensure!(
        transition.expected_statuses.contains(&current.status),
        "unexpected download job status {}; expected one of {:?}",
        current.status.as_str(),
        transition.expected_statuses
    );
    TransitionDownloadJob::validate_transition(current.status, transition.next_status)?;
    if current.status == WorkerDownloadJobStatus::Failed {
        ensure_download_slot(
            &mut tx,
            &current.worker_id,
            &current.engine_id,
            &current.worker_model_id,
        )
        .await?;
    }

    let next_stage = transition.stage.unwrap_or(current.stage);
    let next_downloaded = downloaded_patch.unwrap_or(current.downloaded_bytes as i64);
    let next_total = total_patch.unwrap_or(current.total_bytes as i64);
    let next_mirror = mirror_patch.unwrap_or(current.selected_mirror);
    let next_retry = if transition.increment_retry_count {
        i32::try_from(current.retry_count.saturating_add(1)).unwrap_or(i32::MAX)
    } else {
        current.retry_count as i32
    };
    let next_error_code = error_code_patch.unwrap_or(current.error_code);
    let next_error_message = transition.error_message.unwrap_or(current.error_message);
    let next_finished = if transition.next_status.is_terminal() {
        Some(utc(now)?)
    } else {
        None
    };

    let updated = sqlx::query_as::<_, DownloadJobRow>(concat!(
        "UPDATE worker_model_download_jobs \
             SET status = $1, stage = $2, downloaded_bytes = $3, total_bytes = $4, \
                 selected_mirror = $5, retry_count = $6, error_code = $7, error_message = $8, \
                 finished_at = $9, updated_at = $10 \
             WHERE id = $11 \
             RETURNING ",
        download_job_columns!()
    ))
    .bind(transition.next_status.as_str())
    .bind(next_stage.map(WorkerDownloadJobStage::as_str))
    .bind(next_downloaded)
    .bind(next_total)
    .bind(next_mirror)
    .bind(next_retry)
    .bind(next_error_code)
    .bind(next_error_message)
    .bind(next_finished)
    .bind(utc(now)?)
    .bind(job_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;
    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(Some(updated.try_into_record()?))
}
