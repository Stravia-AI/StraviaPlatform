import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import { routePurposeLabels } from '#lib/logical-model.js'
import * as m from '#lib/paraglide/messages.js'
import type { WorkerDetailView, WorkerModelCapabilityMetadata, WorkerModelInventoryItem } from '#lib/types/worker.js'

export const TEXT_ENGINE = 'llama.cpp'
export const AUDIO_ENGINE = 'audio.cpp'

/** 已知节点错误给出恢复动作，未知诊断保留原文。 */
export function textErrorHint(code?: string | null, locale: Locale = getLocale()): string | undefined {
  switch (code) {
    case 'slot_busy':
    case 'queue_timeout':
      return m.workers_text_slot_busy({}, { locale })
    case 'model_unavailable':
      return m.workers_text_model_unavailable({}, { locale })
    case 'oom':
      return m.workers_text_oom({}, { locale })
    case 'engine_crashed':
      return m.workers_text_engine_failed({}, { locale })
  }
}

export function localizeWorkerTaskErrorCode(
  code?: string | null,
  locale: Locale = getLocale(),
  fallback: string = m.workers_tasks_error_fallback({}, { locale }),
): string {
  const options = { locale }
  switch (code) {
    case 'worker_draining':
      return m.workers_tasks_error_worker_draining({}, options)
    case 'execution_failed':
      return m.workers_tasks_error_execution_failed({}, options)
    case 'transfer_failed':
      return m.workers_tasks_error_transfer_failed({}, options)
    case 'invalid_input':
    case 'unsupported_parameter':
      return m.workers_tasks_error_invalid_input({}, options)
    case 'payload_too_large':
      return m.workers_tasks_error_payload_too_large({}, options)
    case 'content_rejected':
      return m.workers_tasks_error_content_rejected({}, options)
    case 'entitlement_denied':
    case 'capability_disabled':
      return m.workers_tasks_error_capability_disabled({}, options)
    case 'cancelled':
      return m.workers_tasks_error_cancelled({}, options)
    case 'internal_error':
    case 'unknown':
      return fallback
    default:
      return textErrorHint(code, locale) ?? (code ? localizeBackendErrorMessage({ code }, locale, fallback) : fallback)
  }
}

/** 未协商文本能力的旧节点仍可管理音频，不从已安装组件猜测协议支持。 */
export function supportsTextRetrieval(worker: WorkerDetailView): boolean {
  return worker.runtime_snapshot?.supported_features?.includes('text_retrieval') ?? false
}

/** 仅这两种路由用途不允许 Provider 目标。 */
export function isTextPurpose(value: unknown): value is 'embedding' | 'rerank' {
  return value === 'embedding' || value === 'rerank'
}

/** 节点上报的有效限制；缺失或不匹配的快照不能用于新绑定。 */
export function textModelMetadata(capabilities: WorkerModelCapabilityMetadata) {
  const [purpose] = capabilities.supported_purposes
  const value = capabilities.extra
  if (!isTextPurpose(purpose) || capabilities.supported_purposes.length !== 1 || !value || typeof value !== 'object')
    return null
  const { space_id, dimensions, score_kind, pooling, max_input_tokens } = value as Record<string, unknown>
  if (
    typeof space_id !== 'string' ||
    !space_id.trim() ||
    typeof pooling !== 'string' ||
    !pooling ||
    typeof max_input_tokens !== 'number' ||
    !Number.isSafeInteger(max_input_tokens) ||
    max_input_tokens <= 0
  )
    return null
  if (purpose === 'embedding') {
    if (typeof dimensions !== 'number' || !Number.isSafeInteger(dimensions) || dimensions <= 0 || score_kind != null)
      return null
    return { purpose, space_id, pooling, max_input_tokens, dimensions } as const
  }
  if ((score_kind !== 'logit' && score_kind !== 'yes_probability') || dimensions != null) return null
  return { purpose, space_id, pooling, max_input_tokens, score_kind } as const
}

/** 用于探测、安装清单与路由编辑中的一致展示。 */
export function textCapabilityLabels(capabilities: WorkerModelCapabilityMetadata): string[] {
  const text = textModelMetadata(capabilities)
  if (!text) return []
  return [
    routePurposeLabels[text.purpose](),
    text.purpose === 'embedding'
      ? m.workers_text_model_dimensions({ dimensions: text.dimensions })
      : text.score_kind === 'logit'
        ? m.workers_text_score_logit()
        : m.workers_text_score_yes_probability(),
    m.workers_text_model_limit({ tokens: text.max_input_tokens }),
    m.workers_text_model_pooling({ pooling: text.pooling }),
  ]
}

/** 已安装模型即使已失效也须保留在清单中，供管理员解除引用。 */
export function workerBindingBlocker(worker: WorkerDetailView, item: WorkerModelInventoryItem): string | null {
  if (item.engine_id === TEXT_ENGINE) {
    if (!supportsTextRetrieval(worker)) return m.workers_text_unsupported()
    if (!textModelMetadata(item.capabilities) || item.install_state !== 'ready')
      return m.workers_text_model_unavailable()
  }
  if (item.install_state !== 'ready' || item.selection_policy === 'force_disabled')
    return m.model_editor_worker_model_unavailable()
  return null
}
