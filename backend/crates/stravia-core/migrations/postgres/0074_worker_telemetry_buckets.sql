-- Worker 历史硬件负载 1 分钟聚合桶表（默认保留 7 天，由既有 1 小时保留期维护循环分批清理）。
-- 仅新增带外键级联的独立子表与时间索引，不改动或重建任何既有父表。

CREATE TABLE worker_telemetry_buckets (
    worker_id                     TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    bucket_start_ms               BIGINT NOT NULL CHECK (bucket_start_ms >= 0 AND bucket_start_ms % 60000 = 0),
    sample_count                  BIGINT NOT NULL CHECK (sample_count > 0),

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

    ram_total_bytes               BIGINT CHECK (ram_total_bytes IS NULL OR ram_total_bytes >= 0),
    ram_used_bytes_sum            BIGINT CHECK (ram_used_bytes_sum IS NULL OR ram_used_bytes_sum >= 0),
    ram_used_bytes_max            BIGINT CHECK (ram_used_bytes_max IS NULL OR ram_used_bytes_max >= 0),
    ram_sample_count              BIGINT NOT NULL DEFAULT 0 CHECK (ram_sample_count >= 0),

    -- 预留可空 CPU 利用率聚合列；待 stravia-worker 上报后无需二次迁移即可自动记录并点亮前端曲线。
    cpu_utilization_percent_sum   DOUBLE PRECISION CHECK (cpu_utilization_percent_sum IS NULL OR cpu_utilization_percent_sum >= 0),
    cpu_utilization_percent_max   DOUBLE PRECISION CHECK (cpu_utilization_percent_max IS NULL OR (cpu_utilization_percent_max >= 0 AND cpu_utilization_percent_max <= 100)),
    cpu_utilization_sample_count  BIGINT NOT NULL DEFAULT 0 CHECK (cpu_utilization_sample_count >= 0),

    disk_total_bytes              BIGINT CHECK (disk_total_bytes IS NULL OR disk_total_bytes >= 0),
    disk_available_bytes_min      BIGINT CHECK (disk_available_bytes_min IS NULL OR disk_available_bytes_min >= 0),

    slots_total_max               BIGINT NOT NULL DEFAULT 0 CHECK (slots_total_max >= 0),
    slots_used_sum                BIGINT NOT NULL DEFAULT 0 CHECK (slots_used_sum >= 0),
    slots_used_max                BIGINT NOT NULL DEFAULT 0 CHECK (slots_used_max >= 0),
    active_tasks_sum              BIGINT NOT NULL DEFAULT 0 CHECK (active_tasks_sum >= 0),
    active_tasks_max              BIGINT NOT NULL DEFAULT 0 CHECK (active_tasks_max >= 0),
    queued_tasks_sum              BIGINT NOT NULL DEFAULT 0 CHECK (queued_tasks_sum >= 0),
    queued_tasks_max              BIGINT NOT NULL DEFAULT 0 CHECK (queued_tasks_max >= 0),
    active_downloads_max          BIGINT NOT NULL DEFAULT 0 CHECK (active_downloads_max >= 0),

    updated_at                    BIGINT NOT NULL,

    PRIMARY KEY (worker_id, bucket_start_ms),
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
    ),
    CHECK (
        (ram_sample_count = 0 AND ram_used_bytes_sum IS NULL AND ram_used_bytes_max IS NULL)
        OR (ram_sample_count > 0 AND ram_used_bytes_sum IS NOT NULL AND ram_used_bytes_max IS NOT NULL)
    ),
    CHECK (
        (cpu_utilization_sample_count = 0 AND cpu_utilization_percent_sum IS NULL AND cpu_utilization_percent_max IS NULL)
        OR (cpu_utilization_sample_count > 0 AND cpu_utilization_percent_sum IS NOT NULL AND cpu_utilization_percent_max IS NOT NULL)
    )
);

CREATE INDEX idx_worker_telemetry_buckets_bucket_start
    ON worker_telemetry_buckets (bucket_start_ms);
