<script lang="ts">
import MarkdownContent from '#lib/components/markdown-content.svelte'
import StreamingMarkdown from '#lib/components/streaming-markdown.svelte'
import { onMount, tick, untrack } from 'svelte'
import { authenticationRefresh } from '#lib/auth.js'
import type { HTMLButtonAttributes } from 'svelte/elements'
import { Button } from '#lib/components/ui/button/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import * as m from '#lib/paraglide/messages.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { getInteractionCanvasState } from '#lib/interaction-canvas-context.js'
import { contentRefsKey } from '#lib/observation-contents.js'
import { getObservationContents } from '#lib/observation-contents-client.js'
import type { ObservationContentSummary } from '#lib/types.js'

const observationContents = getObservationContents()

type ContentStatus = 'ready' | 'loading' | 'failed'

/** 卡片视口只容纳两到三行；输入取开头、输出取结尾，各自读取到足够的非空文本为止。 */
const INPUT_PREVIEW_CHARS = 400
const OUTPUT_PREVIEW_CHARS = 1200
/** 指针位移达到该像素阈值即视为拖动画布而非点击打开全文 Tooltip。 */
const DRAG_THRESHOLD_PX = 4

let {
  interactionId,
  summary,
  separator,
  liveText,
  label,
  emptyLabel,
  contextLabel = '',
  tail = false,
  active = false,
  textStart = 0,
  snapshotKey = 0,
  onDismiss,
}: {
  /** 概览只在用户点按后临时挂载一个浮层，不读取卡片摘要。 */
  onDismiss?: () => void
  /** 列表摘要：有序正文引用。卡片与 Tooltip 都按引用经内容端点读取。 */
  interactionId: string
  summary: ObservationContentSummary
  /** 引用正文的拼接分隔符，与服务端 `input_text` / `output_text` 一致。 */
  separator: string
  /** 选中卡片的实时尾窗（含尚未提交的正文）；提供时替代按引用读取的卡片预览。 */
  liveText?: string
  label: string
  emptyLabel: string
  contextLabel?: string
  tail?: boolean
  active?: boolean
  textStart?: number
  snapshotKey?: number
} = $props()
const refsKey = $derived(`${interactionId}\0${contentRefsKey(summary)}`)
const empty = $derived(summary.refs.length === 0)
let previewText = $state<string | null>(null)
let previewError = $state<string | null>(null)
let fullText = $state<{ key: string; text: string } | null>(null)
let fullError = $state<string | null>(null)
const attempts = $state({ preview: 0, full: 0 })
function retryBoth() {
  attempts.preview++
  attempts.full++
}
// 流式进行中的 Tooltip 沿用实时尾窗：摘要引用尚不含未提交正文。
const liveTooltip = $derived(active && liveText !== undefined)
const cardText = $derived(liveText ?? (empty ? '' : previewText))
// 失败优先于可能已过期的旧文本：引用变化后新读取失败时不再把旧预览当作当前内容。
const cardStatus = $derived<ContentStatus>(
  liveText === undefined && previewError !== null ? 'failed' : cardText !== null ? 'ready' : 'loading',
)
const hasVisibleText = $derived(/\S/.test(cardText ?? ''))
let open = $state(false)
let pinned = $state(false)
let trigger = $state<HTMLButtonElement | null>(null)
let content = $state<HTMLDivElement | null>(null)
let tailOverflowTop = $state(false)
const contentId = $props.id()
const canvasState = getInteractionCanvasState()
// 中景保留可悬停的短预览和同一份缓存，不挂载尾部溢出观察器。
const compact = $derived(canvasState?.zoomTier === 'summary')
$effect(() => {
  if (open) return canvasState?.lockPreview()
})
let pointerOrigin: { id: number; x: number; y: number } | null = null
onMount(() => {
  // 概览点按时才创建组件。先让浮层注册锚点，再打开，以免按未定位的触发器计算位置。
  if (onDismiss) {
    pinned = true
    void tick().then(() => {
      if (trigger && pinned) open = true
    })
  }
  function resetText() {
    previewText = fullText = null
    previewError = fullError = null
    retryBoth()
  }
  authenticationRefresh.addEventListener('start', resetText)
  return () => {
    authenticationRefresh.removeEventListener('start', resetText)
    if (pinned) onDismiss?.()
  }
})

