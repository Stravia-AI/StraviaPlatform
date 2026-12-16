import { allowanceDisplayKind, allowancePeriod, allowancePeriods } from './provider-allowance-format'
import type { AllowanceSummary, AllowanceWindow } from './provider-allowance-summary'

const MODEL_PREVIEW_LIMIT = 3
type Period = (typeof allowancePeriods)[number]

interface Pool {
  id: string
  name?: string
  cells: Partial<Record<Period, AllowanceWindow>>
}

/**
 * 只排列展示位置，不改写预警优先的 summary。账户窗口始终可定位，模型按整组折叠；
 * 周期不明确或同一位置有多个读数时保留独立条目，不合并额度或丢弃守护键。
 */
export function allowanceMatrix(summary: AllowanceSummary, expanded: boolean) {
  const pools = new Map<string, Pool>()
  const singles: AllowanceWindow[] = []
  const measured: AllowanceWindow[] = []
  const balances: AllowanceWindow[] = []
  const alertedModels = new Set<string>()
  let alertCount = 0
  if (summary.state === 'alert') {
    for (const { model, risk } of summary.windows) {
      if (!risk) continue
      alertCount++
      if (model) alertedModels.add(model)
    }
  }

  const ordered = summary.windows.slice().sort((a, b) => {
    if (a.model !== b.model) return (a.model ?? '') < (b.model ?? '') ? -1 : 1
    const duration = (a.item.window_seconds ?? Infinity) - (b.item.window_seconds ?? Infinity)
    return duration || a.item.key.localeCompare(b.item.key)
  })
  let lastModel: string | undefined
  let modelCount = 0
  let hiddenModels = 0
  let hide = false
  for (const window of ordered) {
    const { model, item } = window
    if (!expanded && model && model !== lastModel) {
      lastModel = model
      modelCount++
      hide = modelCount > MODEL_PREVIEW_LIMIT && !alertedModels.has(model)
      if (hide) hiddenModels++
    }
    if (hide) continue
    const kind = allowanceDisplayKind(item)
    if (kind === 'balance' || kind === 'unlimited') {
      balances.push(window)
      continue
    }
    if (kind === 'measured') {
      measured.push(window)
      continue
    }
    const slot = allowancePeriod(item)
    if (!slot || (model && slot.pool)) {
      singles.push(window)
      continue
    }
    const id = model ? `model:${model}` : `account:${slot.pool ?? ''}`
    let row = pools.get(id)
    if (!row) {
      row = { id, name: model ?? slot.pool, cells: {} }
      pools.set(id, row)
    }
    if (row.cells[slot.period]) singles.push(window)
    else row.cells[slot.period] = window
  }
  const rows = Array.from(pools.values()).sort((a, b) => a.id.localeCompare(b.id))
  const columns = allowancePeriods.filter((period) => rows.some((row) => row.cells[period]))
  // 单个普通窗口无需占一行表头。
  if (rows.length === 1 && !rows[0].name && columns.length === 1) {
    singles.unshift(rows[0].cells[columns[0]]!)
    rows.pop()
  }
  return { rows, columns, singles, measured, balances, alertCount, hiddenModels }
}
