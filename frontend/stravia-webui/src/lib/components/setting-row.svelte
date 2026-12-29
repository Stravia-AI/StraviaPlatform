<script lang="ts" module>
import type { Snippet } from 'svelte'

import type { FieldControlSize } from '../../../vendor/dawnroof-ui/src/ui/field/field-sizes.js'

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
import Component from '@dawnroof/ui/components/setting-row'
import * as m from '#lib/paraglide/messages.js'

let props: SettingRowProps = $props()
</script>

<Component editLabel={m.common_edit()} hintLabel={m.common_field_help()} {...props} />
