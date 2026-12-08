import { describe, expect, it } from 'bun:test'

import type { WorkerDetailView, WorkerSseEvent, WorkerTelemetryHistoryView } from '../src/lib/types/worker.js'
import {
  applyWorkerTelemetrySseToHistory,
  buildWorkerTelemetryChartDataset,
} from '../src/lib/worker-telemetry-history.js'

const GIB = 1024 * 1024 * 1024

function makeHistory(overrides: Partial<WorkerTelemetryHistoryView> = {}): WorkerTelemetryHistoryView {
  const end = 1_750_000_000_000
  return {
    worker_id: 'wrk_1',
    window: '1h',
    start_ms: end - 3_600_000,
    end_ms: end,
    step_ms: 15_000,
    retention_days: 7,
    has_gpu: true,
    gpu_count: 1,
    has_cpu_utilization: false,
    vram_total_bytes: 24 * GIB,
    ram_total_bytes: 64 * GIB,
    disk_total_bytes: 500 * GIB,
    points: [],
    ...overrides,
  }
}

describe('buildWorkerTelemetryChartDataset', () => {
  it('inserts explicit null gaps across offline intervals and computes peaks', () => {
    const t0 = 1_750_000_000_000 - 10 * 60_000
    const history = makeHistory({
      points: [
        {
          timestamp_ms: t0,
          resolution: '15s',
          sample_count: 1,
          vram_total_bytes: 24 * GIB,
          vram_used_bytes_avg: 12 * GIB,
          vram_used_bytes_max: 12 * GIB,
          gpu_utilization_percent_avg: 50,
          gpu_utilization_percent_max: 50,
          gpu_temperature_celsius_avg: 60,
          gpu_temperature_celsius_max: 60,
          ram_total_bytes: 64 * GIB,
          ram_used_bytes_avg: 16 * GIB,
          ram_used_bytes_max: 16 * GIB,
          slots_total_max: 4,
          slots_used_avg: 2,
          slots_used_max: 2,
          active_tasks_avg: 1,
          active_tasks_max: 1,
          queued_tasks_avg: 0,
          queued_tasks_max: 0,
          active_downloads_max: 0,
        },
        // 5-minute offline gap (> 75s threshold for 15s samples)
        {
          timestamp_ms: t0 + 5 * 60_000,
          resolution: '15s',
          sample_count: 1,
          vram_total_bytes: 24 * GIB,
          vram_used_bytes_avg: 18 * GIB,
          vram_used_bytes_max: 18 * GIB,
          gpu_utilization_percent_avg: 92,
          gpu_utilization_percent_max: 92,
          gpu_temperature_celsius_avg: 74,
          gpu_temperature_celsius_max: 74,
          ram_total_bytes: 64 * GIB,
          ram_used_bytes_avg: 32 * GIB,
          ram_used_bytes_max: 32 * GIB,
          slots_total_max: 4,
          slots_used_avg: 4,
          slots_used_max: 4,
          active_tasks_avg: 3,
          active_tasks_max: 3,
          queued_tasks_avg: 1,
          queued_tasks_max: 1,
          active_downloads_max: 0,
        },
      ],
    })

    const dataset = buildWorkerTelemetryChartDataset(history)
    expect(dataset.points).toHaveLength(3)
    expect(dataset.points[1].isGap).toBe(true)
    expect(dataset.points[1].vramPercentAvg).toBeNull()
    expect(dataset.points[1].gpuUtilAvg).toBeNull()
    expect(dataset.points[1].slotsUsedMax).toBeNull()

    expect(dataset.summary.peakVramPercent).toBe(75)
    expect(dataset.summary.peakGpuUtilPercent).toBe(92)
    expect(dataset.summary.peakGpuTempCelsius).toBe(74)
    expect(dataset.summary.peakRamPercent).toBe(50)
    expect(dataset.summary.peakSlotsUsed).toBe(4)
    expect(dataset.summary.maxSlotsTotal).toBe(4)
    expect(dataset.summary.peakActiveTasks).toBe(3)
    expect(dataset.summary.hasCpuSeries).toBe(false)
  })

  it('auto-lights-up CPU series when backend begins reporting cpu_utilization_percent', () => {
    const t0 = 1_750_000_000_000 - 60_000
    const history = makeHistory({
      has_gpu: false,
      gpu_count: 0,
      has_cpu_utilization: true,
      vram_total_bytes: null,
      points: [
        {
          timestamp_ms: t0,
          resolution: '15s',
          sample_count: 1,
          ram_total_bytes: 64 * GIB,
          ram_used_bytes_avg: 32 * GIB,
          ram_used_bytes_max: 32 * GIB,
          cpu_utilization_percent_avg: 48.5,
          cpu_utilization_percent_max: 62.0,
          slots_total_max: 2,
          slots_used_avg: 1,
          slots_used_max: 1,
          active_tasks_avg: 1,
          active_tasks_max: 1,
          queued_tasks_avg: 0,
          queued_tasks_max: 0,
          active_downloads_max: 0,
        },
      ],
    })

    const dataset = buildWorkerTelemetryChartDataset(history)
    expect(dataset.summary.hasGpu).toBe(false)
    expect(dataset.summary.hasRamSeries).toBe(true)
    expect(dataset.summary.hasCpuSeries).toBe(true)
    expect(dataset.summary.peakCpuUtilPercent).toBe(62)
  })
})

