<script lang="ts">
import { tick, type Snippet } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'
import { resolve } from '$app/paths'
import * as m from '#lib/paraglide/messages.js'
import DownloadIcon from '@lucide/svelte/icons/download'
import XIcon from '@lucide/svelte/icons/x'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'

import { createQuery } from '@tanstack/svelte-query'
import { capabilitiesQueryOptions } from '#lib/admin-client.js'
import ExtensionSlot from '#lib/components/extension-slot.svelte'
import type { CredentialHitHighlight } from '#lib/credential-hit-highlights.js'
import { formatLatency, formatLogTime, formatExactCount, formatCompactCount, formatTps } from '#lib/format.js'
import DiagnosticModeSwitch from './diagnostic-mode-switch.svelte'
import DiagnosticCacheUsage from './diagnostic-cache-usage.svelte'
import { diagnosticMode } from '#lib/observation-diagnostic-mode.js'
import { separateInputTokens } from '#lib/stats-chart.js'
import ObservationConversation from '#lib/components/observation-conversation.svelte'
import PlatformToolDiagnosticsRow from '#lib/components/platform-tool-diagnostics-row.svelte'
import PrefixDiagnosticsPanel from '#lib/components/prefix-diagnostics-panel.svelte'
import VirtualLog from '@dawnroof/ui/components/virtual-log'
import type { VirtualRow } from '#lib/virtual-list.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import {
  clientErrorTitle,
  clientErrorTypeLabel,
  clientErrorTypeTone,
  failureOriginLabel,
  observationDebugStatusLabel,
  upstreamErrorOutcomeLabel,
  upstreamErrorOutcomeTone,
} from '#lib/observation-labels.js'
import { interactionDisplayStatus } from '#lib/observation-chain-visibility.js'
import {
  diagnosticStatusLabel,
  observationEventSummary,
  observationStatusTone,
} from '#lib/observation-event-summary.js'
import { extractRunPrefixDiagnostics, parsePrefixDiagnostics } from '#lib/observation-prefix-diagnostics.js'
import { parsePlatformToolDiagnostics, platformToolResource, resolveExecutionBackend } from '#lib/observation-worker.js'
import {
  formatAudioDuration,
  formatCharCount,
  formatImageCount,
  formatPhysicalMetricsSummary,
} from '#lib/physical-metrics.js'
import {
  deriveEventItems,
  deriveTimeline,
  eventKey,
  itemEvents,
  itemKey,
  processGroup,
  type StreamItem,
  type TimelineEvent,
} from '#lib/observation-timeline.js'
import type {
  ClientErrorDetail,
  InteractionDetail,
  LiveContentBlock,
  RunDetail,
  UpstreamErrorDetail,
} from '#lib/types.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'

interface Props {
  interaction?: InteractionDetail
  clientError?: ClientErrorDetail
  upstreamError?: UpstreamErrorDetail
  error?: string
  onretry?: () => void
  oninteraction?: () => void
  liveBlocks?: LiveContentBlock[]
  liveActive?: boolean
  liveContentEpoch?: number
  liveGap?: boolean
  liveCapacity?: boolean
  olderLoading?: boolean
  onolder?: () => Promise<void>
  credentialHits?: CredentialHitHighlight
  loading?: boolean
  activeTab: string
  onclose: () => void
  onbundle: () => void
  onlatest?: () => void
  workerNames?: ReadonlyMap<string, string>
}

let {
  interaction,
  clientError,
  upstreamError,
  error,
  onretry,
  oninteraction,
  liveBlocks = [],
  liveActive = true,
  liveContentEpoch = 0,
  liveGap = false,
  liveCapacity = false,
  olderLoading = false,
  onolder,
  credentialHits,
  loading = false,
  activeTab = $bindable(),
  onclose,
  onbundle,
  onlatest,
  workerNames,
}: Props = $props()

// 折叠的 Run 摘要加行间距的大致高度，只用于尚未测量的行。
const DIAGNOSTIC_RUN_HEIGHT = 72

const capabilities = createQuery(() => capabilitiesQueryOptions())
const mode = $derived(interaction ? $diagnosticMode : undefined)
const timeline = $derived(deriveTimeline(interaction, clientError, mode))
// 行滚出虚拟列表窗口会被回收，展开状态不能留在行里；按所属对象分区，切换对象不会串用。
const openRows = new SvelteSet<string>()
const disclosureScope = $derived(
  upstreamError
    ? `upstream:${upstreamError.error.id}`
    : interaction
      ? `interaction:${interaction.interaction.id}`
      : 'client',
)
function rowDisclosure(kind: 'run' | 'group' | 'event', id: string) {
  const key = `${disclosureScope}\u0000${kind}\u0000${id}`
  return {
    open: openRows.has(key),
    onOpenChange: (open: boolean) => {
      if (open) openRows.add(key)
      else openRows.delete(key)
    },
  }
}
const upstreamItems = $derived(upstreamError ? deriveEventItems(upstreamError.events) : [])
const title = $derived(
  upstreamError
    ? (upstreamError.error.error.code ?? upstreamError.error.error.message ?? m.observation_upstream_errors())
    : timeline.title,
)

let flashRun = $state<string | null>(null)
let flashTimer: ReturnType<typeof setTimeout> | undefined
let diagnosticsLog = $state<{ reveal(key: string): boolean }>()
function jumpToRun(runId: string | null) {
  if (!runId || !diagnosticsLog?.reveal(runId)) return
  flashRun = runId
  clearTimeout(flashTimer)
  flashTimer = setTimeout(() => {
    if (flashRun === runId) flashRun = null
  }, 1600)
}

async function showRunInDiagnostics(runId: string) {
  activeTab = 'diagnostics'
  // 诊断列表在切换页签后才挂载；等它出现再登记跳转目标。
  await tick()
  jumpToRun(runId)
}
</script>

