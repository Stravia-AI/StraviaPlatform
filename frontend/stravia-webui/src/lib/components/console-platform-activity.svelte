<script lang="ts">
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import CircleCheckIcon from '@lucide/svelte/icons/circle-check'
import CircleXIcon from '@lucide/svelte/icons/circle-x'
import GlobeIcon from '@lucide/svelte/icons/globe'
import SparklesIcon from '@lucide/svelte/icons/sparkles'
import WrenchIcon from '@lucide/svelte/icons/wrench'
import TechnicalDetails from '#lib/components/technical-details.svelte'
import { localizePlatformActivityError } from '#lib/backend-error.js'
import * as m from '#lib/paraglide/messages.js'
import type { ConsolePlatformActivityBlock, ConsolePlatformActivityStep } from '#lib/console-chat-types.js'
import { cn } from '#lib/utils.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Marker from '#lib/components/ui/marker/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let { block }: { block: ConsolePlatformActivityBlock } = $props()

const contentId = $props.id()
let open = $state(false)

const isRunning = $derived(block.live || block.status === 'running')
const statusLabel = $derived(
  isRunning
    ? m.console_platform_activity_running()
    : block.status === 'failed'
      ? m.console_platform_activity_failed()
      : m.console_platform_activity_completed(),
)

const fetchUrl = $derived(block.result?.kind === 'web_fetch' ? externalUrl(block.result.url) : null)
const title = $derived.by(() => {
  switch (block.activityKind) {
    case 'web_search': {
      const query = block.result?.kind === 'web_search' ? block.result.query : undefined
      return query ? m.console_platform_activity_search_query({ query }) : m.console_platform_activity_search()
    }
    case 'web_fetch': {
      const target = fetchUrl ? fetchUrl.host + fetchUrl.pathname.replace(/\/$/, '') : ''
      return target ? m.console_platform_activity_fetch_target({ target }) : m.console_platform_activity_fetch()
    }
    case 'media_generation':
      return m.console_platform_activity_generate()
    case 'generic':
      return block.toolName === 'StraviaRead' ? m.console_platform_activity_read() : m.console_platform_activity_tool()
  }
})

const elapsedLabel = $derived.by(() => {
  if (block.elapsedMs === undefined) return ''
  return block.elapsedMs < 1000
    ? m.console_platform_activity_elapsed_ms({ value: block.elapsedMs })
    : m.console_platform_activity_elapsed_seconds({ value: (block.elapsedMs / 1000).toFixed(1) })
})

const hasDetails = $derived(block.steps.length > 0 || block.result !== undefined)

function externalUrl(url: string): URL | null {
  try {
    const parsed = new URL(url)
    return parsed.protocol === 'https:' || parsed.protocol === 'http:' ? parsed : null
  } catch {
    return null
  }
}

function stepLabel({ phase, message }: ConsolePlatformActivityStep): string {
  const label = (() => {
    switch (phase) {
      case 'started':
        return m.console_platform_activity_started()
      case 'searching':
        return m.console_platform_activity_searching()
      case 'synthesizing':
        return m.console_platform_activity_synthesizing()
      case 'completed':
        return m.console_platform_activity_completed()
      case 'failed':
        return m.console_platform_activity_failed()
      default:
        return m.console_platform_activity_running()
    }
  })()
  return message ? m.console_platform_activity_step_message({ label, message }) : label
}
</script>

