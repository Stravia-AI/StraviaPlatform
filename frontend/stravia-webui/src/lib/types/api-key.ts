import type { ApiKeySpend, SpendResetPolicy } from './money'

export interface ApiKey {
  id: string
  key: string
  name: string
  project_id: string
  project_name?: string
  rpm_limit: number | null
  /** Decimal string in the current display currency; null means unlimited. */
  spend_limit?: string | null
  /** Omitted on unchanged updates; null disables automatic resets. */
  spend_reset_policy?: SpendResetPolicy | null
  spend?: ApiKeySpend
  /** 剩余可消费金额（展示币种，已消费超出上限时为 "0"）；不限时为 null。 */
  spend_available?: string | null
  is_enabled: boolean
  transparent_injection_enabled: boolean
  /** Grants read-only recall of retained interactions recorded in this project, across all keys. */
  history_recall_enabled: boolean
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
  /** Omitted on unchanged updates; null disables automatic resets. */
  spend_reset_policy?: SpendResetPolicy | null
  transparent_injection_enabled: boolean
  /** Project-wide history access is off unless explicitly granted. */
  history_recall_enabled?: boolean
  expires_at?: string
}

export interface UpdateApiKey {
  key?: string
  name?: string
  project_id?: string
  rpm_limit?: number | null
  spend_limit?: string | null
  /** Omitted on unchanged updates; null disables automatic resets. */
  spend_reset_policy?: SpendResetPolicy | null
  is_enabled?: boolean
  transparent_injection_enabled?: boolean
  /** Omit to preserve the grant. Changing projects always revokes it, even when true is sent. */
  history_recall_enabled?: boolean
  /** Omit to preserve the precise expiry; null clears it. */
  expires_at?: string | null
}