let suppressClick = false

// 切换详情或断流会撤销整批读取，但相同引用的卡片可能一直挂载。
// 只重启未完成的读取；真实请求失败仍由用户手动重试。
function watchRead(
  kind: keyof typeof attempts,
  read: Promise<string>,
  success: (text: string) => void,
  failure: (message: string) => void,
) {
  const scope = observationContents.scope
  const requestAttempt = attempts[kind]
  const restart = () => attempts[kind]++
  let current = true
  function stop() {
    current = false
    scope.removeEventListener('abort', restart)
  }
  scope.addEventListener('abort', restart)
  void read.then(
    (text) => {
      if (current && requestAttempt === attempts[kind]) success(text)
      stop()
    },
    (error: unknown) => {
      if (current && requestAttempt === attempts[kind]) failure(localizeBackendErrorMessage(error))
      stop()
    },
  )
  return stop
}

$effect(() => {
  if (canvasState?.suppressPreviewHover && !pinned) open = false
})

$effect(() => {
  void refsKey
  void attempts.preview
  if (onDismiss || liveText !== undefined || empty) return
  return untrack(() => {
    const refs = summary.refs
    const options = {
      separator,
      edge: tail ? ('tail' as const) : ('head' as const),
      limit: tail ? OUTPUT_PREVIEW_CHARS : INPUT_PREVIEW_CHARS,
    }
    previewText = observationContents.peekPreview(interactionId, refs, options)
    previewError = null
    return watchRead(
      'preview',
      observationContents.preview(interactionId, refs, options),
      (text) => (previewText = text),
      (message) => (previewError = message),
    )
  })
})

$effect(() => {
  if (!open || liveTooltip || empty) return
  const key = refsKey
  void attempts.full
  return untrack(() => {
    fullError = null
    return watchRead(
      'full',
      observationContents.read(interactionId, summary.refs, separator),
      (text) => (fullText = { key, text }),
      (message) => (fullError = message),
    )
  })
})

const tooltipText = $derived(liveTooltip ? liveText! : empty ? '' : fullText?.key === refsKey ? fullText.text : null)
const tooltipStatus = $derived<ContentStatus>(
  !liveTooltip && fullError !== null ? 'failed' : tooltipText !== null ? 'ready' : 'loading',
)
// 卡片与 Tooltip 任一读取失败都可在 Tooltip 内重试。
const failure = $derived(tooltipStatus === 'failed' ? fullError : cardStatus === 'failed' ? previewError : null)

function close() {
  pinned = false
  open = false
  onDismiss?.()
}

/** 仅在尾部预览正文实际高于 3 行视口时启用顶部淡出，短文本保持完整清晰。 */
function trackTailOverflow(viewport: HTMLDivElement) {
  if (!tail) {
    tailOverflowTop = false
    return
  }
  const measure = () => {
    const inner = viewport.firstElementChild as HTMLElement | null
    tailOverflowTop =
      inner !== null && inner.scrollHeight > viewport.clientHeight + (untrack(() => tailOverflowTop) ? 0 : 2)
  }
  const resizeObserver = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(measure)
  const mutationObserver = typeof MutationObserver === 'undefined' ? null : new MutationObserver(measure)
  resizeObserver?.observe(viewport)
  if (viewport.firstElementChild) resizeObserver?.observe(viewport.firstElementChild)
  mutationObserver?.observe(viewport, { childList: true, subtree: true, characterData: true })
  measure()
  return () => {
    resizeObserver?.disconnect()
    mutationObserver?.disconnect()
    tailOverflowTop = false
  }
}

