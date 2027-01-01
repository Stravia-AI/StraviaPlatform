import type { WebUiExtensionModule } from '#lib/extensions/registry.js'
import type { Project as ProjectDto } from '#lib/types/project.js'
import type { WebAccessSettings as WebSettingsDto } from '#lib/types/web.js'
import type { WorkerDetailView as WorkerDetailDto, WorkerSummaryView as WorkerSummaryDto } from '#lib/types/worker.js'

export type * from '#lib/extensions/registry.js'
export {
  API_KEY_TOOL_POLICIES_SLOT,
  FEATURE_DEFAULTS_SECTIONS_SLOT,
  REQUEST_HISTORY_ACTIONS_SLOT,
  REQUEST_HISTORY_DETAIL_ACTIONS_SLOT,
  PROJECT_DETAIL_TABS_SLOT,
  PROJECT_WEB_SEARCH_FETCH_EXTENSIONS_SLOT,
  TOOL_DIAGNOSTICS_LINKS_SLOT,
  WEB_SEARCH_FETCH_EXTENSIONS_SLOT,
  WORKER_DETAIL_TABS_SLOT,
} from '#lib/extensions/registry.js'

export type Project = Readonly<ProjectDto>
export type WebAccessSettings = Readonly<WebSettingsDto>
export type WorkerDetailView = Readonly<WorkerDetailDto>
export type WorkerSummaryView = Readonly<WorkerSummaryDto>

export function defineExtension(module: WebUiExtensionModule): WebUiExtensionModule {
  return module
}
