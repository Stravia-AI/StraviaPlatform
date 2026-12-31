<script lang="ts">
import type { ComponentProps, Snippet } from 'svelte'
import Picker from '@dawnroof/ui/components/time-window-picker'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'

interface Props extends ComponentProps<typeof Picker> {
  groupLabel: string
  trailing?: Snippet
}

let { range = $bindable(), labels, groupLabel, trailing, ...props }: Props = $props()
</script>

<div class="window-controls flex min-w-0 max-w-full items-center gap-1" role="group" aria-label={groupLabel}>
  <Picker
    bind:range
    locale={localeState.current}
    labels={{
      previous: m.observation_older_window(),
      next: m.observation_newer_window(),
      range: m.observation_choose_range(),
      custom: m.observation_custom_range(),
      live: m.observation_live(),
      returnLive: m.stats_return_live(),
      start: m.observation_start_time(),
      end: m.observation_end_time(),
      hour: m.picker_hour(),
      minute: m.picker_minute(),
      second: m.picker_second(),
      invalid: m.window_invalid_time(),
      order: m.stats_range_order_invalid(),
      bounds: m.window_future(),
      tooLong: m.window_too_long(),
      cancel: m.common_cancel(),
      apply: m.observation_apply_range(),
      ...labels,
    }}
    {...props} />
  {@render trailing?.()}
</div>