function updateFades(viewport: HTMLDivElement) {
  const { scrollTop, scrollHeight, clientHeight } = viewport
  viewport.toggleAttribute('data-fade-top', scrollTop > 2)
  viewport.toggleAttribute('data-fade-bottom', scrollHeight - clientHeight - scrollTop > 2)
}

function trackFades(viewport: HTMLDivElement) {
  if (!open) return
  $effect(() => {
    void tooltipText
    void tooltipStatus
    void failure
    updateFades(viewport)
  })
  // 流式正文继续增高时，已达到限高的滚动视口尺寸不会再变化。
  const observer = new ResizeObserver(() => updateFades(viewport))
  observer.observe(viewport)
  if (viewport.firstElementChild) observer.observe(viewport.firstElementChild)
  return () => observer.disconnect()
}

function dismissPinnedOnOutside(element: HTMLDivElement) {
  if (!pinned) return
  const panel = element.closest('[role="tooltip"]') ?? element
  const dismiss = (event: PointerEvent) => {
    // 触屏可能把槽外的点按吸附到可滚动区域；按实际落点判断是否点在浮层外。
    const target =
      event.pointerType === 'touch' ? document.elementFromPoint(event.clientX, event.clientY) : (event.target as Node)
    if (!panel.contains(target) && !trigger?.contains(target)) close()
  }
  // 点按固定的预览按 pointerdown 关闭，不依赖 hover Tooltip 的合成 click 时序。
  window.addEventListener('pointerdown', dismiss, true)
  return () => window.removeEventListener('pointerdown', dismiss, true)
}

function handlePointerDown(event: PointerEvent) {
  pointerOrigin = { id: event.pointerId, x: event.clientX, y: event.clientY }
  suppressClick = false
}

function handlePointerMove(event: PointerEvent) {
  if (!pointerOrigin || pointerOrigin.id !== event.pointerId || suppressClick) return
  if (Math.hypot(event.clientX - pointerOrigin.x, event.clientY - pointerOrigin.y) >= DRAG_THRESHOLD_PX) {
    suppressClick = true
  }
}

function handlePointerEnd(event: PointerEvent) {
  if (!pointerOrigin || pointerOrigin.id !== event.pointerId) return
  if (
    !suppressClick &&
    Math.hypot(event.clientX - pointerOrigin.x, event.clientY - pointerOrigin.y) >= DRAG_THRESHOLD_PX
  ) {
    suppressClick = true
  }
  pointerOrigin = null
}

async function handleKeydown(event: KeyboardEvent) {
  event.stopPropagation()
  if (event.key === 'Escape') {
    event.preventDefault()
    close()
  } else if (event.key === 'ArrowDown') {
    event.preventDefault()
    pinned = true
    open = true
    await tick()
    content?.focus()
  }
}
</script>

