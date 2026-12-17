export type ResourceRange = 'hour' | 'day' | 'month'

export interface ResourceInfo {
  hostname: string | null
  os: string | null
  logical_cpus: number
  memory_total_bytes: number | null
  data_disk_available_bytes: number | null
  container: boolean
  uptime_secs: number
}

export interface Readings {
  host_cpu_percent: number | null
  service_cpu_percent: number | null
  host_memory_bytes: number | null
  service_memory_bytes: number | null
  host_read_bps: number | null
  host_write_bps: number | null
  service_read_bps: number | null
  service_write_bps: number | null
  host_rx_bps: number | null
  host_tx_bps: number | null
}

export interface ResourcePoint {
  at: number
  avg: Readings
  peak: Readings | null
}

export interface ResourceSnapshot {
  info: ResourceInfo
  version: string
  interval_ms: number
  sampled_at: number
  current: Readings
  points: ResourcePoint[]
}
