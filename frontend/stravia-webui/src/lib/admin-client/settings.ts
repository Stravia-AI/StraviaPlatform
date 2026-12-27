export interface ArtifactS3Settings {
  endpoint: string
  region: string
  bucket: string
  access_key_id: string
  secret_access_key: string
  session_token: string | null
  credentials_expires_at: number | null
}

export interface OutboundProxyEntry {
  has_credentials?: boolean
  id: string
  name: string
  url: string
}

export interface ProxySettings {
  revision: number
  proxies: OutboundProxyEntry[]
}

export interface SystemProxySummary {
  source: 'os' | 'env'
  detected_url: string | null
}

export interface ProxyIpProbeGroup {
  ip: string
  country_code: string | null
  services: string[]
}

export interface ProxyIpProbeResult {
  groups: ProxyIpProbeGroup[]
  failed_services: string[]
  total_services: number
  probed_at: string
}

export interface ProxyIpProbeRequest {
  proxy_mode?: string
  url?: string
}

export const PROXY_MODE_NONE = 'none'
export const PROXY_MODE_SYSTEM = 'system'

export interface ImageCompressionSettings {
  enabled: boolean
  tool_results_static: boolean
  budget_watermark: boolean
  min_source_bytes: number
  max_edge: number
  jpeg_quality: number
  trigger_total_bytes: number
  target_total_bytes: number
  keep_recent_turns: number
}

export const DEFAULT_IMAGE_COMPRESSION_SETTINGS: ImageCompressionSettings = {
  enabled: true,
  tool_results_static: true,
  budget_watermark: true,
  min_source_bytes: 256 * 1024,
  max_edge: 1568,
  jpeg_quality: 80,
  trigger_total_bytes: 24 * 1024 * 1024,
  target_total_bytes: 16 * 1024 * 1024,
  keep_recent_turns: 2,
}

export interface ArtifactSettings {
  revision: number
  worker_s3_presigned_downloads: boolean
  client_base_url: string
  external_signed_downloads: boolean
  file_public_base_url: string | null
  s3: ArtifactS3Settings | null
  image_compression: ImageCompressionSettings
}