{#snippet markdown(
  text: string | null,
  status: ContentStatus,
  animate: boolean,
  streamed: boolean,
  reason: string | null,
  renderFragments: boolean,
)}
  <div class="preview-markdown" style:--markdown-first-margin={contextLabel && renderFragments ? '0.35rem' : '0'}>
    {#if contextLabel}<strong>{contextLabel}</strong>{/if}
    {#if status === 'failed'}
      <span class="preview-error">
        <span class="preview-error-mark" aria-hidden="true"></span>{m.observation_content_load_failed({
          reason: reason ?? '',
        })}
      </span>
    {:else if text !== null && /\S/.test(text)}
      {#if streamed && animate}
        <StreamingMarkdown {text} active={animate} streaming={active} {textStart} {snapshotKey} {renderFragments} />
      {:else}
        <MarkdownContent {text} streaming={active} {renderFragments} />
      {/if}
    {:else if status === 'loading'}
      {m.observation_loading_content()}
    {:else if !contextLabel}
      {emptyLabel}
    {/if}
  </div>
{/snippet}

<Tooltip.Root
  bind:open={
    () => open,
    (value: boolean) => {
      if (pinned) return
      if (value && canvasState?.suppressPreviewHover && !trigger?.matches(':focus-visible')) return
      open = value
    }
  }
  delayDuration={200}
  disableHoverableContent={false}
  disableCloseOnTriggerClick>
  <Tooltip.Trigger
    bind:ref={trigger}
    type="button"
    aria-label={label}
    class={onDismiss ? 'preview-action' : 'preview-trigger'}
    onpointerdown={handlePointerDown}
    onpointermove={handlePointerMove}
    onpointerup={handlePointerEnd}
    onpointercancel={handlePointerEnd}
    onkeydown={handleKeydown}
    onkeyup={(event: KeyboardEvent) => event.stopPropagation()}
    onclick={(event: MouseEvent) => {
      event.preventDefault()
      event.stopPropagation()
      if (suppressClick) {
        suppressClick = false
        return
      }
      pinned = true
      open = true
    }}>
    {#snippet child({ props }: { props: HTMLButtonAttributes })}
      <!-- 重排引起的进入不能消耗 Tooltip 的首次移动，否则必须移出再移入才能恢复。 -->
      <button
        {...props}
        onpointerup={(event) => {
          props.onpointerup?.(event)
          // 锚点补偿后同一预览会留在指针下；结束拖动也要结束原悬停，下一次主动移动才能重新展开。
          if (suppressClick) props.onpointerleave?.(event)
        }}
        onpointerenter={(event) => {
          if (!canvasState?.suppressPreviewHover) props.onpointerenter?.(event)
        }}
        aria-describedby={open ? contentId : undefined}>
        {#if onDismiss}{tail ? m.observation_usage_output() : m.observation_usage_input()}{:else}
          <div
            {@attach compact ? undefined : trackTailOverflow}
            class={[
              'preview-viewport',
              compact && 'compact',
              tail ? 'tail-preview' : 'input-preview',
              tail && tailOverflowTop && 'tail-preview-overflow',
              cardStatus === 'failed'
                ? 'text-destructive'
                : (cardStatus === 'loading' || !hasVisibleText) && 'text-muted-foreground',
            ]}>
            {@render markdown(cardText, cardStatus, active, tail, previewError, false)}
          </div>
        {/if}
      </button>
    {/snippet}
  </Tooltip.Trigger>
  <Tooltip.Content
    role="tooltip"
    portalProps={{ to: trigger?.closest<HTMLElement>('.observation-workspace') ?? undefined }}
    aria-label={label}
    side="top"
    sideOffset={8}
    collisionPadding={16}
    strategy="fixed"
    updatePositionStrategy="optimized"
    class="flex max-w-[min(32rem,calc(100vw-2rem))] flex-col items-stretch gap-0 rounded-lg border border-border bg-popover p-0 text-popover-foreground shadow-popover"
    arrowClasses="bg-popover border-border border-r border-b"
    onInteractOutside={(event: Event) => {
      if (trigger?.contains(event.target as Node)) event.preventDefault()
      else close()
    }}
    onFocusOutside={(event: Event) => {
      if (!trigger?.contains(event.target as Node)) close()
    }}
    onEscapeKeydown={(event: KeyboardEvent) => {
      event.preventDefault()
      event.stopPropagation()
      close()
    }}>
    <div class="preview-header">{label}</div>
    <div class="preview-scroll-frame">
      <div
        id={contentId}
        bind:this={content}
        {@attach dismissPinnedOnOutside}
        {@attach trackFades}
        onscroll={(event) => updateFades(event.currentTarget)}
        class="expanded-preview nowheel"
        role="region"
        aria-label={label}
        tabindex="-1">
        {@render markdown(tooltipText, tooltipStatus, active && open, liveTooltip && tail, fullError, true)}
        {#if failure !== null}
          <Button class="preview-retry" variant="outline" size="sm" onclick={retryBoth}>
            {m.common_retry()}
          </Button>
        {/if}
      </div>
    </div>
  </Tooltip.Content>
</Tooltip.Root>

<style>
:global(.preview-trigger) {
  display: block;
  width: 100%;

  flex: none;
  border: 1px solid var(--border);
  border-radius: 4px;
  padding: 0.35rem 0.45rem;
  text-align: left;
  background: transparent;
  cursor: pointer;
  transition: border-color 140ms ease;
}
:global(.preview-trigger:hover) {
  border-color: var(--input);
}
.preview-viewport {
  display: flex;
  flex-direction: column;
  overflow: hidden;
  font-size: 0.75rem;
  line-height: 1rem;
  overflow-wrap: break-word;
  word-break: normal;
}
.input-preview {
  height: 2rem;
}
.tail-preview {
  height: 3rem;
  justify-content: flex-end;
}
.preview-viewport.compact {
  height: 2rem;
  font-size: 0.875rem;
}
.tail-preview-overflow {
  mask-image: linear-gradient(to bottom, transparent 0%, #000 0.7rem, #000 100%);
  -webkit-mask-image: linear-gradient(to bottom, transparent 0%, #000 0.7rem, #000 100%);
}
.preview-header {
  flex: none;
  padding: 0.5rem 0.875rem 0.375rem;
  font-size: 0.72rem;
  font-weight: 600;
  color: var(--muted-foreground);
  border-bottom: 1px solid color-mix(in oklch, var(--border) 70%, transparent);
}
.preview-scroll-frame {
  padding: 0.25rem 0.375rem 0.5rem 0;
  min-height: 0;
}
.expanded-preview {
  --scrollbar-thumb: color-mix(in oklch, var(--popover-foreground) 22%, transparent);
  --scrollbar-thumb-hover: color-mix(in oklch, var(--popover-foreground) 40%, transparent);
  width: min(29rem, calc(100vw - 4rem));
  max-height: min(22rem, calc(100dvh - 7rem), calc(var(--bits-tooltip-content-available-height) - 2.75rem));
  padding: 0.25rem 0.5rem 0.25rem 0.875rem;
  overflow: auto;
  overscroll-behavior: contain;
  overflow-wrap: anywhere;
  line-height: 1.5;
}
.expanded-preview[data-fade-top] {
  --fade-top: transparent;
}
.expanded-preview[data-fade-bottom] {
  --fade-bottom: transparent;
}
.expanded-preview:is([data-fade-top], [data-fade-bottom]) {
  --fade-mask: linear-gradient(
    to bottom,
    var(--fade-top, #000),
    #000 14px,
    #000 calc(100% - 14px),
    var(--fade-bottom, #000)
  );
  mask-image: var(--fade-mask);
  -webkit-mask-image: var(--fade-mask);
}
.preview-error {
  display: inline-flex;
  align-items: baseline;
  gap: 0.35rem;
  color: var(--destructive);
}
.preview-error-mark {
  flex: none;
  width: 0.38rem;
  height: 0.38rem;
  border-radius: 1px;
  background: var(--destructive);
  transform: translateY(-0.05rem) rotate(45deg);
}
.expanded-preview :global(.preview-retry) {
  margin-top: 0.5rem;
}
.preview-markdown {
  flex: none;
  min-width: 0;
  --markdown-border: var(--border);
}
/* 固定宽度卡片预览区覆盖 MarkdownContent 默认的 overflow-wrap: anywhere，优先按词换行同时对超长无空格 token 折行，防止撑宽卡片。 */
.preview-viewport :global(.markdown-content) {
  overflow-wrap: break-word;
  word-break: normal;
}
/* 卡片缩略视口按 1rem 整行高裁切（2 行/3 行），清除块间非整行外边距，避免首行或末行被纵向半切。 */
.preview-viewport :global(.markdown-content :is(p, pre, blockquote, ul, ol, table, h1, h2, h3, h4, h5, h6)) {
  margin-block: 0;
}
</style>
