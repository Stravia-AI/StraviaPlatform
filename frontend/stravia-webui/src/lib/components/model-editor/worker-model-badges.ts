import * as m from '#lib/paraglide/messages.js'
import type { SearchComboboxOption } from '#lib/search-combobox-option.js'
import type {
  WorkerModelCapabilityMetadata,
  WorkerModelInventoryItem,
  WorkerRuntimeConnectionState,
  WorkerSummaryView,
} from '#lib/types.js'
import { workerModelCompositeKey } from '../route-targets-form.js'
import { textCapabilityLabels } from '#lib/worker-text.js'

export function workerConnectionLabel(state: WorkerRuntimeConnectionState): string {
  switch (state) {
    case 'online':
      return m.model_editor_worker_state_online()
    case 'reconnecting_grace':
      return m.model_editor_worker_state_reconnecting()
    default:
      return m.model_editor_worker_state_offline()
  }
}

export function workerSearchOption(worker: WorkerSummaryView): SearchComboboxOption {
  return {
    value: worker.id,
    label: worker.name.trim() || worker.id,
    detail: `${worker.id} · ${workerConnectionLabel(worker.connection_state)}`,
    keywords: [worker.id, worker.hostname ?? '', ...worker.tags].filter(Boolean),
  }
}

export function workerModelSearchOption(item: WorkerModelInventoryItem): SearchComboboxOption {
  const displayName = item.display_name?.trim()
  return {
    value: workerModelCompositeKey(item.engine_id, item.model_id),
    label: displayName || item.model_id,
    detail: `${item.engine_id} / ${item.model_id}`,
    keywords: [item.engine_id, item.model_id, displayName ?? ''].filter(Boolean),
    technical: !displayName,
  }
}

export function workerModelCapabilityLabels(capabilities: WorkerModelCapabilityMetadata): string[] {
  const labels = textCapabilityLabels(capabilities)
  if (capabilities.supports_streaming) labels.push(m.model_editor_worker_cap_streaming())
  if (capabilities.supports_timestamps) labels.push(m.model_editor_worker_cap_timestamps())
  if (capabilities.supports_word_timestamps) labels.push(m.model_editor_worker_cap_word_timestamps())
  if (capabilities.supports_diarization) labels.push(m.model_editor_worker_cap_diarization())
  if (capabilities.supports_speed) labels.push(m.model_editor_worker_cap_speed())
  if (capabilities.supports_instructions) labels.push(m.model_editor_worker_cap_instructions())
  return labels
}
