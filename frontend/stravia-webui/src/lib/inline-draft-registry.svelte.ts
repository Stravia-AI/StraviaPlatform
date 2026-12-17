import { getContext, onDestroy, setContext } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'

interface InlineDraft {
  dirty: () => boolean
  busy: () => boolean
}

/**
 * 页面内行内保存输入的未保存草稿登记。页面提供一个登记表并把它交给 `DraftGuard`，
 * 其下每个 `InlineSettingInput` 在草稿与已保存值不同时登记自己，离开页面或切换分组前据此确认。
 */
export class InlineDraftRegistry {
  readonly #drafts = new SvelteSet<InlineDraft>()

  get dirty(): boolean {
    for (const draft of this.#drafts) if (draft.dirty()) return true
    return false
  }

  get busy(): boolean {
    for (const draft of this.#drafts) if (draft.busy()) return true
    return false
  }

  /** 在行组件初始化时登记实时状态，销毁时自动释放。 */
  register(draft: InlineDraft): void {
    this.#drafts.add(draft)
    onDestroy(() => this.#drafts.delete(draft))
  }
}

const key = Symbol('inline-draft-registry')

export function provideInlineDraftRegistry(): InlineDraftRegistry {
  const registry = new InlineDraftRegistry()
  setContext(key, registry)
  return registry
}

/** 设置页内的行内输入初始化时调用；没有登记表的独立输入不影响页面导航。 */
export function registerInlineDraft(draft: InlineDraft): void {
  getContext<InlineDraftRegistry | undefined>(key)?.register(draft)
}
