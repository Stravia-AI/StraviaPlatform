<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ProviderMark from '#lib/components/provider-mark.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { cn } from '#lib/utils.js'
import XIcon from '@lucide/svelte/icons/x'

let {
  name,
  version,
  svg,
  stage,
  bytes,
  percent,
  retained,
  done,
  onCancel,
  onClose,
  onRetry,
}: {
  name: string
  version: string
  svg?: string | null
  stage: string
  bytes?: string
  percent?: number
  retained?: string | null
  done?: boolean
  onCancel?: () => void
  onClose?: () => void
  onRetry?: () => void
} = $props()
</script>

<div
  class="plugin-progress flex items-start gap-2.5 rounded-xl border bg-popover/90 px-3.5 py-3 text-popover-foreground shadow-popover backdrop-blur-lg"
  role="status">
  <ProviderMark {name} {svg} class="size-8" />
  <div class="flex min-w-0 flex-1 flex-col gap-1.5">
    <div class="flex items-center gap-1">
      <strong class="min-w-0 flex-1 truncate text-sm font-medium" title={`${name} · ${version}`}>
        {name} · {version}
      </strong>
      {#if onCancel}
        <Button variant="ghost" size="xs" onclick={onCancel}>{m.common_cancel()}</Button>
      {:else if onRetry}
        <Button variant="ghost" size="xs" onclick={onRetry}>{m.common_retry()}</Button>
        <Button variant="ghost" size="icon-xs" aria-label={m.common_close()} onclick={onClose}><XIcon /></Button>
      {:else if done}
        <Button variant="ghost" size="xs" onclick={onClose}>{m.common_close()}</Button>
      {/if}
    </div>
    <div
      class={cn(
        'flex flex-wrap items-center justify-between gap-1 text-xs wrap-anywhere text-muted-foreground tabular-nums',
        done && 'text-success',
        onRetry && 'text-destructive',
      )}>
      <span>
        {stage}{#if retained}
          {m.market_retained({ version: retained })}{/if}
      </span>
      {#if percent != null && !done}<span>{percent}%</span>{/if}
      {#if bytes}<span class="text-muted-foreground">{bytes}</span>{/if}
    </div>
    <div
      role={onRetry ? undefined : 'progressbar'}
      aria-hidden={onRetry ? true : undefined}
      aria-label={onRetry ? undefined : name}
      aria-valuenow={percent}
      aria-valuetext={onRetry ? undefined : percent == null ? stage : `${stage} ${percent}%`}
      class="h-1 overflow-hidden rounded-full bg-muted">
      <div
        class={cn(
          'h-full rounded-full bg-brand',
          done && 'bg-success',
          onRetry && 'bg-destructive',
          percent == null && !onRetry && 'indeterminate',
        )}
        style:width={percent != null ? `${percent}%` : undefined}>
      </div>
    </div>
  </div>
</div>

<style>
:global([data-sonner-toast]):has(.plugin-progress) {
  width: min(344px, calc(100vw - 36px));
  right: 0;
  left: auto;
}
:global([data-sonner-toaster][data-x-position='right'][data-y-position='bottom']):has(.plugin-progress) {
  right: max(18px, env(safe-area-inset-right));
  bottom: max(18px, env(safe-area-inset-bottom));
  left: auto;
}
.indeterminate {
  width: 40%;
}
@media (prefers-reduced-motion: no-preference) {
  .indeterminate {
    animation: scan 1.2s ease-in-out infinite alternate;
  }
}
@keyframes scan {
  to {
    transform: translateX(150%);
  }
}
</style>
