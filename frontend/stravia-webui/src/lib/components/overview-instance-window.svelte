<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { extractBackendErrorCode } from '#lib/backend-error.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { formatNumber } from '#lib/format.js'
import { readInstanceWindow } from '#lib/instance-window.js'
import { localeState } from '#lib/localization.svelte.js'
import * as m from '#lib/paraglide/messages.js'

const quota = createQuery(() => ({
  queryKey: ['instance-window'],
  queryFn: readInstanceWindow,
  retry: false,
  gcTime: 0,
  refetchInterval: (query) => (query.state.data === null ? false : 60_000),
}))
// 刷新失败后不能用缓存的可用量作为当前读数。
const snapshot = $derived(quota.isSuccess ? quota.data : null)
const failure = $derived.by(() => {
  if (!quota.isError) return null
  switch (extractBackendErrorCode(quota.error)) {
    case 'instance_clock_anomaly':
      return m.instance_window_clock_anomaly()
    case 'instance_window_unavailable':
      return m.instance_window_unavailable()
    default:
      return m.common_unavailable()
  }
})

function releaseTime(ms: number): string {
  return new Intl.DateTimeFormat(localeState.current, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23',
    timeZoneName: 'shortOffset',
  }).format(ms)
}
</script>

{#if snapshot || failure}
  <section class="flex min-w-0 flex-col gap-2 text-sm tabular-nums" aria-label={m.instance_window_title()}>
    <div class="flex flex-wrap items-center gap-x-4 gap-y-1">
      <div class="me-auto flex flex-wrap items-center gap-2">
        <h2 class="font-medium">{m.instance_window_title()}</h2>
        {#if snapshot}
          <Field.Help
            hint={snapshot.limit === null
              ? m.instance_window_rules()
              : m.instance_window_scope({ limit: formatNumber(snapshot.limit) }) + ' · ' + m.instance_window_rules()} />
        {/if}
        <span class="text-xs text-muted-foreground">{m.stats_last_24h()}</span>
      </div>
      {#if snapshot}
        <span>
          {m.common_total_requests()}
          {formatNumber(snapshot.total)}
          {#if snapshot.limit !== null}
            / {formatNumber(snapshot.limit)}{/if}
        </span>
        {#if snapshot.available !== null}
          <strong class="font-medium">
            {m.instance_window_remaining({ remaining: formatNumber(snapshot.available) })}
          </strong>
        {:else}
          <span>{m.api_key_editor_unlimited()}</span>
        {/if}
      {/if}
      <Button
        variant="ghost"
        size="icon-sm"
        aria-label={m.instance_window_refresh()}
        title={m.instance_window_refresh()}
        disabled={quota.isFetching}
        onclick={() => void quota.refetch()}>
        {#if quota.isFetching}<Spinner />{:else}<RefreshCwIcon />{/if}
      </Button>
    </div>
    {#if failure}
      <Alert.Root variant="destructive"><Alert.Description>{failure}</Alert.Description></Alert.Root>
    {:else if snapshot && snapshot.earliest_release_at_ms !== null}
      {@const time = releaseTime(snapshot.earliest_release_at_ms)}
      {#if snapshot.available === 0}
        <Alert.Root variant="warning">
          <TriangleAlertIcon />
          <Alert.Title>{m.instance_window_exhausted()}</Alert.Title>
          <Alert.Description>{m.instance_window_release({ time })}</Alert.Description>
        </Alert.Root>
      {:else}
        <p class="text-xs text-muted-foreground">{m.instance_window_next_release({ time })}</p>
      {/if}
    {/if}
  </section>
{/if}
