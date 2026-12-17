<script lang="ts" module>
import type { Snippet } from 'svelte'

/** 显式提交的编辑会话。成功时由调用方关闭；校验和保存失败保留当前草稿。 */
export interface FormSheetProps {
  open: boolean
  /** 任务标题，如「编辑代理」。 */
  title: string
  /** 保存按钮文字。 */
  submitLabel: string
  /** 草稿的可序列化快照；打开时记为基线，与基线不同即有未保存草稿，关闭前需确认放弃。 */
  draft: (() => unknown) | { readonly dirty: boolean }
  description?: string
  width?: string
  /** 只有默认的首个可编辑控件不合适时才需要指定。 */
  initialFocus?: () => HTMLElement | null
  /** 取消、提交之前的次要操作。 */
  actions?: Snippet
  cancelLabel?: string
  /** 保存中：锁定提交、编辑与关闭。 */
  saving?: boolean
  /** 无可保存的改动时禁用保存。 */
  submitDisabled?: boolean
  /** 保存失败原因；Sheet 与输入保持打开。 */
  error?: string
  /** 保存按钮旁的影响说明，如「保存后所有会话都会退出」。 */
  footerNote?: string
  /** 提交：成功后由调用方关闭 Sheet。 */
  onsubmit: () => void | Promise<void>
  /** 关闭（含取消、遮罩、Escape）后的回调，用于丢弃草稿。 */
  onclose?: () => void
  children: Snippet
}

const PRIMARY_CONTROL_SELECTOR = [
  'input:not([type="hidden"]):not([disabled])',
  'textarea:not([disabled])',
  'select:not([disabled])',
  '[role="radio"][aria-checked="true"]',
  '[role="combobox"]:not([disabled]):not([aria-disabled="true"])',
  '[role="switch"]:not([disabled]):not([aria-disabled="true"])',
].join(', ')

const FALLBACK_FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([type="hidden"]):not([disabled])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[contenteditable]:not([contenteditable="false"])',
  '[tabindex]:not([tabindex="-1"])',
].join(', ')

function isAutoFocusable(element: HTMLElement): boolean {
  if (element.closest('[data-slot="field-hint"], [hidden], [inert], [aria-hidden="true"]')) return false
  if (element.matches(':disabled, [disabled]') || element.getAttribute('aria-disabled') === 'true') return false
  if (element.tabIndex < 0) return false
  if (element.getClientRects().length === 0) return false
  const { visibility } = getComputedStyle(element)
  return visibility !== 'hidden' && visibility !== 'collapse'
}

function findInitialFocusTarget(container: HTMLElement): HTMLElement | null {
  for (const selector of [PRIMARY_CONTROL_SELECTOR, FALLBACK_FOCUSABLE_SELECTOR]) {
    for (const candidate of container.querySelectorAll(selector)) {
      if (candidate instanceof HTMLElement && isAutoFocusable(candidate)) return candidate
    }
  }
  return null
}
</script>

<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { tick, untrack } from 'svelte'

import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  open = $bindable(),
  title,
  description,
  width = '32rem',
  draft,
  initialFocus,
  actions,
  cancelLabel = m.common_cancel(),
  submitLabel,
  saving = false,
  submitDisabled = false,
  error = '',
  footerNote,
  onsubmit,
  onclose,
  children,
}: FormSheetProps = $props()

const noteId = $props.id()
let content = $state<HTMLElement | null>(null)

// 异步预填或保持打开的多操作表单由调用方在水合、保存时维护基线。
const baseline = new DraftBaseline(() => (typeof draft === 'function' ? draft() : null))
let submitting = $state(false)
const busy = $derived(saving || submitting)
const guard = new DraftGuard({
  dirty: () => open && (typeof draft === 'function' ? baseline.dirty : draft.dirty),
  busy: () => open && busy,
})

async function submit(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (!open || busy || submitDisabled) return
  submitting = true
  try {
    await onsubmit()
  } finally {
    submitting = false
  }
  await tick()
  if (!open || busy || !content) return
  const invalid = Array.from(content.querySelectorAll<HTMLElement>('[aria-invalid="true"]')).find(isAutoFocusable)
  if (invalid) invalid.focus()
  else if (error) content.querySelector('[role="alert"]')?.scrollIntoView({ block: 'nearest' })
}

// 调用方先写好草稿再打开，因此打开时的快照就是基线；保存成功后由调用方直接关闭，不经过守卫。
$effect.pre(() => {
  if (open) untrack(() => baseline.reset())
})

function apply(next: boolean): void {
  open = next
  if (!next) onclose?.()
}

// 默认初始焦点会落在首个字段的问号提示（field-hint）上，打开即弹出气泡并吞掉第一次 Escape。
function focusInitialControl(event: Event): void {
  if (!content) return
  const target = initialFocus?.() ?? findInitialFocusTarget(content)
  if (!target) return
  event.preventDefault()
  target.focus({ preventScroll: true })
}
</script>

<Sheet.Root bind:open={() => open, guard.openChange(apply)}>
  <Sheet.Content
    bind:ref={content}
    side="right"
    {width}
    closeLabel={m.common_close()}
    locked={guard.busy}
    onOpenAutoFocus={focusInitialControl}>
    <Sheet.Header class="border-b pr-12">
      <Sheet.Title>{title}</Sheet.Title>
      {#if description}<Sheet.Description>{description}</Sheet.Description>{/if}
    </Sheet.Header>
    <form class="route-overlay-form" onsubmit={submit} aria-busy={busy}>
      <div class="route-overlay-body flex flex-col gap-4">
        <fieldset disabled={busy} class="flex min-w-0 flex-col gap-4 border-0 p-0">
          {@render children()}
        </fieldset>
        {#if error}
          <Alert.Root variant="destructive" role="alert">
            <Alert.Description>{error}</Alert.Description>
          </Alert.Root>
        {/if}
      </div>
      <Sheet.Footer>
        {@render actions?.()}
        {#if footerNote}<p id={noteId} class="me-auto min-w-0 flex-1 text-sm text-muted-foreground">
            {footerNote}
          </p>{/if}
        <Button type="button" variant="outline" disabled={busy} onclick={() => guard.request(() => apply(false))}>
          {cancelLabel}
        </Button>
        <Button
          type="submit"
          disabled={busy || submitDisabled}
          aria-busy={busy}
          aria-describedby={footerNote ? noteId : undefined}>
          {#if busy}<Spinner data-icon="inline-start" aria-hidden="true" />{/if}{submitLabel}
        </Button>
      </Sheet.Footer>
    </form>
  </Sheet.Content>
</Sheet.Root>

<DraftDiscardDialog {guard} />