{#snippet activityError(kind: 'web_search' | 'web_fetch', code: string)}
  {@const summary = localizePlatformActivityError(kind, code)}
  <p class="text-xs text-destructive">{summary}</p>
  <TechnicalDetails {summary} detail={code} />
{/snippet}

{#snippet activityHeader()}
  <Marker.Icon title={statusLabel}>
    {#if isRunning}<Spinner />
    {:else if block.status === 'failed'}<CircleXIcon class="text-destructive" />
    {:else if block.activityKind === 'web_search' || block.activityKind === 'web_fetch'}<GlobeIcon />
    {:else if block.activityKind === 'media_generation'}<SparklesIcon />
    {:else if block.status === 'completed'}<CircleCheckIcon class="text-muted-foreground" />
    {:else}<WrenchIcon />{/if}
  </Marker.Icon>
  <Marker.Content class="flex flex-1 flex-wrap items-baseline gap-x-2 gap-y-0.5 [overflow-wrap:anywhere]">
    <span class="font-medium text-foreground">{title}</span>
    {#if block.activityKind === 'generic' && block.toolName !== 'StraviaRead'}
      <span class="font-technical text-xs text-muted-foreground">{block.toolName}</span>
    {/if}
    {#if isRunning || block.status === 'failed'}
      <span class={block.status === 'failed' ? 'text-xs text-destructive' : 'text-xs text-muted-foreground'}>
        {statusLabel}
      </span>
    {/if}
    {#if elapsedLabel}
      <span class="font-technical text-xs text-muted-foreground">{elapsedLabel}</span>
    {/if}
  </Marker.Content>
{/snippet}

<div
  class="activity"
  data-activity-id={block.id}
  data-activity-kind="platform-activity"
  data-activity-status={block.status}
  aria-busy={isRunning}>
  {#if hasDetails}
    <Collapsible.Root bind:open class="min-w-0 w-full">
      <div role={isRunning ? 'status' : undefined}>
        <Marker.Root>
          {#snippet child({ props }: { props: Record<string, unknown> })}
            <Collapsible.Trigger
              {...props}
              aria-controls={contentId}
              aria-label={m.console_platform_activity_accessible_label({ title, status: statusLabel })}
              class={cn(props.class as string, 'platform-activity-trigger')}>
              {@render activityHeader()}
              <ChevronRightIcon aria-hidden="true" class={open ? 'shrink-0 rotate-90' : 'shrink-0'} />
            </Collapsible.Trigger>
          {/snippet}
        </Marker.Root>
      </div>
      <Collapsible.Content id={contentId} class="min-w-0">
        {#if open}
          <div class="platform-activity-detail">
            {#if block.steps.length > 0}
              <div class="platform-activity-section">
                <h4>{m.console_platform_activity_steps()}</h4>
                <ul class="platform-activity-steps">
                  {#each block.steps as step, idx (`${step.phase}:${idx}`)}
                    <li>{stepLabel(step)}</li>
                  {/each}
                </ul>
              </div>
            {/if}
            {#if block.result?.kind === 'web_search'}
              {#if block.result.sources.length > 0}
                <div class="platform-activity-section">
                  <h4>{m.console_platform_activity_sources({ count: block.result.sources.length })}</h4>
                  <ul class="platform-activity-sources">
                    {#each block.result.sources as source (source.url)}
                      {@const href = externalUrl(source.url)?.href}
                      <li>
                        {#if href}
                          <a
                            {href}
                            target="_blank"
                            rel="external noopener noreferrer"
                            referrerpolicy="no-referrer"
                            class="underline-offset-4 hover:underline">
                            {source.title || source.url}
                          </a>
                        {:else}
                          <span>{source.title || source.url}</span>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                </div>
              {:else if block.result.error_code}
                {@render activityError(block.result.kind, block.result.error_code)}
              {:else}
                <p class="text-xs text-muted-foreground">{m.console_platform_activity_no_sources()}</p>
              {/if}
            {:else if block.result?.kind === 'web_fetch'}
              <div class="platform-activity-section">
                {#if fetchUrl}
                  <a
                    href={fetchUrl.href}
                    target="_blank"
                    rel="external noopener noreferrer"
                    referrerpolicy="no-referrer"
                    class="text-xs underline-offset-4 hover:underline">
                    {block.result.title || block.result.url}
                  </a>
                {:else}
                  <span class="text-xs">{block.result.title || block.result.url}</span>
                {/if}
                {#if block.result.summary}
                  <p class="text-xs text-muted-foreground">{block.result.summary}</p>
                {:else if block.result.error_code}
                  {@render activityError(block.result.kind, block.result.error_code)}
                {/if}
              </div>
            {:else if block.result?.kind === 'summary'}
              <p class="text-xs text-muted-foreground">{block.result.summary}</p>
            {/if}
          </div>
        {/if}
      </Collapsible.Content>
    </Collapsible.Root>
  {:else}
    <div role={isRunning ? 'status' : undefined}>
      <Marker.Root>
        {@render activityHeader()}
      </Marker.Root>
    </div>
  {/if}
</div>

<style>
.activity {
  display: flex;
  min-width: 0;
  flex-direction: column;
}

.platform-activity-detail {
  margin-left: 0.75rem;
  border-left: 1px solid var(--border);
  padding: 0.375rem 0 0.375rem 0.75rem;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
}

.platform-activity-section {
  display: flex;
  flex-direction: column;
  gap: 0.25rem;
}

.platform-activity-section h4 {
  font-size: 0.75rem;
  font-weight: 500;
  color: var(--muted-foreground);
}

.platform-activity-steps,
.platform-activity-sources {
  margin: 0;
  padding-left: 1rem;
  display: flex;
  flex-direction: column;
  gap: 0.2rem;
  font-size: 0.75rem;
  color: var(--muted-foreground);
}
</style>
