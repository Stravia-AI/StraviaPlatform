-- Worker 历史硬件负载按单张 GPU 拆分的 1 分钟聚合桶子表（默认保留 7 天）。
-- 通过复合外键级联引用 worker_telemetry_buckets(worker_id, bucket_start_ms) ON DELETE CASCADE，
-- 随父桶清理与节点删除自动回收，不修改或重建任何既有父表。

CREATE TABLE worker_telemetry_gpu_buckets (
    worker_id                     TEXT NOT NULL,
    bucket_start_ms               BIGINT NOT NULL CHECK (bucket_start_ms >= 0 AND bucket_start_ms % 60000 = 0),
    device_id                     TEXT NOT NULL CHECK (length(trim(device_id)) > 0),

    vram_total_bytes              BIGINT CHECK (vram_total_bytes IS NULL OR vram_total_bytes >= 0),
    vram_used_bytes_sum           BIGINT CHECK (vram_used_bytes_sum IS NULL OR vram_used_bytes_sum >= 0),
    vram_used_bytes_max           BIGINT CHECK (vram_used_bytes_max IS NULL OR vram_used_bytes_max >= 0),
    vram_sample_count             BIGINT NOT NULL DEFAULT 0 CHECK (vram_sample_count >= 0),

    gpu_utilization_percent_sum   DOUBLE PRECISION CHECK (gpu_utilization_percent_sum IS NULL OR gpu_utilization_percent_sum >= 0),
    gpu_utilization_percent_max   DOUBLE PRECISION CHECK (gpu_utilization_percent_max IS NULL OR (gpu_utilization_percent_max >= 0 AND gpu_utilization_percent_max <= 100)),
    gpu_utilization_sample_count  BIGINT NOT NULL DEFAULT 0 CHECK (gpu_utilization_sample_count >= 0),

    gpu_temperature_celsius_sum   DOUBLE PRECISION,
    gpu_temperature_celsius_max   DOUBLE PRECISION,
    gpu_temperature_sample_count  BIGINT NOT NULL DEFAULT 0 CHECK (gpu_temperature_sample_count >= 0),

    updated_at                    BIGINT NOT NULL,

    PRIMARY KEY (worker_id, bucket_start_ms, device_id),
    FOREIGN KEY (worker_id, bucket_start_ms)
        REFERENCES worker_telemetry_buckets(worker_id, bucket_start_ms)
        ON DELETE CASCADE,
    CHECK (
        (vram_sample_count = 0 AND vram_used_bytes_sum IS NULL AND vram_used_bytes_max IS NULL)
        OR (vram_sample_count > 0 AND vram_used_bytes_sum IS NOT NULL AND vram_used_bytes_max IS NOT NULL)
    ),
    CHECK (
        (gpu_utilization_sample_count = 0 AND gpu_utilization_percent_sum IS NULL AND gpu_utilization_percent_max IS NULL)
        OR (gpu_utilization_sample_count > 0 AND gpu_utilization_percent_sum IS NOT NULL AND gpu_utilization_percent_max IS NOT NULL)
    ),
    CHECK (
        (gpu_temperature_sample_count = 0 AND gpu_temperature_celsius_sum IS NULL AND gpu_temperature_celsius_max IS NULL)
        OR (gpu_temperature_sample_count > 0 AND gpu_temperature_celsius_sum IS NOT NULL AND gpu_temperature_celsius_max IS NOT NULL)
    )
);
