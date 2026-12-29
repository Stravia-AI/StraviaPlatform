<script lang="ts">
import Controls from '@dawnroof/ui/components/time-window-controls'
import type { Snippet } from 'svelte'
import * as m from '#lib/paraglide/messages.js'
import { formatLogTime } from '#lib/format.js'
interface PresetOption {
  value: string
  label: string
}

interface Props {
  /** 预设选项；label 同时作为下拉项文本。 */
  presets: readonly PresetOption[]
  /** 当前预设值；空串表示自定义范围。 */
  value: string
  selectedLabel: string
  startMs: number
  endMs: number
  live: boolean
  /** 预设下拉的 aria-label。 */
  selectLabel: string
  /** 起止范围按钮的 aria-label。 */
  rangeLabel: string
  /** 较早按钮的 aria-label；可见文案固定为“较早”。 */
  olderLabel: string
  /** 较新按钮的 aria-label；可见文案固定为“较新”。 */
  newerLabel: string
  olderDisabled?: boolean
  newerDisabled?: boolean
  /** 全屏时下拉内容需要挂到工作区节点内。 */
  portalTarget?: HTMLElement
  onpreset: (value: string) => unknown
  onolder: () => unknown
  onnewer: () => unknown
  onrange: () => unknown
  /** 调用方自带的时间条尾部动作（刷新锚点、全屏等）。 */
  trailing?: Snippet
}

let { selectLabel, rangeLabel, olderLabel, newerLabel, ...props }: Props = $props()
</script>

<Controls
  {...props}
  formatTime={formatLogTime}
  labels={{
    select: selectLabel,
    range: rangeLabel,
    older: olderLabel,
    newer: newerLabel,
    live: m.observation_live(),
  }} />
