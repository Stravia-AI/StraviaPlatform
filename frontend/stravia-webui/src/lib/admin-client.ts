import { previewSpendReset, userSpend, userRpm, currency } from './admin-client/account.js'
import { pluginSources, pluginMarketplace, vendorPlugins } from './admin-client/plugins.js'
import { credentialProtection } from './admin-client/credentials.js'
import { connectClients } from './admin-client/connect.js'
import { modelChanges, providers, catalog } from './admin-client/providers.js'
import { webAccess, webSearch, mediaUnderstanding, mediaGeneration } from './admin-client/tools.js'
import { oauth } from './admin-client/oauth.js'
import { models } from './admin-client/routes.js'
import { workers } from './admin-client/workers.js'
import { projects, apiKeys } from './admin-client/projects.js'
import { observations, performance } from './admin-client/observations.js'
import { stats } from './admin-client/stats.js'
import { allowances } from './admin-client/allowances.js'
import { settings, updates, platformLlm, capabilities } from './admin-client/system.js'

export { currencyQueryKey, currencyQueryOptions } from './admin-client/account.js'
export { refreshProviderConnection } from './admin-client/providers.js'
export {
  invalidateRouteCatalogs,
  commitRoute,
  routeListWriteKey,
  discardRouteSnapshot,
  rereadCommittedRoute,
} from './admin-client/routes.js'
export {
  workerWriteGuard,
  runWorkerWrite,
  verifyWorkerFailure,
  refreshRotatedCredential,
  workerSlotPending,
  workerSwitchGuard,
  workerSwitchPending,
  workerDetailQueryOptions,
  refreshWorkerSwitch,
  changeWorkerSlot,
} from './admin-client/worker-writes.js'
export {
  adminIdentityQuery,
  capabilitiesQueryKey,
  capabilitiesQueryOptions,
  productUpdateNotesQueryOptions,
  platformLlmQueryKey,
  platformLlmQueryOptions,
} from './admin-client/system.js'
export * from './admin-client/request.js'
export * from './admin-client/settings.js'
export type { ResourceBlocker } from '#lib/types.js'
export {
  isLicenseAcceptanceRequiredError,
  isResourceConflictError,
  isTauri,
  isWorkerQuotaExceededError,
  LicenseAcceptanceRequiredError,
  ResourceConflictError,
  WorkerQuotaExceededError,
} from '#lib/auth.js'

export const admin = {
  previewSpendReset,
  userSpend,
  userRpm,
  currency,
  pluginSources,
  pluginMarketplace,
  vendorPlugins,
  credentialProtection,
  connectClients,
  modelChanges,
  providers,
  catalog,
  webAccess,
  webSearch,
  mediaUnderstanding,
  mediaGeneration,
  oauth,
  models,
  workers,
  projects,
  apiKeys,
  observations,
  performance,
  stats,
  allowances,
  settings,
  updates,
  platformLlm,
  capabilities,
}
