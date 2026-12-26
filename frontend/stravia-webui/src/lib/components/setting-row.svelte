<script lang="ts" module>
import type { Snippet } from 'svelte'

import type { FieldControlSize } from '#lib/components/ui/field/field-sizes.js'

/** 传给 `children` 的标识：控件用 `aria-labelledby` / `aria-describedby` 关联标题与说明。 */
export interface SettingRowIds {
  titleId: string
  descriptionId: string | undefined
}

export interface SettingRowProps {
  /** 设置名（13px/500）。始终可见。 */
  title: string
  /** 控件的 id。提供后标题渲染为 `<label for>`；开关等不需要时省略并改用 `aria-labelledby`。 */
  labelFor?: string
  /** 一行必要说明：风险或数据流向、约束、禁用原因。可选解释用 `hint`。 */
  description?: string
  /** 说明下方的补充内容，用于带入口的禁用原因等需要链接的必要说明；纯文本说明用 `description`。 */
  note?: Snippet
  /** 可选解释（默认值、单位、示例）。只在标题右侧问号提示中出现，任何宽度一致。 */
  hint?: string
  /** 控件前的等宽 muted 只读值，如版本号、地址、数据量。 */
  value?: string
  /** 控件语义宽度（number、setting、datetime）。并排时控件列取该宽度并贴右缘；上下排布时控件占满整行。自由文本控件不设宽度，改用 `layout="stacked"`。 */
  controlSize?: FieldControlSize
  /**
   * `auto`（默认）：行宽低于 32rem 时标题在上、控件占满宽度，否则左右并排；
   * `inline`：任何宽度都左右排布，用于开关与只读值；
   * `stacked`：任何宽度都标题在上、控件占满整行，用于名称、地址、密钥等自由文本。
   */
  layout?: 'auto' | 'inline' | 'stacked'
  /** 依赖父开关的子设置：紧跟父行，以左侧竖线缩进一级。父开关关闭时由调用方不渲染。 */
  nested?: boolean
  /** 提供后在行尾显示「编辑」，点击打开 Sheet 等显式保存表面；与只读 `value` 摘要配合使用。 */
  onedit?: () => void
  disabled?: boolean
  /** 右侧控件、只读值或动作。可用 `{#snippet children({ titleId, descriptionId })}` 取得关联 id。 */
  children?: Snippet<[SettingRowIds]>
  class?: string
}
</script>

<script lang="ts">
import * as m from '#lib/paraglide/messages.js'

import { Button } from '#lib/components/ui/button/index.js'
import { fieldControlWidths } from '#lib/components/ui/field/field-sizes.js'
import FieldHelp from '#lib/components/ui/field/field-help.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Label } from '#lib/components/ui/label/index.js'
import * as Item from '#lib/components/ui/item/index.js'
import { cn } from '#lib/utils.js'

let {
  title,
  labelFor,
  description,
  note,
  hint,
  value,
  controlSize,
  layout = 'auto',
  nested = false,
  onedit,
  disabled = false,
  children,
  class: className,
}: SettingRowProps = $props()

const id = $props.id()
const titleId = `${id}-title`
const editId = `${id}-edit`
const descriptionId = $derived(description ? `${id}-description` : undefined)
const hasControl = $derived(Boolean(children || value !== undefined || onedit))
</script>

<!--
  设置行：左侧标题（可选一行必要说明与问号提示），右侧控件或只读值；行宽低于 32rem 时标题在上、控件占满宽度（layout="inline" 例外），
  自由文本控件用 layout="stacked" 始终上下排布。行之间 1px 分隔线，首行之上不画线；宽度由所在设置列决定。
-->
<div
  data-slot="setting-row"
  style:--setting-control-width={controlSize ? fieldControlWidths[controlSize] : undefined}
  data-layout={layout}
  data-nested={nested ? 'true' : undefined}
  class={cn(
    // 设置列按可用宽度选择行内距；高控件、长说明和校验反馈可自然撑开。
    '@container/setting-row flex min-h-13 w-full min-w-0 flex-col justify-center py-3 motion-safe:transition-colors motion-safe:duration-[140ms] ease-[cubic-bezier(0.2,0,0,1)]',
    '[[data-slot=setting-row]+&]:border-t [[data-slot=setting-row]+&]:border-border/60',
    nested && 'motion-safe:animate-in motion-safe:fade-in motion-safe:slide-in-from-top-1 motion-safe:duration-150',
    'in-data-[slot=settings-section-panel]:px-(--settings-row-inset,1rem) in-data-[slot=settings-section-panel]:min-h-12.5 in-data-[slot=settings-section-panel]:py-2.75 in-data-[slot=settings-section-panel]:hover:bg-muted/35 dark:in-data-[slot=settings-section-panel]:hover:bg-muted/20',
    className,
  )}>
  <Item.Root
    class={cn(
      'flex-nowrap items-stretch gap-2 border-0 p-0',
      nested && 'ms-2 border-s border-border ps-3.5 in-data-[slot=settings-section-panel]:ms-0',
      layout === 'inline'
        ? ['justify-between gap-4', description || note ? 'items-start' : 'items-center']
        : layout === 'stacked'
          ? 'flex-col'
          : [
              'flex-col @min-[32rem]/setting-row:flex-row @min-[32rem]/setting-row:justify-between @min-[32rem]/setting-row:gap-8',
              description || note ? '@min-[32rem]/setting-row:items-start' : '@min-[32rem]/setting-row:items-center',
            ],
    )}>
    <Item.Content
      class={cn(
        'gap-0.5',
        hasControl &&
          layout === 'auto' &&
          !controlSize &&
          (description || note
            ? '@min-[32rem]/setting-row:min-w-40'
            : '@min-[32rem]/setting-row:flex-none @min-[32rem]/setting-row:max-w-[45%]'),
      )}>
      <Item.Title class="flex-nowrap">
        {#if labelFor}
          <Label id={titleId} for={labelFor} class="min-w-0 text-sm leading-snug font-medium">{title}</Label>
        {:else}
          <span id={titleId} class="min-w-0">{title}</span>
        {/if}
        {#if hint}<FieldHelp {hint} />{/if}
      </Item.Title>
      {#if description}
        <Item.Description id={descriptionId} class="text-xs">{description}</Item.Description>
      {/if}
      {@render note?.()}
    </Item.Content>
    {#if hasControl}
      <Item.Actions
        data-slot="setting-row-control"
        class={cn(
          'gap-3',
          onedit && 'justify-between',
          layout === 'inline'
            ? ['shrink-0 justify-end', value !== undefined && 'max-w-[65%]']
            : layout === 'stacked'
              ? 'w-full'
              : [
                  'w-full @min-[32rem]/setting-row:w-auto @min-[32rem]/setting-row:justify-end',
                  controlSize && '@min-[32rem]/setting-row:shrink-0',
                ],
          controlSize && layout === 'auto' && '@min-[32rem]/setting-row:w-(--setting-control-width)',
        )}>
        {#if value !== undefined}
          <TechnicalValue {value} wrap class="text-muted-foreground" />
        {/if}
        {@render children?.({ titleId, descriptionId })}
        {#if onedit}
          <Button
            id={editId}
            type="button"
            variant="outline"
            size="sm"
            aria-labelledby="{editId} {titleId}"
            aria-describedby={descriptionId}
            {disabled}
            onclick={onedit}>
            {m.common_edit()}
          </Button>
        {/if}
      </Item.Actions>
    {/if}
  </Item.Root>
</div>
