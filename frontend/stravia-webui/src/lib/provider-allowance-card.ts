import { allowanceDisplayKind, allowancePeriod, allowancePeriods } from './provider-allowance-format'
import { allowanceSpecialState, type AllowanceSummary, type AllowanceWindow } from './provider-allowance-summary'

const MODEL_PREVIEW_LIMIT = 3
type Period = (typeof allowancePeriods)[number]

interface Pool {
  id: string
  name?: string
  readings: { period: Period; window: AllowanceWindow }[]
}

/**
 * 只排列展示位置，不改写预警优先的 summary。账户窗口始终可定位，模型按整组折叠；
 * 周期不明确或同一位置有多个读数时保留独立条目，不合并额度或丢弃守护键。
 */
export function allowanceCardReadings(summary: AllowanceSummary, expanded: boolean) {
  const pools = new Map<string, Pool>()
  const singles: AllowanceWindow[] = []
  let disabledCount = 0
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
    if (allowanceSpecialState(item) === 'disabled') {
      disabledCount++
      continue
    }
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
    let pool = pools.get(id)
    if (!pool) {
      pool = { id, name: model ?? slot.pool, readings: [] }
      pools.set(id, pool)
    }
    if (pool.readings.some(({ period }) => period === slot.period)) singles.push(window)
    else pool.readings.push({ period: slot.period, window })
  }
  const groups = Array.from(pools.values()).sort((a, b) => a.id.localeCompare(b.id))
  for (const group of groups) {
    group.readings.sort((a, b) => allowancePeriods.indexOf(a.period) - allowancePeriods.indexOf(b.period))
  }
  return { groups, singles, measured, balances, disabledCount, alertCount, hiddenModels }
}
