<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { TOKEN_ACTIVITY_SCALE_STYLE } from './token-activity-shared.js'
</script>

<div
  class="flex min-h-[1.35rem] shrink-0 items-center gap-1.5 text-xs leading-4 whitespace-nowrap text-muted-foreground"
  style={TOKEN_ACTIVITY_SCALE_STYLE}>
  <span>{m.stats_activity_less()}</span>
  <span class="token-activity-swatch size-3 shrink-0 rounded-[3px] bg-secondary" aria-hidden="true"></span>
  <span class="token-activity-ramp h-3 w-16 shrink-0 rounded-[3px]" aria-hidden="true"></span>
  <span>{m.stats_activity_more()}</span>
</div>

<style>
.token-activity-swatch {
  box-shadow: inset 0 0 0 1px var(--activity-edge-empty);
}

.token-activity-ramp {
  background-image: linear-gradient(in oklch to right, var(--activity-low), var(--activity-high));
  box-shadow: inset 0 0 0 1px var(--activity-edge-active);
}
</style>
