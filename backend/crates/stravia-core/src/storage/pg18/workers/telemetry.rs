use super::*;

pub(super) async fn upsert_worker_telemetry_bucket(
    store: &Pg18DomainStore,
    bucket: &WorkerTelemetryBucketRecord,
) -> anyhow::Result<()> {
    bucket.validate()?;
    let sample_count = i64::try_from(bucket.sample_count).context("sample_count overflow")?;
    let vram_total_bytes = bucket
        .vram_total_bytes
        .map(i64::try_from)
        .transpose()
        .context("vram_total_bytes overflow")?;
    let vram_used_bytes_sum = bucket
        .vram_used_bytes_sum
        .map(i64::try_from)
        .transpose()
        .context("vram_used_bytes_sum overflow")?;
    let vram_used_bytes_max = bucket
        .vram_used_bytes_max
        .map(i64::try_from)
        .transpose()
        .context("vram_used_bytes_max overflow")?;
    let vram_sample_count =
        i64::try_from(bucket.vram_sample_count).context("vram_sample_count overflow")?;
    let gpu_utilization_sample_count = i64::try_from(bucket.gpu_utilization_sample_count)
        .context("gpu_utilization_sample_count overflow")?;
    let gpu_temperature_sample_count = i64::try_from(bucket.gpu_temperature_sample_count)
        .context("gpu_temperature_sample_count overflow")?;
    let ram_total_bytes = bucket
        .ram_total_bytes
        .map(i64::try_from)
        .transpose()
        .context("ram_total_bytes overflow")?;
    let ram_used_bytes_sum = bucket
        .ram_used_bytes_sum
        .map(i64::try_from)
        .transpose()
        .context("ram_used_bytes_sum overflow")?;
    let ram_used_bytes_max = bucket
        .ram_used_bytes_max
        .map(i64::try_from)
        .transpose()
        .context("ram_used_bytes_max overflow")?;
    let ram_sample_count =
        i64::try_from(bucket.ram_sample_count).context("ram_sample_count overflow")?;
    let cpu_utilization_sample_count = i64::try_from(bucket.cpu_utilization_sample_count)
        .context("cpu_utilization_sample_count overflow")?;
    let disk_total_bytes = bucket
        .disk_total_bytes
        .map(i64::try_from)
        .transpose()
        .context("disk_total_bytes overflow")?;
    let disk_available_bytes_min = bucket
        .disk_available_bytes_min
        .map(i64::try_from)
        .transpose()
        .context("disk_available_bytes_min overflow")?;
    let slots_used_sum = i64::try_from(bucket.slots_used_sum).context("slots_used_sum overflow")?;
    let active_tasks_sum =
        i64::try_from(bucket.active_tasks_sum).context("active_tasks_sum overflow")?;
    let queued_tasks_sum =
        i64::try_from(bucket.queued_tasks_sum).context("queued_tasks_sum overflow")?;

    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    sqlx::query("SET LOCAL synchronous_commit = off")
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    sqlx::query("SELECT id FROM workers WHERE id=$1 FOR KEY SHARE")
        .bind(&bucket.worker_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    sqlx::query(
            "INSERT INTO worker_telemetry_buckets AS b ( \
                 worker_id, bucket_start, sample_count, \
                 vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                 gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                 gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                 ram_total_bytes, ram_used_bytes_sum, ram_used_bytes_max, ram_sample_count, \
                 cpu_utilization_percent_sum, cpu_utilization_percent_max, cpu_utilization_sample_count, \
                 disk_total_bytes, disk_available_bytes_min, \
                 slots_total_max, slots_used_sum, slots_used_max, \
                 active_tasks_sum, active_tasks_max, queued_tasks_sum, queued_tasks_max, \
                 active_downloads_max, updated_at \
             ) VALUES ( \
                 $1, $2, $3, \
                 $4, $5, $6, $7, \
                 $8, $9, $10, \
                 $11, $12, $13, \
                 $14, $15, $16, $17, \
                 $18, $19, $20, \
                 $21, $22, \
                 $23, $24, $25, \
                 $26, $27, $28, $29, \
                 $30, $31 \
             ) \
             ON CONFLICT (worker_id, bucket_start) DO UPDATE SET \
                 sample_count = b.sample_count + EXCLUDED.sample_count, \
                 vram_total_bytes = COALESCE(EXCLUDED.vram_total_bytes, b.vram_total_bytes), \
                 vram_used_bytes_sum = COALESCE(b.vram_used_bytes_sum + EXCLUDED.vram_used_bytes_sum, b.vram_used_bytes_sum, EXCLUDED.vram_used_bytes_sum), \
                 vram_used_bytes_max = GREATEST(b.vram_used_bytes_max, EXCLUDED.vram_used_bytes_max), \
                 vram_sample_count = b.vram_sample_count + EXCLUDED.vram_sample_count, \
                 gpu_utilization_percent_sum = COALESCE(b.gpu_utilization_percent_sum + EXCLUDED.gpu_utilization_percent_sum, b.gpu_utilization_percent_sum, EXCLUDED.gpu_utilization_percent_sum), \
                 gpu_utilization_percent_max = GREATEST(b.gpu_utilization_percent_max, EXCLUDED.gpu_utilization_percent_max), \
                 gpu_utilization_sample_count = b.gpu_utilization_sample_count + EXCLUDED.gpu_utilization_sample_count, \
                 gpu_temperature_celsius_sum = COALESCE(b.gpu_temperature_celsius_sum + EXCLUDED.gpu_temperature_celsius_sum, b.gpu_temperature_celsius_sum, EXCLUDED.gpu_temperature_celsius_sum), \
                 gpu_temperature_celsius_max = GREATEST(b.gpu_temperature_celsius_max, EXCLUDED.gpu_temperature_celsius_max), \
                 gpu_temperature_sample_count = b.gpu_temperature_sample_count + EXCLUDED.gpu_temperature_sample_count, \
                 ram_total_bytes = COALESCE(EXCLUDED.ram_total_bytes, b.ram_total_bytes), \
                 ram_used_bytes_sum = COALESCE(b.ram_used_bytes_sum + EXCLUDED.ram_used_bytes_sum, b.ram_used_bytes_sum, EXCLUDED.ram_used_bytes_sum), \
                 ram_used_bytes_max = GREATEST(b.ram_used_bytes_max, EXCLUDED.ram_used_bytes_max), \
                 ram_sample_count = b.ram_sample_count + EXCLUDED.ram_sample_count, \
                 cpu_utilization_percent_sum = COALESCE(b.cpu_utilization_percent_sum + EXCLUDED.cpu_utilization_percent_sum, b.cpu_utilization_percent_sum, EXCLUDED.cpu_utilization_percent_sum), \
                 cpu_utilization_percent_max = GREATEST(b.cpu_utilization_percent_max, EXCLUDED.cpu_utilization_percent_max), \
                 cpu_utilization_sample_count = b.cpu_utilization_sample_count + EXCLUDED.cpu_utilization_sample_count, \
                 disk_total_bytes = COALESCE(EXCLUDED.disk_total_bytes, b.disk_total_bytes), \
                 disk_available_bytes_min = LEAST(b.disk_available_bytes_min, EXCLUDED.disk_available_bytes_min), \
                 slots_total_max = GREATEST(b.slots_total_max, EXCLUDED.slots_total_max), \
                 slots_used_sum = b.slots_used_sum + EXCLUDED.slots_used_sum, \
                 slots_used_max = GREATEST(b.slots_used_max, EXCLUDED.slots_used_max), \
                 active_tasks_sum = b.active_tasks_sum + EXCLUDED.active_tasks_sum, \
                 active_tasks_max = GREATEST(b.active_tasks_max, EXCLUDED.active_tasks_max), \
                 queued_tasks_sum = b.queued_tasks_sum + EXCLUDED.queued_tasks_sum, \
                 queued_tasks_max = GREATEST(b.queued_tasks_max, EXCLUDED.queued_tasks_max), \
                 active_downloads_max = GREATEST(b.active_downloads_max, EXCLUDED.active_downloads_max), \
                 updated_at = GREATEST(b.updated_at, EXCLUDED.updated_at)",
        )
        .bind(&bucket.worker_id)
        .bind(utc(bucket.bucket_start_ms)?)
        .bind(sample_count)
        .bind(vram_total_bytes)
        .bind(vram_used_bytes_sum)
        .bind(vram_used_bytes_max)
        .bind(vram_sample_count)
        .bind(bucket.gpu_utilization_percent_sum)
        .bind(bucket.gpu_utilization_percent_max)
        .bind(gpu_utilization_sample_count)
        .bind(bucket.gpu_temperature_celsius_sum)
        .bind(bucket.gpu_temperature_celsius_max)
        .bind(gpu_temperature_sample_count)
        .bind(ram_total_bytes)
        .bind(ram_used_bytes_sum)
        .bind(ram_used_bytes_max)
        .bind(ram_sample_count)
        .bind(bucket.cpu_utilization_percent_sum)
        .bind(bucket.cpu_utilization_percent_max)
        .bind(cpu_utilization_sample_count)
        .bind(disk_total_bytes)
        .bind(disk_available_bytes_min)
        .bind(i64::from(bucket.slots_total_max))
        .bind(slots_used_sum)
        .bind(i64::from(bucket.slots_used_max))
        .bind(active_tasks_sum)
        .bind(i64::from(bucket.active_tasks_max))
        .bind(queued_tasks_sum)
        .bind(i64::from(bucket.queued_tasks_max))
        .bind(i64::from(bucket.active_downloads_max))
        .bind(utc(bucket.updated_at)?)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;

    for gpu in &bucket.gpu_devices {
        let gpu_vram_total = gpu
            .vram_total_bytes
            .map(i64::try_from)
            .transpose()
            .context("gpu vram_total_bytes overflow")?;
        let gpu_vram_sum = gpu
            .vram_used_bytes_sum
            .map(i64::try_from)
            .transpose()
            .context("gpu vram_used_bytes_sum overflow")?;
        let gpu_vram_max = gpu
            .vram_used_bytes_max
            .map(i64::try_from)
            .transpose()
            .context("gpu vram_used_bytes_max overflow")?;
        let gpu_vram_cnt =
            i64::try_from(gpu.vram_sample_count).context("gpu vram_sample_count overflow")?;
        let gpu_util_cnt = i64::try_from(gpu.gpu_utilization_sample_count)
            .context("gpu utilization_sample_count overflow")?;
        let gpu_temp_cnt = i64::try_from(gpu.gpu_temperature_sample_count)
            .context("gpu temperature_sample_count overflow")?;

        sqlx::query(
                "INSERT INTO worker_telemetry_gpu_buckets AS b ( \
                     worker_id, bucket_start, device_id, \
                     vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                     gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                     gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                     updated_at \
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
                 ON CONFLICT (worker_id, bucket_start, device_id) DO UPDATE SET \
                     vram_total_bytes = COALESCE(EXCLUDED.vram_total_bytes, b.vram_total_bytes), \
                     vram_used_bytes_sum = COALESCE(b.vram_used_bytes_sum + EXCLUDED.vram_used_bytes_sum, b.vram_used_bytes_sum, EXCLUDED.vram_used_bytes_sum), \
                     vram_used_bytes_max = GREATEST(b.vram_used_bytes_max, EXCLUDED.vram_used_bytes_max), \
                     vram_sample_count = b.vram_sample_count + EXCLUDED.vram_sample_count, \
                     gpu_utilization_percent_sum = COALESCE(b.gpu_utilization_percent_sum + EXCLUDED.gpu_utilization_percent_sum, b.gpu_utilization_percent_sum, EXCLUDED.gpu_utilization_percent_sum), \
                     gpu_utilization_percent_max = GREATEST(b.gpu_utilization_percent_max, EXCLUDED.gpu_utilization_percent_max), \
                     gpu_utilization_sample_count = b.gpu_utilization_sample_count + EXCLUDED.gpu_utilization_sample_count, \
                     gpu_temperature_celsius_sum = COALESCE(b.gpu_temperature_celsius_sum + EXCLUDED.gpu_temperature_celsius_sum, b.gpu_temperature_celsius_sum, EXCLUDED.gpu_temperature_celsius_sum), \
                     gpu_temperature_celsius_max = GREATEST(b.gpu_temperature_celsius_max, EXCLUDED.gpu_temperature_celsius_max), \
                     gpu_temperature_sample_count = b.gpu_temperature_sample_count + EXCLUDED.gpu_temperature_sample_count, \
                     updated_at = GREATEST(b.updated_at, EXCLUDED.updated_at)",
            )
            .bind(&bucket.worker_id)
            .bind(utc(bucket.bucket_start_ms)?)
            .bind(&gpu.device_id)
            .bind(gpu_vram_total)
            .bind(gpu_vram_sum)
            .bind(gpu_vram_max)
            .bind(gpu_vram_cnt)
            .bind(gpu.gpu_utilization_percent_sum)
            .bind(gpu.gpu_utilization_percent_max)
            .bind(gpu_util_cnt)
            .bind(gpu.gpu_temperature_celsius_sum)
            .bind(gpu.gpu_temperature_celsius_max)
            .bind(gpu_temp_cnt)
            .bind(utc(bucket.updated_at)?)
            .execute(&mut *tx)
            .await.map_err(map_sqlx_error)?;
    }

    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(())
}

pub(super) async fn list_worker_telemetry_buckets(
    store: &Pg18DomainStore,
    worker_id: &str,
    start_ms: i64,
    end_ms: i64,
) -> anyhow::Result<Vec<WorkerTelemetryBucketRecord>> {
    if end_ms < start_ms
        || end_ms < PG_MIN_MS
        || start_ms > DateTime::<Utc>::MAX_UTC.timestamp_millis()
    {
        return Ok(Vec::new());
    }
    let start = utc(start_ms.max(PG_MIN_MS))?;
    let end = upper_bound(end_ms);
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    let rows = sqlx::query_as::<_, WorkerTelemetryBucketRow>(
            "SELECT worker_id, (extract(epoch FROM bucket_start)*1000)::bigint AS bucket_start_ms, sample_count, \
                    vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                    gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                    gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count, \
                    ram_total_bytes, ram_used_bytes_sum, ram_used_bytes_max, ram_sample_count, \
                    cpu_utilization_percent_sum, cpu_utilization_percent_max, cpu_utilization_sample_count, \
                    disk_total_bytes, disk_available_bytes_min, \
                    slots_total_max, slots_used_sum, slots_used_max, \
                    active_tasks_sum, active_tasks_max, queued_tasks_sum, queued_tasks_max, \
                    active_downloads_max, floor(extract(epoch FROM updated_at)*1000)::bigint AS updated_at \
             FROM worker_telemetry_buckets \
             WHERE worker_id = $1 AND bucket_start >= $2 AND bucket_start <= $3 \
             ORDER BY bucket_start ASC",
        )
        .bind(worker_id)
        .bind(start)
        .bind(end)
        .fetch_all(&mut *tx)
        .await.map_err(map_sqlx_error)?;
    let mut records: Vec<WorkerTelemetryBucketRecord> = rows
        .into_iter()
        .map(WorkerTelemetryBucketRow::try_into_record)
        .collect::<anyhow::Result<Vec<_>>>()?;

    if !records.is_empty() {
        let gpu_rows = sqlx::query_as::<_, WorkerTelemetryGpuBucketRow>(
                "SELECT (extract(epoch FROM bucket_start)*1000)::bigint AS bucket_start_ms, device_id, \
                        vram_total_bytes, vram_used_bytes_sum, vram_used_bytes_max, vram_sample_count, \
                        gpu_utilization_percent_sum, gpu_utilization_percent_max, gpu_utilization_sample_count, \
                        gpu_temperature_celsius_sum, gpu_temperature_celsius_max, gpu_temperature_sample_count \
                 FROM worker_telemetry_gpu_buckets \
                 WHERE worker_id = $1 AND bucket_start >= $2 AND bucket_start <= $3 \
                 ORDER BY bucket_start ASC, device_id ASC",
            )
            .bind(worker_id)
            .bind(start)
            .bind(end)
            .fetch_all(&mut *tx)
            .await.map_err(map_sqlx_error)?;

        let mut idx_by_ts: std::collections::HashMap<i64, usize> =
            std::collections::HashMap::with_capacity(records.len());
        for (idx, rec) in records.iter().enumerate() {
            idx_by_ts.insert(rec.bucket_start_ms, idx);
        }
        for gpu_row in gpu_rows {
            let ts = gpu_row.bucket_start_ms;
            let gpu_rec = gpu_row.try_into_record()?;
            if let Some(&idx) = idx_by_ts.get(&ts) {
                records[idx].gpu_devices.push(gpu_rec);
            }
        }
    }

    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(records)
}

pub(super) async fn sweep_worker_telemetry_buckets(
    store: &Pg18DomainStore,
    before_ms: i64,
    limit: u64,
) -> anyhow::Result<u64> {
    if limit == 0 {
        return Ok(0);
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    sqlx::query("SET LOCAL synchronous_commit = off")
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
    let res = sqlx::query(
        "WITH victims AS ( \
                 SELECT worker_id, bucket_start \
                 FROM worker_telemetry_buckets \
                 WHERE bucket_start < $1 \
                 ORDER BY bucket_start ASC, worker_id ASC \
                 LIMIT $2 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             DELETE FROM worker_telemetry_buckets b \
             USING victims v \
             WHERE b.worker_id = v.worker_id AND b.bucket_start = v.bucket_start",
    )
    .bind(upper_bound(before_ms))
    .bind(limit_i64)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;
    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(res.rows_affected())
}