{#snippet eventRow(event: TimelineEvent)}
  {@const summary = observationEventSummary(event, mode, event.run_id ? timeline.metrics.get(event.run_id) : undefined)}
  <!-- 原始详情展示存储的事件：合并事件拆出的尝试行与轮次行都指向同一条存储记录。 -->
  {@const stored = event.stored ?? event}
  {@const resource = event.kind === 'platform_tool_started' ? platformToolResource(event.payload) : null}
  {@const toolDiagnostics =
    event.kind === 'platform_tool_finished' ? parsePlatformToolDiagnostics(event.payload) : null}
  {@const prefixDiagnostics = event.kind === 'checkpoint' ? parsePrefixDiagnostics(event.payload) : null}
  <li class="stream-item">
    <Collapsible.Root {...rowDisclosure('event', eventKey(event))}>
      <Collapsible.Trigger
        class="stream-row"
        data-tone={summary.tone}
        data-sequence={event.attempt ? undefined : event.sequence}
        data-attempt-of={event.attempt ? event.sequence : undefined}>
        <span class="stream-text" title={summary.facts.map((fact) => `${fact.label} ${fact.value}`).join(' · ')}>
          <strong>{summary.title}</strong>
          {#each summary.facts.filter((fact) => mode !== 'professional' || fact.count == null) as fact (fact.label)}
            <span class="fact">
              <span class={fact.hideLabel ? 'sr-only' : 'fact-label'}>{fact.label} </span><span
                class="fact-value"
                title={fact.count == null ? undefined : m.usage_exact_value({ value: formatExactCount(fact.count) })}>
                {fact.value}
              </span>
            </span>
          {/each}
        </span>
        <time class="stream-time" title={formatLogTime(event.occurred_at)}>
          {timeline.offsetLabel(event.occurred_at)}
        </time>
        <ChevronRightIcon size={14} class="stream-chev" aria-hidden="true" />
      </Collapsible.Trigger>
      {#if toolDiagnostics || resource}
        <PlatformToolDiagnosticsRow diagnostics={toolDiagnostics} {resource} {workerNames} class="event-diagnostics">
          {#snippet links(props)}
            <ExtensionSlot slot="tool-diagnostics:links" capabilities={capabilities.data?.capabilities ?? []} {props} />
          {/snippet}
        </PlatformToolDiagnosticsRow>
      {/if}
      {#if summary.note}<p class="event-note">{summary.note}</p>{/if}
      <Collapsible.Content>
        {#snippet child({ props, open })}
          <div {...props}>
            {#if open}
              <div class="row-detail">
                <dl class="detail-grid">
                  {#if mode === 'professional'}
                    {#each summary.facts.filter((fact) => fact.count != null) as fact (fact.label)}
                      <div>
                        <dt>{fact.label}</dt>
                        <dd class="font-technical">{formatExactCount(fact.count)}</dd>
                      </div>
                    {/each}
                  {/if}
                  <div>
                    <dt>{m.observation_event_type()}</dt>
                    <dd class="event-kind"><code>{stored.kind}</code></dd>
                  </div>
                  <div>
                    <dt>{m.observation_event_sequence()}</dt>
                    <dd class="font-technical">{stored.sequence}</dd>
                  </div>
                  <div>
                    <dt>{m.failed_request_time()}</dt>
                    <dd>{formatLogTime(stored.occurred_at)}</dd>
                  </div>
                </dl>
                {#if prefixDiagnostics}
                  <PrefixDiagnosticsPanel diagnostics={prefixDiagnostics} {mode} class="mb-2" />
                {/if}
                <pre>{JSON.stringify(stored.payload, null, 2)}</pre>
              </div>
            {/if}
          </div>
        {/snippet}
      </Collapsible.Content>
    </Collapsible.Root>
  </li>
{/snippet}

{#snippet streamItem(item: StreamItem)}
  {@const events = itemEvents(item)}
  {#if item.type === 'event'}
    {@render eventRow(item.event)}
  {:else if events.length === 1 && item.type !== 'transition'}
    {@render eventRow(events[0])}
  {:else}
    {@const group = item.type === 'process' ? processGroup(events) : null}
    <li class="stream-item stream-group" data-group={item.type}>
      <Collapsible.Root {...rowDisclosure('group', itemKey(item))}>
        <Collapsible.Trigger class="stream-row" data-tone="neutral" data-group={item.type}>
          <span class="stream-text">
            <strong>
              {item.type === 'tools'
                ? m.observation_tool_handoffs({ tool: item.name ?? m.observation_event_tool(), count: events.length })
                : item.type === 'transition'
                  ? m.observation_diag_transitions({ count: events.length })
                  : group?.label}
            </strong>
            {#if group?.titles}<span class="group-titles">{group.titles}</span>{/if}
          </span>
          <time
            class="stream-time"
            title="{formatLogTime(events[0].occurred_at)} – {formatLogTime(events[events.length - 1].occurred_at)}">
            {timeline.offsetLabel(events[0].occurred_at)}
          </time>
          <ChevronRightIcon size={14} class="stream-chev" aria-hidden="true" />
        </Collapsible.Trigger>
        <Collapsible.Content>
          {#snippet child({ props, open })}
            <div {...props}>
              {#if open}
                <ol class="branch sub">
                  {#each events as event (eventKey(event))}
                    {@render eventRow(event)}
                  {/each}
                </ol>
              {/if}
            </div>
          {/snippet}
        </Collapsible.Content>
      </Collapsible.Root>
    </li>
  {/if}
{/snippet}

{#snippet requestActions(requestId: string)}
  <ExtensionSlot
    slot="request-history:detail-actions"
    capabilities={capabilities.data?.capabilities ?? []}
    props={{ requestId }} />
{/snippet}

{#snippet runBlock(run: RunDetail)}
  {@const ordinal = timeline.runIndex.get(run.id)}
  {@const items = timeline.streams.get(run.id) ?? []}
  {@const parentIndex = run.parent_run_id ? (timeline.runIndex.get(run.parent_run_id) ?? null) : null}
  <!-- 父 Run 仍在未加载的更早区间时只显示编号，不提供跳转。 -->
  {@const parentShown = parentIndex !== null && parentIndex > timeline.orderedRuns.length - timeline.visibleRuns.length}
  {@const metrics = timeline.metrics.get(run.id)}
  {@const runPrefixDiagnostics = extractRunPrefixDiagnostics(run)}
  {@const disclosure = rowDisclosure('run', run.id)}
  {@const single = timeline.orderedRuns.length === 1}
  {@const model = run.model_display_name?.trim() || run.route_id}
  {@const headlineTarget =
    single && metrics?.upstream.length === 1 && !metrics.upstream[0].isWorker ? metrics.upstream[0] : null}
  {@const otherTargets = headlineTarget ? [] : (metrics?.upstream ?? [])}
  {@const showCache = !disclosure.open || !runPrefixDiagnostics.length}
  {@const usage = [
    [m.observation_usage_input(), separateInputTokens(run.usage.input_tokens, run.usage.cache_write_tokens)],
    [m.observation_usage_output(), run.usage.output_tokens],
    [m.observation_usage_cache_read(), showCache ? run.usage.cache_read_tokens : null],
    [m.observation_usage_cache_write(), showCache ? run.usage.cache_write_tokens : null],
  ] as const}
  <div class="stream-run" id="obs-run-{run.id}" data-flash={flashRun === run.id || null}>
    <Collapsible.Root {...disclosure}>
      <div class="run-band">
        <Collapsible.Trigger
          class="stream-row run-head"
          data-tone={observationStatusTone(run.status)}
          data-run={run.id}>
          <span class="run-summary">
            <span class="run-title">
              <span class="stream-text">
                <span class="run-idx font-technical">R{ordinal}</span>
                {#if !single || model !== title}<strong class="font-structural">{model}</strong>{/if}
                {#if headlineTarget}
                  <span class="truncate" title={headlineTarget.model}>
                    {#if headlineTarget.model !== title}<strong>{headlineTarget.model}</strong>{/if}
                    {#if headlineTarget.provider}<span class="run-metric-label">
                        {headlineTarget.model !== title ? ' · ' : ''}{headlineTarget.provider}
                      </span>{/if}
                  </span>
                {/if}
                <!-- 标题行不放标签：状态由主干圆点形状与颜色表达，文字只留给读屏；中断与记录不完整在事件流和告警中呈现。 -->
                <span class="sr-only">{diagnosticStatusLabel(run.status, mode)}</span>
              </span>
              <time class="stream-time" title={formatLogTime(run.started_at)}>
                {timeline.offsetLabel(run.started_at)}
              </time>
              <ChevronRightIcon size={14} class="stream-chev" aria-hidden="true" />
            </span>
            <span class="run-metrics">
              {#each otherTargets as target (`${target.model}\u0000${target.provider ?? ''}`)}
                <span class="run-metric">
                  <span class="run-metric-value">{target.model}</span>
                  {#if target.provider}<span class="run-metric-label">· {target.provider}</span>{/if}
                  {#if target.isWorker}
                    <Badge variant="secondary" size="xs">
                      {m.observation_backend_worker_badge()}
                    </Badge>
                  {/if}
                </span>
              {/each}
              {#if metrics?.durationMs != null}{@render runMetric(
                  m.logs_duration_short(),
                  formatLatency(metrics.durationMs),
                )}{/if}
              {#if metrics?.firstTokenMs != null}{@render runMetric(
                  m.logs_first_token_short(),
                  formatLatency(metrics.firstTokenMs),
                )}{/if}
              {#if metrics?.tps != null}{@render runMetric(m.logs_token_speed(), formatTps(metrics.tps))}{/if}
              {#each usage as [label, value] (label)}
                {#if value != null}{@render tokenMetric(label, value)}{/if}
              {/each}
              {#if (run.usage.image_count ?? 0) > 0}
                {@render runMetric(m.stats_images(), formatImageCount(run.usage.image_count))}
              {/if}
              {#if (run.usage.input_characters ?? 0) > 0}
                {@render runMetric(m.stats_input_characters(), formatCharCount(run.usage.input_characters))}
              {/if}
              {#if (run.usage.audio_duration_ms ?? 0) > 0}
                {@render runMetric(m.stats_audio_duration(), formatAudioDuration(run.usage.audio_duration_ms))}
              {/if}
            </span>
          </span>
        </Collapsible.Trigger>
        {#if run.parent_run_id}
          {#if parentShown}
            <button
              type="button"
              class="run-parent"
              title={m.observation_run_jump_to({ index: `R${parentIndex}` })}
              onclick={() => jumpToRun(run.parent_run_id)}>
              {m.observation_run_continued_from({ index: `R${parentIndex}` })}
            </button>
          {:else if parentIndex !== null}
            <span class="run-parent" data-muted>{m.observation_run_continued_from({ index: `R${parentIndex}` })}</span>
          {:else}
            <span class="run-parent" data-muted>{m.observation_run_continued_external()}</span>
          {/if}
        {/if}
      </div>
      <!-- 记录不完整是判断依据，不随事件流一起折叠。 -->
      {#if run.trace?.status === 'partial'}
        <Alert.Root variant="warning" role="status" class="stream-alert">
          <Alert.Description>
            {m.observation_partial_trace({ reasons: run.trace?.reasons.join(', ') || m.observation_trace_missing() })}
          </Alert.Description>
        </Alert.Root>
      {/if}
      <Collapsible.Content>
        {#snippet child({ props, open })}
          <div {...props}>
            {#if open}
              <dl class="row-detail detail-grid run-info">
                {#if mode === 'professional'}
                  <div class="identifier">
                    <dt>{m.observation_run_id()}</dt>
                    <dd><TechnicalValue value={run.id} copyable class="block" /></dd>
                  </div>
                  <div class="identifier">
                    <dt>{m.observation_route()}</dt>
                    <dd><TechnicalValue value={run.route_id} copyable class="block" /></dd>
                  </div>
                  {#if !single && formatLogTime(run.started_at) !== formatLogTime(interaction?.interaction.started_at)}
                    <div>
                      <dt>{m.failed_request_time()}</dt>
                      <dd>{formatLogTime(run.started_at)}</dd>
                    </div>
                  {/if}
                {/if}
                <div>
                  <dt>{m.observation_protocol()}</dt>
                  <dd class="font-technical">{run.ingress_protocol}</dd>
                </div>
                <div>
                  <dt>{m.observation_delivery()}</dt>
                  <dd>{run.client_output_committed ? m.observation_committed() : m.observation_not_committed()}</dd>
                </div>
                {#if mode === 'professional' && run.parent_run_id}
                  <div class="identifier">
                    <dt>{m.observation_parent_run()}</dt>
                    <dd><TechnicalValue value={run.parent_run_id} copyable class="block" /></dd>
                  </div>
                {/if}
                {#if run.linked_ops?.length}
                  <div>
                    <dt>{m.observation_linked_platform_ops()}</dt>
                    <dd class="flex flex-wrap gap-1.5">
                      {#each run.linked_ops as op (op.op_id)}
                        <a
                          href={resolve(`admin/logs?tab=platform-errors&op=${encodeURIComponent(op.op_id)}`)}
                          class="font-technical text-xs text-brand underline underline-offset-2">
                          {op.domain} ({op.reason})
                        </a>
                      {/each}
                    </dd>
                  </div>
                {/if}
              </dl>
              <!-- 网关接纳请求时以请求标识作为观测 Run 的标识，不使用交互或尝试标识。 -->
              {@render requestActions(run.id)}
              {#if runPrefixDiagnostics.length}
                <div class="prefix-diag-stack">
                  {#if runPrefixDiagnostics.length > 1}
                    <section class="prefix-diag-run-cache" data-prefix-run-cache-summary="">
                      <div class="prefix-diag-run-cache-head">
                        <span class="prefix-diag-run-cache-title">
                          {m.observation_prefix_diagnostics_run_cache_total()}
                        </span>
                        <span class="prefix-diag-run-cache-note">
                          {m.observation_prefix_diagnostics_run_cache_total_note()}
                        </span>
                      </div>
                      <DiagnosticCacheUsage usage={run.usage} />
                    </section>
                  {/if}
                  {#each runPrefixDiagnostics as diag, idx (`${run.id}:${idx}:${diag.controls_hash_prefix}:${diag.trajectory_epoch}`)}
                    <PrefixDiagnosticsPanel
                      diagnostics={diag}
                      {mode}
                      usage={runPrefixDiagnostics.length === 1 ? run.usage : undefined}
                      attemptLabel={runPrefixDiagnostics.length > 1
                        ? m.observation_prefix_diagnostics_attempt_label({ index: idx + 1 })
                        : undefined} />
                  {/each}
                </div>
              {/if}
              {#if items.length}
                <h4 class="px-2 py-1 text-xs font-semibold">{m.observation_diag_process()}</h4>
                <ol class="branch">
                  {#each items as item (itemKey(item))}
                    {@render streamItem(item)}
                  {/each}
                </ol>
              {/if}
            {/if}
          </div>
        {/snippet}
      </Collapsible.Content>
    </Collapsible.Root>
  </div>
{/snippet}

{#snippet runMetric(label: string, value: string)}
  <span class="run-metric">
    <span class="run-metric-label">{label}</span> <span class="run-metric-value">{value}</span>
  </span>
{/snippet}

{#snippet tokenMetric(label: string, value: number)}
  <span class="run-metric">
    <span class="run-metric-label">{label}</span>
    <span class="run-metric-value" title={m.usage_exact_value({ value: formatExactCount(value) })}>
      {formatCompactCount(value)}
    </span>
  </span>
{/snippet}

<header class="flex items-start justify-between gap-3 border-b p-4">
  <div class="min-w-0">
    <h2 class="font-structural truncate text-lg font-semibold">{title}</h2>
  </div>
  <Button variant="ghost" size="icon" aria-label={m.common_close()} onclick={onclose}><XIcon /></Button>
</header>

{#if onlatest}
  <div class="border-b px-4 py-3">
    <Button variant="outline" class="h-auto w-full justify-start whitespace-normal text-start" onclick={onlatest}>
      {m.observation_moved_to_latest()}
    </Button>
  </div>
{/if}

{#if liveCapacity}
  <Alert.Root><Alert.Title>{m.observation_live_capacity()}</Alert.Title></Alert.Root>
{/if}

{#if liveGap}
  <Alert.Root variant="destructive"><Alert.Title>{m.observation_live_save_failed()}</Alert.Title></Alert.Root>
{/if}

{#if error && (interaction || clientError || upstreamError)}
  <RequestFailure message={error} retry={onretry} />
{/if}
{#snippet diagnosticRun(run: RunDetail, index: number)}
  {@const gap = index > 0 ? timeline.gapLabel(timeline.visibleRuns[index - 1], run) : null}
  {#if gap}<div class="stream-gap" role="separator" aria-label={gap}><span>{gap}</span></div>{/if}
  {@render runBlock(run)}
{/snippet}

{#snippet diagnosticRuns(_group: string, parts: VirtualRow<RunDetail>[], measured: Snippet<[VirtualRow<RunDetail>]>)}
  <ol class="stream">
    {#each parts as part (part.key)}{@render measured(part)}{/each}
  </ol>
{/snippet}

{#if loading && !interaction && !clientError && !upstreamError}
  <div class="grid flex-1 place-items-center">
    <p class="text-sm text-muted-foreground">{m.observation_loading_details()}</p>
  </div>
{:else if error && !interaction && !clientError && !upstreamError}
  <RequestFailure message={error} retry={onretry} />
{:else if upstreamError}
  {@const errorBackend = resolveExecutionBackend(upstreamError.error)}
  {@const errorPhysical = formatPhysicalMetricsSummary(upstreamError.error)}
  <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-4">
    <Alert.Root variant="destructive" class="max-w-(--reading-max-width)">
      <Alert.Title>{upstreamError.error.error.code ?? m.observation_upstream_errors()}</Alert.Title>
      <Alert.Description>
        <p class="whitespace-pre-wrap break-words">
          {upstreamError.error.error.message ?? m.observation_failure_diagnostic_missing()}
        </p>
        <div class="flex flex-wrap items-center gap-2">
          <Badge variant={upstreamErrorOutcomeTone(upstreamError.error.outcome)}>
            {upstreamErrorOutcomeLabel(upstreamError.error.outcome)}
          </Badge>
          {#if upstreamError.error.error.status_code !== null}
            <span class="font-technical text-xs">HTTP {upstreamError.error.error.status_code}</span>
          {/if}
          {#if upstreamError.error.error.upstream_code}
            <span class="font-technical text-xs">
              {m.observation_upstream_error_code()}: {upstreamError.error.error.upstream_code}
            </span>
          {/if}
        </div>
      </Alert.Description>
    </Alert.Root>
    <dl class="detail-grid failure-facts">
      <div>
        <dt>{m.observation_upstream_attempt_id()}</dt>
        <dd><TechnicalValue value={upstreamError.error.id} copyable /></dd>
      </div>
      <div>
        <dt>{m.observation_execution_backend()}</dt>
        <dd class="flex flex-wrap items-center gap-1.5" data-backend-kind={errorBackend.kind}>
          <span>{errorBackend.label}</span>
          {#if errorBackend.isWorker}
            <Badge variant="secondary" size="xs">
              {m.observation_backend_worker_badge()}
            </Badge>
          {/if}
        </dd>
      </div>
      <div>
        <dt>{m.observation_upstream_model()}</dt>
        <dd>{upstreamError.error.upstream_model ?? '—'}</dd>
      </div>
      <div>
        <dt>{m.observation_upstream_route_model()}</dt>
        <dd>{upstreamError.error.model_display_name ?? upstreamError.error.model ?? '—'}</dd>
      </div>
      <div>
        <dt>{m.failed_request_client()}</dt>
        <dd>{upstreamError.error.api_key_name ?? upstreamError.error.client ?? '—'}</dd>
      </div>
      <div>
        <dt>{m.observation_http_status()}</dt>
        <dd class="font-technical">
          {upstreamError.error.error.status_code === null ? '—' : upstreamError.error.error.status_code}
        </dd>
      </div>
      <div>
        <dt>{m.failed_request_origin()}</dt>
        <dd>{failureOriginLabel(upstreamError.error.error.source) ?? '—'}</dd>
      </div>
      <div>
        <dt>{m.observation_error_code()}</dt>
        <dd><TechnicalValue value={upstreamError.error.error.code ?? '—'} /></dd>
      </div>
      <div>
        <dt>{m.observation_upstream_error_code()}</dt>
        <dd><TechnicalValue value={upstreamError.error.error.upstream_code ?? '—'} /></dd>
      </div>
      <div>
        <dt>{m.failed_request_time()}</dt>
        <dd>{formatLogTime(upstreamError.error.started_at)}</dd>
      </div>
      <div>
        <dt>{m.observation_duration()}</dt>
        <dd>{upstreamError.error.duration_ms === null ? '—' : formatLatency(upstreamError.error.duration_ms)}</dd>
      </div>
      {#if errorPhysical}
        <div>
          <dt>{m.observation_physical_usage()}</dt>
          <dd class="font-technical tabular-nums">{errorPhysical}</dd>
        </div>
      {/if}
      <div>
        <dt>{m.observation_debug()}</dt>
        <dd>{observationDebugStatusLabel(upstreamError.error.debug_status)}</dd>
      </div>
    </dl>
    {@render requestActions(upstreamError.error.request_id)}
    {#if upstreamError.error.observation_gap}
      <p role="status">{m.observation_failure_diagnostic_missing()}</p>
    {/if}
    {#each upstreamError.trace?.reasons ?? [] as reason (reason)}
      <p class="max-w-(--reading-max-width) whitespace-pre-wrap break-words">{reason}</p>
    {/each}
    <div class="flex flex-wrap gap-3">
      {#if oninteraction}<Button variant="outline" onclick={oninteraction}>
          {m.observation_open_interaction()}
        </Button>{/if}
      <Button variant="outline" onclick={onbundle}>
        <DownloadIcon data-icon="inline-start" />{m.observation_bundle()}
      </Button>
    </div>
    <h3 class="font-structural font-semibold">{m.observation_upstream_attempts()}</h3>
    {#if upstreamError.attempts.length === 0}
      <p class="text-sm text-muted-foreground">{m.observation_details_unavailable()}</p>
    {:else}
      <ol class="attempt-list">
        {#each upstreamError.attempts as attempt, index (attempt.id)}
          {@const attemptBackend = resolveExecutionBackend(attempt)}
          {@const attemptPhysical = formatPhysicalMetricsSummary(attempt)}
          <li class="attempt" data-current={attempt.id === upstreamError.error.id || undefined}>
            <div class="flex min-w-0 flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
              <span class="font-medium">{m.observation_upstream_attempt({ index: index + 1 })}</span>
              <span class="font-technical text-xs tabular-nums text-muted-foreground">
                {formatLogTime(attempt.started_at)} · {attempt.duration_ms === null
                  ? '—'
                  : formatLatency(attempt.duration_ms)}
              </span>
            </div>
            <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-sm">
              <span class="min-w-0 break-words">{attempt.upstream_model ?? '—'}</span>
              <span
                class="inline-flex items-center gap-1.5 text-muted-foreground"
                data-backend-kind={attemptBackend.kind}>
                <span>{attemptBackend.label}</span>
                {#if attemptBackend.isWorker}
                  <Badge variant="secondary" size="xs">
                    {m.observation_backend_worker_badge()}
                  </Badge>
                {/if}
              </span>
              {#if attemptPhysical}
                <span class="font-technical text-xs tabular-nums text-muted-foreground">{attemptPhysical}</span>
              {/if}
              <span class="font-technical text-xs tabular-nums">
                {[
                  attempt.status_code === null ? null : `HTTP ${attempt.status_code}`,
                  attempt.error_code,
                  failureOriginLabel(attempt.error_source),
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </span>
            </div>
          </li>
        {/each}
      </ol>
    {/if}
    <h3 class="font-structural font-semibold">{m.observation_diagnostics()}</h3>
    <ol class="stream">
      {#each upstreamItems as item (itemKey(item))}
        {@render streamItem(item)}
      {/each}
    </ol>
  </div>
{:else if clientError}
  <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-4">
    <Alert.Root variant="destructive" class="max-w-(--reading-max-width)">
      <Alert.Title>{clientError.request.error.code ?? clientErrorTitle(clientError.request.type)}</Alert.Title>
      <Alert.Description>
        <p class="whitespace-pre-wrap break-words">
          {clientError.request.error.message ?? m.observation_failure_diagnostic_missing()}
        </p>
        {#if clientError.request.error.status_code !== null}<p>HTTP {clientError.request.error.status_code}</p>{/if}
      </Alert.Description>
    </Alert.Root>
    <dl class="detail-grid failure-facts">
      <div>
        <dt>{m.failed_request_request_id()}</dt>
        <dd>{clientError.request.request_id}</dd>
      </div>
      <div>
        <dt>{m.observation_client_error_type()}</dt>
        <dd>
          <Badge variant={clientErrorTypeTone(clientError.request.type)}>
            {clientErrorTypeLabel(clientError.request.type)}
          </Badge>
        </dd>
      </div>
      <div>
        <dt>{m.failed_request_origin()}</dt>
        <dd>{failureOriginLabel(clientError.request.error.source) ?? '—'}</dd>
      </div>
      <div>
        <dt>{m.failed_request_time()}</dt>
        <dd>{formatLogTime(clientError.request.started_at)}</dd>
      </div>
      <div>
        <dt>{m.observation_duration()}</dt>
        <dd>{clientError.request.duration_ms === null ? '—' : formatLatency(clientError.request.duration_ms)}</dd>
      </div>
      <div>
        <dt>{m.observation_debug()}</dt>
        <dd>{observationDebugStatusLabel(clientError.request.debug_status)}</dd>
      </div>
    </dl>
    {@render requestActions(clientError.request.request_id)}
    {#if clientError.request.observation_gap}
      <p role="status">{m.observation_failure_diagnostic_missing()}</p>
    {/if}
    {#each clientError.trace?.reasons ?? [] as reason (reason)}
      <p class="max-w-(--reading-max-width) whitespace-pre-wrap break-words">{reason}</p>
    {/each}
    <div class="flex flex-wrap gap-3">
      {#if oninteraction}<Button variant="outline" onclick={oninteraction}>
          {m.observation_open_interaction()}
        </Button>{/if}
      <Button variant="outline" onclick={onbundle}>
        <DownloadIcon data-icon="inline-start" />{m.observation_bundle()}
      </Button>
    </div>
    <h3 class="font-structural font-semibold">{m.observation_diagnostics()}</h3>
    <ol class="stream">
      {#each timeline.failureItems as item (itemKey(item))}
        {@render streamItem(item)}
      {/each}
    </ol>
  </div>
{:else if !interaction}
  <Empty.Root class="flex-1">
    <Empty.Header><Empty.Title>{m.observation_details_unavailable()}</Empty.Title></Empty.Header>
  </Empty.Root>
{:else}
  <Tabs.Root class="flex min-h-0 flex-1 flex-col" bind:value={activeTab}>
    <div class="flex flex-wrap items-center justify-between gap-2 border-b px-4 py-2">
      <Tabs.List class="h-auto flex-wrap">
        <Tabs.Trigger value="timeline">{m.observation_conversation()}</Tabs.Trigger>
        <Tabs.Trigger value="diagnostics">{m.observation_diagnostics()}</Tabs.Trigger>
      </Tabs.List>
      {#if activeTab === 'diagnostics'}<DiagnosticModeSwitch />{/if}
      <Button variant="outline" size="sm" onclick={onbundle}>
        <DownloadIcon data-icon="inline-start" />{m.observation_bundle()}
      </Button>
    </div>
    <Tabs.Content value="timeline" class="min-h-0 flex-1 overflow-hidden">
      {#if interaction}
        {#key interaction.interaction.id}
          <ObservationConversation
            detail={interaction}
            {liveBlocks}
            {liveActive}
            {liveContentEpoch}
            {olderLoading}
            {onolder}
            {credentialHits}
            {workerNames}
            onjumprun={(runId: string) => void showRunInDiagnostics(runId)} />
        {/key}
      {/if}
    </Tabs.Content>
    <Tabs.Content value="diagnostics" class="min-h-0 flex-1 overflow-hidden">
      {#if interaction}
        <div class="flex h-full min-h-0 flex-col">
          <dl class="diagnostic-overview">
            <div>
              <dt class="text-xs text-muted-foreground">{m.common_status()}</dt>
              <dd class="font-medium">
                {diagnosticStatusLabel(interactionDisplayStatus(interaction.interaction), mode)}
              </dd>
            </div>
            {#if mode === 'professional'}
              <div>
                <dt class="text-xs text-muted-foreground">{m.observation_started()}</dt>
                <dd class="font-technical text-xs">{formatLogTime(interaction.interaction.started_at)}</dd>
              </div>
            {/if}
            <div>
              <dt class="text-xs text-muted-foreground">{m.observation_last_activity()}</dt>
              <dd class="font-technical text-xs">{formatLogTime(interaction.interaction.last_active_at)}</dd>
            </div>
            <div>
              <dt class="text-xs text-muted-foreground">{m.observation_debug()}</dt>
              <dd class="font-medium">{observationDebugStatusLabel(interaction.interaction.debug_status)}</dd>
            </div>
            <div>
              <dt class="text-xs text-muted-foreground">{m.observation_interaction_id()}</dt>
              <dd><TechnicalValue value={interaction.interaction.id} copyable class="block" /></dd>
            </div>
          </dl>
          {#key interaction.interaction.id}
            <div class="min-h-0 flex-1">
              <VirtualLog
                labels={{
                  retry: m.observation_older_retry(),
                  loading: m.observation_older_loading(),
                  latest: m.observation_chat_latest(),
                }}
                bind:this={diagnosticsLog}
                label={m.observation_diagnostics()}
                rows={timeline.visibleRuns}
                rowKey={(run: RunDetail) => run.id}
                estimateSize={() => DIAGNOSTIC_RUN_HEIGHT}
                row={diagnosticRun}
                rowTag="li"
                group={() => 'runs'}
                segment={diagnosticRuns}
                olderCursor={interaction.older_events_cursor}
                {olderLoading}
                {onolder}
                paddingStart={16}
                paddingEnd={16}
                class="diagnostic-log" />
            </div>
          {/key}
        </div>
      {/if}
    </Tabs.Content>
  </Tabs.Root>
{/if}

<style>
:global(.event-diagnostics) {
  margin: 0.125rem 0 0.25rem;
}
.prefix-diag-stack {
  display: flex;
  flex-direction: column;
  gap: 0.75rem;
  margin: 0.25rem 0.5rem 0.5rem;
  padding-block: 0.5rem;
  border-block: 1px solid var(--border);
}
.prefix-diag-run-cache {
  display: flex;
  flex-direction: column;
  gap: 0.375rem;
  font-size: 0.75rem;
}
.prefix-diag-run-cache-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 0.25rem 0.75rem;
}
.prefix-diag-run-cache-title {
  font-size: 0.6875rem;
  font-weight: 600;
  color: var(--foreground);
}
.prefix-diag-run-cache-note {
  font-size: 0.6875rem;
  color: var(--muted-foreground);
}
.diagnostic-overview {
  display: flex;
  flex-wrap: wrap;
  flex: none;
  gap: 0.375rem 1rem;
  border-bottom: 1px solid var(--border);
  padding: 0.5rem 1rem;
  font-size: 0.75rem;
}
.diagnostic-overview > div {
  min-width: 0;
  display: flex;
  align-items: center;
  gap: 0.5rem;
}
.diagnostic-overview dt {
  flex: none;
}
.diagnostic-overview > div:last-child {
  flex: 1 1 11rem;
}
:global(.diagnostic-log) {
  padding-inline: 1rem;
}
.diagnostic-overview dd {
  min-width: 0;
}
/* 诊断流是一条带主干的列表：Run 按时间拍平为并列分段，左边线是唯一主干；
   分组事件的下级列表使用虚线，层级最多两层。 */
.stream,
.branch {
  display: flex;
  flex-direction: column;
  margin: 0;
  margin-inline-start: 0.4rem;
  border-inline-start: 1px solid var(--border);
  padding: 0;
  padding-inline-start: 1rem;
  list-style: none;
}
.branch {
  gap: 0.4375rem;
  margin-block-start: 0.375rem;
}
.branch.sub {
  margin-inline-start: 0.15rem;
  padding-inline-start: 0.85rem;
  border-inline-start-style: dashed;
}
.branch.sub :global(.stream-row)::before {
  inset-inline-start: calc(-0.85rem - 1px - 0.2rem);
  width: 0.4rem;
  height: 0.4rem;
}
.stream-item,
.stream-run {
  min-width: 0;
}
/* 行间距由行内边距承担：虚拟化器只量得到行高，量不到外边距。 */
.stream-run {
  padding-bottom: 0.9rem;
}
/* 相邻请求之间的等待间隔 */
.stream-gap {
  display: flex;
  align-items: center;
  gap: 0.6rem;
  margin-bottom: 0.9rem;
  color: var(--muted-foreground);
  font-family: var(--font-technical);
  font-size: 0.72rem;
  font-variant-numeric: tabular-nums;
}
.stream-gap::before,
.stream-gap::after {
  content: '';
  flex: 1;
  border-top: 1px dashed var(--border);
}
.stream-gap span {
  white-space: nowrap;
}
/* Run 分段带：触发区占满，续接跳转片是右侧独立命中区（不与触发器嵌套）。 */
.run-band {
  display: flex;
  align-items: stretch;
  gap: 0.25rem;
  min-width: 0;
}
.run-band > :global(.stream-row) {
  flex: 1;
  width: auto;
  min-width: 0;
}
.run-idx {
  flex: none;
  border: 1px solid var(--border);
  border-radius: 4px;
  padding: 0 0.3rem;
  color: var(--muted-foreground);
  font-size: 0.68rem;
  line-height: 1.6;
}
.run-parent {
  flex: none;
  align-self: stretch;
  display: inline-flex;
  align-items: center;
  padding: 0 0.6rem;
  border: 0;
  border-inline-start: 1px dashed var(--border);
  background: transparent;
  color: var(--brand);
  font-family: inherit;
  font-size: 0.72rem;
  white-space: nowrap;
  cursor: pointer;
}
button.run-parent:hover {
  background: var(--accent);
}
button.run-parent:focus-visible {
  outline: 2px solid var(--brand);
  outline-offset: -2px;
}
.run-parent[data-muted] {
  color: var(--muted-foreground);
  cursor: default;
}
.stream-run[data-flash] .run-band :global(.stream-row) {
  background: var(--accent);
  box-shadow: inset 2px 0 0 var(--brand);
}
:global(.stream-row) {
  position: relative;
  display: flex;
  width: 100%;
  align-items: center;
  gap: 0.5rem;
  border-radius: var(--radius-md);
  padding: 0.3rem 0.5rem;
  color: var(--foreground);
  font-size: 0.8125rem;
  line-height: 1.45;
  text-align: start;
  cursor: pointer;
}
:global(.stream-row:hover) {
  background: var(--accent);
}
:global(.stream-row)::before {
  content: '';
  position: absolute;
  inset-inline-start: calc(-1rem - 1px - 0.25rem);
  top: 50%;
  width: 0.5rem;
  height: 0.5rem;
  translate: 0 -50%;
  border: 1px solid var(--brand);
  border-radius: 999px;
  background: var(--background);
}
:global(.stream-row[data-tone='success'])::before {
  border-color: var(--success);
  background: var(--success);
}
:global(.stream-row[data-tone='warning'])::before {
  height: 0.2rem;
  border-color: var(--warning);
  border-radius: 0;
  background: var(--warning);
}
:global(.stream-row[data-tone='error'])::before {
  rotate: 45deg;
  border-color: var(--destructive);
  border-radius: 0;
  background: var(--destructive);
}
:global(.run-head)::before {
  /* 与标题行垂直居中：行内边距 0.3rem + 标题行最小高度的一半。 */
  top: calc(0.3rem + 0.875rem);
  inset-inline-start: calc(-1rem - 1px - 0.3rem);
  width: 0.6rem;
  height: 0.6rem;
}
.stream-item[data-group='process'] > :global(.stream-row)::before {
  border-color: var(--muted-foreground);
}
.stream-text {
  display: flex;
  min-width: 0;
  flex: 1;
  align-items: baseline;
  gap: 0.6rem;
  overflow: hidden;
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
}
.stream-text strong {
  overflow: hidden;
  text-overflow: ellipsis;
  flex-shrink: 0;
  max-width: 100%;
  font-weight: 600;
}
.stream-item .stream-text {
  display: block;
  text-overflow: ellipsis;
}
.stream-item .stream-text > :not(:first-child) {
  margin-inline-start: 0.6rem;
}
.fact {
  font-size: 0.75rem;
}
.fact-label {
  margin-inline-end: 0.3rem;
  color: var(--muted-foreground);
}
.group-titles {
  min-width: 0;
  overflow: hidden;
  color: var(--muted-foreground);
  font-size: 0.75rem;
  text-overflow: ellipsis;
  white-space: nowrap;
}
/* Run 摘要：时间与展开箭头只跟随标题行。 */
.run-summary {
  display: flex;
  min-width: 0;
  flex: 1;
  flex-direction: column;
  gap: 0.375rem;
}
.run-title {
  display: flex;
  min-width: 0;
  min-height: 1.75rem;
  align-items: center;
  gap: 0.5rem;
}
.run-metrics {
  display: flex;
  padding-block-end: 0.1rem;
  font-size: 0.72rem;
  line-height: 1.5;
  min-width: 0;
  flex-wrap: wrap;
  gap: 0.375rem 0.9rem;
}
.run-metric {
  min-width: 0;
  overflow-wrap: anywhere;
}
.run-metric-label {
  color: var(--muted-foreground);
}
.run-metric-value {
  font-family: var(--font-technical);
  font-variant-numeric: tabular-nums;
}
.stream-time {
  flex: none;
  margin-inline-start: auto;
  color: var(--muted-foreground);
  font-family: var(--font-technical);
  font-size: 0.72rem;
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
}
:global(.stream-chev) {
  flex: none;
  color: var(--muted-foreground);
  transition: transform 140ms cubic-bezier(0.2, 0, 0, 1);
}
:global(.stream-row[data-state='open'] .stream-chev) {
  transform: rotate(90deg);
}
.event-note {
  margin: 0.1rem 0.5rem 0.4rem;
  color: var(--muted-foreground);
  font-size: 0.75rem;
  line-height: 1.6;
  text-wrap: pretty;
  overflow-wrap: anywhere;
}
.row-detail {
  padding: 0.15rem 0.5rem 0.6rem;
}
.detail-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 14rem), 1fr));
  gap: 0.4rem 1rem;
  font-size: 0.75rem;
}
.detail-grid > div {
  display: flex;
  min-width: 0;
  align-items: baseline;
  gap: 0.5rem;
}
.detail-grid dt {
  flex: none;
  color: var(--muted-foreground);
}
.detail-grid dd {
  min-width: 0;
  overflow-wrap: anywhere;
}
.run-info.detail-grid {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  padding-top: 0.5rem;
}
.run-info > .identifier {
  flex: 1 1 14rem;
}
.run-info dd.font-technical {
  overflow-wrap: anywhere;
}
.detail-grid code {
  font-family: var(--font-technical);
}
.failure-facts {
  font-size: 0.8rem;
}
.attempt-list {
  display: flex;
  flex-direction: column;
  gap: 0.4rem;
  margin: 0;
  padding: 0;
  list-style: none;
}
.attempt {
  display: flex;
  min-width: 0;
  flex-direction: column;
  gap: 0.2rem;
  border: 1px solid var(--border);
  border-radius: calc(var(--radius) - 2px);
  padding: 0.5rem 0.6rem;
  font-size: 0.8rem;
}
.attempt[data-current] {
  border-color: var(--destructive);
  background: color-mix(in oklab, var(--destructive) 6%, var(--background));
}
:global(.stream-alert) {
  width: auto;
  margin: 0.25rem 0.5rem 0.5rem;
}
pre {
  max-height: 18rem;
  overflow: auto;
  margin-top: 0.4rem;
  border-radius: calc(var(--radius) - 2px);
  background: var(--muted);
  padding: 0.6rem;
  font-family: var(--font-technical);
  font-size: 0.68rem;
  line-height: 1.4;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
</style>
