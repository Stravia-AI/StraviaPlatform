import { SvelteMap } from 'svelte/reactivity'
import { onDestroy, onMount } from 'svelte'
import { summarizeAllowance, type AllowanceSummary } from './provider-allowance-summary'
import type { ProviderAllowanceReadEntry } from './provider-allowance-read'
import type { QueryClient } from '@tanstack/svelte-query'
import {
  ProviderAllowanceReadController,
  type ProviderAllowanceReadApi,
  type ProviderAllowanceReadSnapshot,
} from './provider-allowance-read'

/** The effective reading, keyed only by saved connection ID. */
export interface AllowanceRow {
  entry: ProviderAllowanceReadEntry
  summary: AllowanceSummary
}

/** 查询与操作语义在 controller；此壳只连接视图生命周期并镜像只读快照。 */
export class ProviderAllowanceRead {
  #state = $state.raw<ProviderAllowanceReadSnapshot>()
  readonly #controller: ProviderAllowanceReadController

  /** Provider pages already observe providers and only need the passive batch cache. */
  constructor(client: QueryClient, api: ProviderAllowanceReadApi, passive = false) {
    this.#controller = new ProviderAllowanceReadController({
      client,
      passive,
      api,
      onSnapshot: (snapshot) => {
        this.#state = snapshot
      },
    })
    this.#state = this.#controller.snapshot
    onMount(() => this.#controller.start())
    onDestroy(() => this.#controller.dispose())
  }

  get snapshot(): ProviderAllowanceReadSnapshot {
    // 构造期间同步初始化，任何视图读取都发生在此后。
    return this.#state!
  }

  /** Only expose current values when both the batch read and the snapshot succeeded. */
  readonly rows = $derived.by(() => {
    const rows = new SvelteMap<string, AllowanceRow>()
    for (const entry of this.snapshot.entries) {
      const summary = summarizeAllowance(entry.snapshot)
      if (entry.failed || entry.checkError || entry.refreshError || this.snapshot.loadError) {
        if (summary.windows.length) summary.state = 'stale'
        else if (entry.failed || entry.checkError || entry.refreshError) summary.state = 'failed'
        summary.earliestReset = undefined
      }
      rows.set(entry.target.provider_id, { entry, summary })
    }
    return rows
  })

  retryTargets = (): Promise<void> => this.#controller.retryTargets()
  retryProvider = (id: string): Promise<void> => this.#controller.retryProvider(id)
  refreshProvider = (id: string) => this.#controller.refreshProvider(id)
  resetProvider = (id: string, grantId: string) => this.#controller.resetProvider(id, grantId)
  refreshAll = () => this.#controller.refreshAll()
  setGuard = (id: string, key: string, checked: boolean): Promise<void> => this.#controller.setGuard(id, key, checked)
}
