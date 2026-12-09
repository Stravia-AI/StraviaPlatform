<script lang="ts">
import { markdownBlocks, type DeferredMarkdownBlock } from '#lib/markdown.js'
import { sanitizeMarkdownHtml } from '#lib/markdown-dom.js'
import MarkdownRenderedBlock from '#lib/components/markdown-rendered-block.svelte'
import { useQueryClient } from '@tanstack/svelte-query'
import { admin } from '#lib/admin-client.js'

let {
  text,
  minimumHeadingLevel = 1,
  streaming = false,
  variant = 'compact',
  allowImages = false,
  renderFragments = true,
  deferred,
}: {
  text: string
  minimumHeadingLevel?: 1 | 2
  streaming?: boolean
  /** `compact` 用于观测与思考等窄区域，标题与正文同号；`document` 用于对话回答，标题按原文级别分级。 */
  variant?: 'compact' | 'document'
  allowImages?: boolean
  /** 是否异步渲染公式与 Mermaid 图表；画布卡片缩略预览关闭此项，避免裁切区触发重渲染与同步回流。 */
  renderFragments?: boolean
  /** 对话虚拟行：只渲染整篇文档里已分好的这一段，引用定义仍取自整篇文档；此时 `text` 是该段原文。 */
  deferred?: DeferredMarkdownBlock
} = $props()

// 用原文起点区分重复段落，追加正文时不替换已经完成的块。
const blocks = $derived(deferred ? [] : markdownBlocks(text, minimumHeadingLevel))
// 画布卡片缩略预览（无图片、无公式/图表）合并为单块净化 HTML，避免每段挂载独立子组件与闭包。
const staticSanitizedHtml = $derived(
  !deferred && !allowImages && !renderFragments
    ? sanitizeMarkdownHtml(blocks.map((block) => block.html).join(''))
    : null,
)
// 挂载的行拥有自己的输出，回收时释放 HTML、公式/图表片段和图片状态。
const section = $derived(deferred?.render())
const queryClient = useQueryClient()
const needsArtifactSettings = $derived(
  allowImages && (deferred ? text.includes('![') : blocks.some((block) => block.images.length > 0)),
)
let clientBase = $state('')

function mountStaticHtml(element: HTMLDivElement) {
  let rendered = ''
  $effect(() => {
    const html = staticSanitizedHtml ?? ''
    if (html === rendered) return
    element.innerHTML = html
    rendered = html
  })
}

// 仅在确实启用且包含图片时按需读取共享查询缓存，避免每个无图 Markdown 实例都挂载 Query Observer。
$effect(() => {
  if (!needsArtifactSettings) {
    clientBase = ''
    return
  }
  let active = true
  void queryClient
    .fetchQuery({ queryKey: ['artifact-settings'], queryFn: admin.settings.artifacts })
    .then((data) => {
      if (active) clientBase = data.client_base_url ?? ''
    })
    .catch(() => {
      if (active) clientBase = ''
    })
  return () => {
    active = false
  }
})
</script>

<div class="markdown-content" data-variant={variant}>
  {#if staticSanitizedHtml !== null}
    <div class="markdown-rendered-block" {@attach mountStaticHtml}></div>
  {:else if section}
    <MarkdownRenderedBlock block={section} {streaming} {clientBase} {renderFragments} />
  {:else}
    {#each blocks as block (block.id)}
      <MarkdownRenderedBlock {block} {streaming} {clientBase} {renderFragments} />
    {/each}
  {/if}
</div>

<style>
.markdown-content {
  flex: none;
  min-width: 0;
  overflow-wrap: anywhere;
}
.markdown-content :global(p),
.markdown-content :global(pre),
.markdown-content :global(blockquote),
.markdown-content :global(ul),
.markdown-content :global(ol),
.markdown-content :global(table) {
  margin-block: 0.35rem;
}
.markdown-content :global(.markdown-rendered-block:first-child > :first-child) {
  margin-top: 0;
}
.markdown-content :global(.markdown-rendered-block:last-child > :last-child) {
  margin-bottom: 0;
}
.markdown-content :global(:is(h1, h2, h3, h4, h5, h6)) {
  margin-block: 0.35rem;
  font-size: inherit;
  font-weight: 600;
}
/* 字号按原文级别取，不按语义标签：对话把 `#` 抬为 h2，否则会与 `##` 同号。 */
.markdown-content[data-variant='document'] :global([data-markdown-heading]) {
  margin-block: 1rem 0.5rem;
  line-height: 1.4;
}
.markdown-content[data-variant='document'] :global([data-markdown-heading='1']) {
  font-size: 1.25rem;
}
.markdown-content[data-variant='document'] :global([data-markdown-heading='2']) {
  font-size: 1.125rem;
}
.markdown-content[data-variant='document'] :global([data-markdown-heading='3']) {
  font-size: 1rem;
}
.markdown-content :global(ul),
.markdown-content :global(ol) {
  padding-inline-start: 1.2rem;
}
.markdown-content :global(ul) {
  list-style: disc;
}
.markdown-content :global(ol) {
  list-style: decimal;
}
.markdown-content :global(code) {
  font-family: var(--font-technical);
  background: color-mix(in oklab, currentColor 12%, transparent);
}
.markdown-content :global(pre) {
  white-space: pre-wrap;
}
.markdown-content :global(blockquote) {
  border-inline-start: 2px solid var(--markdown-border, color-mix(in oklab, currentColor 25%, transparent));
  padding-inline-start: 0.5rem;
}
.markdown-content :global(table) {
  width: 100%;
  table-layout: fixed;
  border-collapse: collapse;
}
.markdown-content :global(th),
.markdown-content :global(td) {
  border: 1px solid var(--markdown-border, color-mix(in oklab, currentColor 25%, transparent));
  padding: 0.15rem;
}
.markdown-content :global(.markdown-rendered-block:first-child > :is(p, pre, blockquote, ul, ol, table):first-child) {
  margin-top: var(--markdown-first-margin, 0);
}
</style>
