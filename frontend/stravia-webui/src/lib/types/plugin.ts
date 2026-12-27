import type * as Admin from '#lib/generated/admin/types.gen.js'

export type {
  // Mirrors stravia-core plugin::{PluginSummary, PluginPreview, ConfirmPluginUpdate}.
  PluginSource,
  PluginInstallOrigin,
  MarketplaceError,
  /**
   * auto_update：Per-source switch for automatic same-source updates; absent when off.
   */
  PluginSourceSummary,
  CatalogRelease,
  MarketplaceRelease,
  MarketplaceEntry,
  /** Latest automatic-update evaluation; a blocked higher target is not up to date. */
  AutoUpdateStatus,
  BundledPluginSummary,
  PluginProvider,
  PluginNetworkPermission,
  PluginDataDiscard,
  PluginBindingImpact,
  PluginPreview,
  /**
   * installed_at：Milliseconds since the Unix epoch.
   */
  PluginSummary,
  ConfirmPluginUpdate,
} from '#lib/generated/admin/types.gen.js'

export interface SourcePreview extends Omit<Admin.SourcePreview, 'previous_fingerprint'> {
  previous_fingerprint?: string | null
}

export interface MarketplaceView extends Omit<Admin.MarketplaceView, 'refreshing'> {
  refreshing?: boolean
}

export interface MarketplaceInstallInput {
  source_id: string
  release_id: number
  vendor_id: string
  version: string
  catalog_sha256: string
}

export interface MarketplaceProgress {
  stage: 'download' | 'verify' | 'decompress' | 'admission'
  received?: number
  total?: number
}
