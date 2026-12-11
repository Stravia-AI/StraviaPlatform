import type { ApiKeySpend } from './money'

export interface ApiKey {
  id: string
  key: string
  name: string
  project_id: string
  project_name?: string
  rpm_limit: number | null
  /** Decimal string in the current display currency; null means unlimited. */
  spend_limit?: string | null
  spend?: ApiKeySpend
  /** 剩余可消费金额（展示币种，已消费超出上限时为 "0"）；不限时为 null。 */
  spend_available?: string | null
  is_enabled: boolean
  transparent_injection_enabled: boolean
  expires_at?: string | null
  created_at: string
  updated_at: string
}

export interface CreateApiKey {
  key?: string
  name: string
  project_id?: string
  rpm_limit?: number | null
  spend_limit?: string | null
  transparent_injection_enabled: boolean
  expires_at?: string
}

export interface UpdateApiKey {
  key?: string
  name?: string
  project_id?: string
  rpm_limit?: number | null
  spend_limit?: string | null
  is_enabled?: boolean
  transparent_injection_enabled?: boolean
  expires_at?: string
}
