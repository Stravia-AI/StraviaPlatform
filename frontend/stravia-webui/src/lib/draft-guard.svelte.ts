import { beforeNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { createContext, onDestroy, untrack } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import type { Path } from '$app/types'
import { DraftGuardController, type DraftGuardDecision, type DraftGuardState } from '#lib/draft-guard.js'

const [getDrafts, setDrafts] = createContext<Map<DraftGuardController, DraftGuardState>>()

function exitOwner(drafts: Map<DraftGuardController, DraftGuardState>) {
  let owner: DraftGuardController | undefined
  for (const [guard, state] of drafts) {
    if (guard.confirming || state.busy()) return 'blocked'
    // 子编辑器晚于所在页面注册；优先使用最内层确认框。
    if (state.dirty()) owner = guard
  }
  return owner
}

/** 壳层初始化时调用。退出登录等先销毁工作区再跳转的动作，必须在销毁前确认或拒绝。 */
export function useDraftExit() {
  const drafts = getDrafts()
  return (action: () => unknown): void => {
    const owner = exitOwner(drafts)
    if (owner === 'blocked') return
    if (owner) owner.request(action)
    else action()
  }
}

/** 根布局初始化一次。整页离开只确认一次；局部关闭仍由各自的守卫处理。 */
export function provideDraftNavigation(): void {
  const drafts = setDrafts(new SvelteMap())
  beforeNavigate((navigation) => {
    if (navigation.shallow && navigation.type === 'goto') return
    const owner = exitOwner(drafts)
    if (owner === 'blocked') return navigation.cancel()
    if (!owner) return
    let leave: (() => unknown) | undefined
    if (navigation.type === 'popstate') {
      const delta = navigation.delta
      if (delta !== undefined) leave = () => window.history.go(delta)
    } else if (navigation.to && !navigation.willUnload) {
      const { pathname, search, hash } = navigation.to.url
      const destination = resolve(`${pathname.slice(resolve('').length)}${search}${hash}` as Path)
      leave = () => goto(destination)
    }
    owner.guardNavigation(navigation, leave)
  })
}

/**
 * 资源草稿的离开保护（Svelte 壳）。必须在组件初始化时创建，随组件销毁注销。
 *
 * ```svelte
 * const guard = new DraftGuard({ dirty: () => baseline.dirty, busy: () => saving })
 *
 * <Sheet.Root bind:open={() => open, guard.openChange((next) => (open = next))}>
 *   <Sheet.Content locked={guard.busy}>…<Button onclick={() => guard.request(close)}>取消</Button>
 * </Sheet.Root>
 * <DraftDiscardDialog {guard} />
 * ```
 *
 * Escape、遮罩与关闭按钮都会触发 Sheet/Dialog 的 `onOpenChange(false)`，因此只需把
 * `openChange` 接到 Root 上；取消按钮、返回等自有出口调用 `request`；路由离开由本类自动拦截。
 * 刷新与关页：SvelteKit 对卸载同样调用 `beforeNavigate`，守卫 cancel 后由浏览器给出原生提示。
 */
export class DraftGuard {
  /** 确认对话框是否应该显示；由 `DraftDiscardDialog` 读取。 */
  confirming = $state(false)

  readonly #state: DraftGuardState
  readonly #controller: DraftGuardController

  constructor(state: DraftGuardState) {
    this.#state = state
    this.#controller = new DraftGuardController(state, (confirming) => {
      this.confirming = confirming
    })

    const drafts = getDrafts()
    drafts.set(this.#controller, state)
    onDestroy(() => drafts.delete(this.#controller))
  }

  get busy(): boolean {
    return this.#state.busy()
  }

  /** 把会丢失草稿的动作交给守卫；返回守卫的决定。 */
  request = (action: () => unknown): DraftGuardDecision => this.#controller.request(action)

  /**
   * 包装 Root 的 `onOpenChange`：打开直接放行，关闭经过守卫。`apply` 负责真正改变 open 并重置草稿。
   * 配合函数绑定使用：`bind:open={() => open, guard.openChange((next) => (open = next))}`。
   */
  openChange =
    (apply: (open: boolean) => unknown) =>
    (open: boolean): void => {
      if (open) apply(true)
      else this.request(() => apply(false))
    }

  confirmDiscard = (): Promise<void> => this.#controller.confirmDiscard()
  keepEditing = (): void => this.#controller.keepEditing()
}

/**
 * 草稿基线：`read()` 返回草稿的可序列化快照，`dirty` 表示当前快照与基线不同。
 * 打开编辑器或保存成功后调用 `reset()` 把当前草稿记为基线。
 */
export class DraftBaseline<T> {
  readonly #read: () => T
  #saved = $state.raw('')

  constructor(read: () => T) {
    this.#read = read
    this.#saved = untrack(() => JSON.stringify(read()))
  }

  get dirty(): boolean {
    return JSON.stringify(this.#read()) !== this.#saved
  }

  reset(): void {
    this.#saved = untrack(() => JSON.stringify(this.#read()))
  }
}