describe('applyWorkerTelemetrySseToHistory', () => {
  it('merges sub-10s capacity burst into latest 15s point and appends on next heartbeat', () => {
    const t0 = 1_750_000_000_000
    const initial = makeHistory({
      end_ms: t0,
      start_ms: t0 - 3_600_000,
      points: [
        {
          timestamp_ms: t0,
          resolution: '15s',
          sample_count: 1,
          vram_total_bytes: 24 * GIB,
          vram_used_bytes_avg: 8 * GIB,
          vram_used_bytes_max: 8 * GIB,
          gpu_utilization_percent_avg: 30,
          gpu_utilization_percent_max: 30,
          gpu_temperature_celsius_avg: 55,
          gpu_temperature_celsius_max: 55,
          ram_total_bytes: 64 * GIB,
          ram_used_bytes_avg: 16 * GIB,
          ram_used_bytes_max: 16 * GIB,
          slots_total_max: 4,
          slots_used_avg: 1,
          slots_used_max: 1,
          active_tasks_avg: 1,
          active_tasks_max: 1,
          queued_tasks_avg: 0,
          queued_tasks_max: 0,
          active_downloads_max: 0,
        },
      ],
    })

    const workerStub = {
      id: 'wrk_1',
      active_task_ids: ['t1', 't2', 't3'],
      hardware_snapshot: {
        os: 'linux',
        arch: 'x86_64',
        cpu_model: 'EPYC',
        cpu_cores: 16,
        total_memory_bytes: 64 * GIB,
        available_memory_bytes: 48 * GIB,
        gpu_devices: [
          {
            device_id: 'gpu-0',
            vendor: 'NVIDIA',
            name: 'RTX 4090',
            backend: 'cuda',
            total_vram_bytes: 24 * GIB,
            free_vram_bytes: 16 * GIB,
          },
        ],
        storage: { runtime_root_total_bytes: 500 * GIB, runtime_root_available_bytes: 300 * GIB },
      },
    } as unknown as WorkerDetailView

    // 3s later: CapacityUpdate burst raises slots_used_max without adding a duplicate point.
    const burstEvent: WorkerSseEvent = {
      type: 'worker_telemetry',
      payload: {
        worker_id: 'wrk_1',
        telemetry: null,
        capability_slots: [{ capability: 'tts', total_slots: 4, used_slots: 4, available_slots: 0, loaded_models: [] }],
        timestamp_ms: t0 + 3_000,
      },
    }
    const afterBurst = applyWorkerTelemetrySseToHistory(initial, workerStub, burstEvent)
    expect(afterBurst.points).toHaveLength(1)
    expect(afterBurst.points[0].slots_used_max).toBe(4)
    expect(afterBurst.points[0].active_tasks_max).toBe(3)
    expect(afterBurst.points[0].gpu_utilization_percent_avg).toBe(30)

    // 15s later: Heartbeat appends a new 15s point.
    const hbEvent: WorkerSseEvent = {
      type: 'worker_telemetry',
      payload: {
        worker_id: 'wrk_1',
        telemetry: {
          gpu_devices: [
            {
              device_id: 'gpu-0',
              used_vram_bytes: 14 * GIB,
              free_vram_bytes: 10 * GIB,
              utilization_percent: 82,
              temperature_celsius: 71,
            },
          ],
          available_memory_bytes: 40 * GIB,
          runtime_root_available_bytes: 295 * GIB,
          active_tasks: 2,
          queued_tasks: 0,
          active_downloads: 0,
        },
        capability_slots: [{ capability: 'tts', total_slots: 4, used_slots: 2, available_slots: 2, loaded_models: [] }],
        timestamp_ms: t0 + 15_000,
      },
    }
    const afterHb = applyWorkerTelemetrySseToHistory(afterBurst, workerStub, hbEvent)
    expect(afterHb.points).toHaveLength(2)
    expect(afterHb.points[1].gpu_utilization_percent_avg).toBe(82)
    expect(afterHb.points[1].vram_used_bytes_avg).toBe(14 * GIB)
    expect(afterHb.points[1].ram_used_bytes_avg).toBe(24 * GIB)

    // Non-1h windows ignore SSE mutations to avoid mixing raw samples into rolled-up windows.
    const sixHour = makeHistory({ window: '6h', points: initial.points })
    expect(applyWorkerTelemetrySseToHistory(sixHour, workerStub, hbEvent)).toBe(sixHour)
  })

  it('projects per-GPU series when a specific GPU is selected and preserves per-GPU SSE slices', () => {
    const t0 = 1_750_000_000_000 - 120_000
    const dualHistory = makeHistory({
      gpu_count: 2,
      vram_total_bytes: 32 * GIB,
      gpu_devices: [
        { device_id: 'gpu-0', name: 'NVIDIA Tesla V100-SXM2-16GB', backend: 'cuda', vram_total_bytes: 16 * GIB },
        { device_id: 'gpu-1', name: 'NVIDIA Tesla V100-SXM2-16GB', backend: 'cuda', vram_total_bytes: 16 * GIB },
      ],
      points: [
        {
          timestamp_ms: t0,
          resolution: '15s',
          sample_count: 1,
          vram_total_bytes: 32 * GIB,
          vram_used_bytes_avg: 16 * GIB,
          vram_used_bytes_max: 16 * GIB,
          gpu_utilization_percent_avg: 90,
          gpu_utilization_percent_max: 90,
          gpu_temperature_celsius_avg: 74,
          gpu_temperature_celsius_max: 74,
          ram_total_bytes: 64 * GIB,
          ram_used_bytes_avg: 16 * GIB,
          ram_used_bytes_max: 16 * GIB,
          slots_total_max: 4,
          slots_used_avg: 2,
          slots_used_max: 2,
          active_tasks_avg: 2,
          active_tasks_max: 2,
          queued_tasks_avg: 0,
          queued_tasks_max: 0,
          active_downloads_max: 0,
          gpu_devices: [
            {
              device_id: 'gpu-0',
              vram_total_bytes: 16 * GIB,
              vram_used_bytes_avg: 4 * GIB,
              vram_used_bytes_max: 4 * GIB,
              gpu_utilization_percent_avg: 20,
              gpu_utilization_percent_max: 20,
              gpu_temperature_celsius_avg: 48,
              gpu_temperature_celsius_max: 48,
            },
            {
              device_id: 'gpu-1',
              vram_total_bytes: 16 * GIB,
              vram_used_bytes_avg: 12 * GIB,
              vram_used_bytes_max: 12 * GIB,
              gpu_utilization_percent_avg: 90,
              gpu_utilization_percent_max: 90,
              gpu_temperature_celsius_avg: 74,
              gpu_temperature_celsius_max: 74,
            },
          ],
        },
      ],
    })

    const allDataset = buildWorkerTelemetryChartDataset(dualHistory, 'all')
    expect(allDataset.summary.peakVramPercent).toBe(50)
    expect(allDataset.summary.peakGpuUtilPercent).toBe(90)

    const gpu0Dataset = buildWorkerTelemetryChartDataset(dualHistory, 'gpu-0')
    expect(gpu0Dataset.summary.selectedGpuId).toBe('gpu-0')
    expect(gpu0Dataset.summary.hasSelectedGpuSamples).toBe(true)
    expect(gpu0Dataset.summary.vramTotalBytes).toBe(16 * GIB)
    expect(gpu0Dataset.summary.peakVramPercent).toBe(25)
    expect(gpu0Dataset.summary.peakGpuUtilPercent).toBe(20)
    expect(gpu0Dataset.summary.peakGpuTempCelsius).toBe(48)

    const gpu1Dataset = buildWorkerTelemetryChartDataset(dualHistory, 'gpu-1')
    expect(gpu1Dataset.summary.peakVramPercent).toBe(75)
    expect(gpu1Dataset.summary.peakGpuUtilPercent).toBe(90)
    expect(gpu1Dataset.summary.peakGpuTempCelsius).toBe(74)

    // Live SSE heartbeat appends per-GPU slices for multi-GPU workers
    const workerDual = {
      id: 'wrk_1',
      active_task_ids: ['t1'],
      hardware_snapshot: {
        os: 'linux',
        arch: 'x86_64',
        cpu_model: 'EPYC',
        cpu_cores: 32,
        total_memory_bytes: 64 * GIB,
        available_memory_bytes: 48 * GIB,
        gpu_devices: [
          {
            device_id: 'gpu-0',
            vendor: 'NVIDIA',
            name: 'NVIDIA Tesla V100-SXM2-16GB',
            backend: 'cuda',
            total_vram_bytes: 16 * GIB,
            free_vram_bytes: 8 * GIB,
          },
          {
            device_id: 'gpu-1',
            vendor: 'NVIDIA',
            name: 'NVIDIA Tesla V100-SXM2-16GB',
            backend: 'cuda',
            total_vram_bytes: 16 * GIB,
            free_vram_bytes: 14 * GIB,
          },
        ],
        storage: { runtime_root_total_bytes: 500 * GIB, runtime_root_available_bytes: 300 * GIB },
      },
    } as unknown as WorkerDetailView

    const updated = applyWorkerTelemetrySseToHistory(dualHistory, workerDual, {
      type: 'worker_telemetry',
      payload: {
        worker_id: 'wrk_1',
        telemetry: {
          gpu_devices: [
            {
              device_id: 'gpu-0',
              used_vram_bytes: 8 * GIB,
              free_vram_bytes: 8 * GIB,
              utilization_percent: 65,
              temperature_celsius: 62,
            },
            {
              device_id: 'gpu-1',
              used_vram_bytes: 2 * GIB,
              free_vram_bytes: 14 * GIB,
              utilization_percent: 10,
              temperature_celsius: 44,
            },
          ],
          available_memory_bytes: 48 * GIB,
          runtime_root_available_bytes: 300 * GIB,
          active_tasks: 1,
          queued_tasks: 0,
          active_downloads: 0,
        },
        capability_slots: [{ capability: 'tts', total_slots: 4, used_slots: 1, available_slots: 3, loaded_models: [] }],
        timestamp_ms: t0 + 15_000,
      },
    })

    const gpu0After = buildWorkerTelemetryChartDataset(updated, 'gpu-0')
    expect(gpu0After.points).toHaveLength(2)
    expect(gpu0After.points[1].vramPercentAvg).toBe(50)
    expect(gpu0After.points[1].gpuUtilAvg).toBe(65)
    expect(gpu0After.summary.peakGpuUtilPercent).toBe(65)
  })
})
