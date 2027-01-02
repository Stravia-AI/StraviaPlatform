<script lang="ts">
import { type Snippet } from 'svelte'
import { SvelteSet } from 'svelte/reactivity'
import { page } from '$app/state'
import { SvelteFlowProvider } from '@xyflow/svelte'
import * as m from '#lib/paraglide/messages.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { observationOutputPreview } from '#lib/observation-conversation.js'
import type { ObservationViewportHandle } from '#lib/observation-session.svelte.js'
import { clearedObservationFilters, type ObservationFilters } from '#lib/observation-workspace.js'
import type { ObservationWorkspace, ObservationInspectorLayout } from '#lib/observation-workspace.svelte.js'
import type { InteractionSummary, ClientErrorSummary, UpstreamErrorSummary } from '#lib/types.js'
import InteractionCanvas from '#lib/components/interaction-canvas.svelte'
import ClientErrorTable from '#lib/components/client-error-table.svelte'
import UpstreamErrorTable from '#lib/components/upstream-error-table.svelte'
import ObservationErrorFooter from '#lib/components/observation-error-footer.svelte'
import PlatformErrorsPanel from '#lib/components/platform-errors-panel.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'

let {
  ws,
  inspectorLayout,
  storageReady,
  platformDomain,
  platformSubject,
  detail,
  oninspect,
  onfilters,
}: {
  ws: ObservationWorkspace
  inspectorLayout: ObservationInspectorLayout
  storageReady: boolean
  platformDomain: string
  platformSubject: string | null
  detail: Snippet
  oninspect: (item: InteractionSummary) => void
  onfilters: (filters: ObservationFilters) => void
} = $props()

let canvas = $state<ObservationViewportHandle['canvas']>()
let platformPanel = $state<ObservationViewportHandle['platformPanel']>()
/** Commands and counters for the workspace toolbar; the mounted panes own their DOM and scrolling. */
export const view: ObservationViewportHandle = {
  get canvas() {
    return canvas
  },
  get platformPanel() {
    return platformPanel
  },
}

const mountedTabs = new SvelteSet<string>()
$effect(() => {
  mountedTabs.add(ws.activeTab)
})
const selectedOutputPreview = $derived(
  ws.interactionDetail ? observationOutputPreview(ws.interactionDetail, ws.selectedLiveBlocks) : undefined,
)
// 画布常驻挂载：roots 短暂清空（如筛选重评）时只覆盖状态层，保留视口与布局 worker。
const canvasEmpty = $derived(ws.canvasRoots.length === 0)
</script>

{#if mountedTabs.has('interactions') || ws.activeTab === 'interactions'}
  {@const hidden = ws.activeTab !== 'interactions'}
  <div class="canvas-stage" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
    {#if ws.loadError && !canvasEmpty}
      <div class="canvas-refresh-error">
        <RequestFailure message={localizeBackendErrorMessage(ws.loadError)} retry={() => ws.reloadForest()} />
      </div>
    {/if}
    <div class="canvas-host" aria-hidden={canvasEmpty || undefined} inert={canvasEmpty || undefined}>
      <SvelteFlowProvider>
        <InteractionCanvas
          bind:this={canvas}
          roots={ws.canvasRoots}
          epoch={ws.canvasEpoch}
          revealed={ws.revealedInteractions}
          filtering={ws.canvasFiltering}
          chainNames={ws.chainNames}
          selectedId={ws.selectedInteraction?.id}
          {selectedOutputPreview}
          selectedOutputActive={ws.selectedLiveActive}
          liveContentEpoch={ws.liveContentEpoch + ws.liveTerminalEpoch}
          selectedPath={ws.selectedPath}
          loadingMore={ws.loadingMore}
          nextCursor={ws.nextCursor}
          latestId={ws.latestInteraction?.id}
          followPaused={ws.followPaused}
          newActivityAvailable={ws.hasNewActivity}
          fitProgress={ws.fitProgress}
          onclear={ws.closeInspector}
          onselect={oninspect}
          onloadmore={() => void ws.loadNextRootBatch()}
          onfitall={() => void ws.fitAll()}
          onactive={ws.focusActive}
          onmanualmove={() => ws.pauseFollow()}
          onfollow={() => ws.resumeFollow()} />
      </SvelteFlowProvider>
    </div>
    {#if canvasEmpty}
      <div class="stage-state stage-state-overlay">
        {#if ws.loading}
          <p>{m.observation_loading_chains()}</p>
        {:else if ws.loadError}
          <RequestFailure message={localizeBackendErrorMessage(ws.loadError)} retry={() => ws.reloadForest()} />
        {:else}
          <Empty.Root>
            <Empty.Header>
              <Empty.Title>
                {ws.activeFilterCount ? m.observation_no_matching_chains() : m.observation_no_chains()}
              </Empty.Title><Empty.Description>
                {ws.activeFilterCount ? m.observation_clear_filters_help() : m.observation_new_requests_appear()}
              </Empty.Description>
            </Empty.Header>{#if ws.activeFilterCount}<Empty.Content>
                <Button variant="outline" onclick={() => onfilters(clearedObservationFilters())}>
                  {m.observation_clear_filters()}
                </Button>
              </Empty.Content>{/if}
          </Empty.Root>
        {/if}
      </div>
    {/if}
    {#if !hidden}{@render detail()}{/if}
  </div>
{/if}
{#if mountedTabs.has('client-errors') || ws.activeTab === 'client-errors'}
  {@const hidden = ws.activeTab !== 'client-errors'}
  <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
    <div class="error-results">
      <h2 class="sr-only">{m.observation_client_errors()}</h2>
      {#if ws.clientErrorError}
        <RequestFailure
          message={localizeBackendErrorMessage(ws.clientErrorError)}
          retry={() => ws.loadClientErrors()}
          retrying={ws.clientErrorLoading} />
      {/if}
      {#if ws.clientErrorLoading && ws.clientErrors.length === 0}
        <div class="stage-state" role="status">{m.observation_loading_client_errors()}</div>
      {:else if ws.clientErrors.length === 0 && !ws.clientErrorError}<Empty.Root class="flex-1">
          <Empty.Header>
            <Empty.Title>{m.observation_no_client_errors()}</Empty.Title><Empty.Description>
              {m.observation_no_client_errors_description()}
            </Empty.Description>
          </Empty.Header>
        </Empty.Root>
      {:else if ws.clientErrors.length > 0}
        <ClientErrorTable
          items={ws.clientErrors}
          selected={ws.selectedClientError}
          loading={ws.clientErrorLoading}
          onselect={(clientError: ClientErrorSummary) => void ws.selectClientError(clientError)} />
      {/if}
      {#if !ws.clientErrorError}
        <ObservationErrorFooter
          items={ws.clientErrors}
          active={storageReady && !hidden}
          failed={ws.clientErrorAppendFailed}
          total={ws.clientErrorTotal}
          hasMore={ws.clientErrorCursor != null}
          loading={ws.clientErrorLoading}
          onloadmore={() => void ws.loadClientErrors(false)} />
      {/if}
    </div>
    {#if !hidden}{@render detail()}{/if}
  </div>
{/if}
{#if mountedTabs.has('upstream-errors') || ws.activeTab === 'upstream-errors'}
  {@const hidden = ws.activeTab !== 'upstream-errors'}
  <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
    <div class="error-results">
      <h2 class="sr-only">{m.observation_upstream_errors()}</h2>
      {#if ws.upstreamErrorError}
        <RequestFailure
          message={localizeBackendErrorMessage(ws.upstreamErrorError)}
          retry={() => ws.loadUpstreamErrors()}
          retrying={ws.upstreamErrorLoading} />
      {/if}
      {#if ws.upstreamErrorLoading && ws.upstreamErrors.length === 0}
        <div class="stage-state" role="status">{m.observation_loading_upstream_errors()}</div>
      {:else if ws.upstreamErrors.length === 0 && !ws.upstreamErrorError}<Empty.Root class="flex-1">
          <Empty.Header>
            <Empty.Title>{m.observation_no_upstream_errors()}</Empty.Title><Empty.Description>
              {m.observation_no_upstream_errors_description()}
            </Empty.Description>
          </Empty.Header>
        </Empty.Root>
      {:else if ws.upstreamErrors.length > 0}
        <UpstreamErrorTable
          items={ws.upstreamErrors}
          selected={ws.selectedUpstreamError}
          loading={ws.upstreamErrorLoading}
          onselect={(upstreamError: UpstreamErrorSummary) => void ws.selectUpstreamError(upstreamError)} />
      {/if}
      {#if !ws.upstreamErrorError}
        <ObservationErrorFooter
          items={ws.upstreamErrors}
          active={storageReady && !hidden}
          failed={ws.upstreamErrorAppendFailed}
          total={ws.upstreamErrorTotal}
          hasMore={ws.upstreamErrorCursor != null}
          loading={ws.upstreamErrorLoading}
          onloadmore={() => void ws.loadUpstreamErrors(false)} />
      {/if}
    </div>
    {#if !hidden}{@render detail()}{/if}
  </div>
{/if}

{#if mountedTabs.has('platform-errors') || ws.activeTab === 'platform-errors'}
  {@const hidden = ws.activeTab !== 'platform-errors'}
  <div class="error-list-view" {hidden} aria-hidden={hidden || undefined} inert={hidden || undefined}>
    <h2 class="sr-only">{m.observation_platform_errors()}</h2>
    <PlatformErrorsPanel
      bind:this={platformPanel}
      {inspectorLayout}
      initialOpId={page.url.searchParams.get('op')}
      domainFilter={platformDomain}
      subjectFilter={platformSubject}
      startAt={ws.windowStart}
      endAt={ws.windowEnd}
      live={ws.liveWindow}
      durationMs={ws.durationMs}
      active={storageReady && !hidden} />
  </div>
{/if}

<style>
.canvas-stage {
  position: relative;
  display: flex;
  flex: 1;
  min-height: 0;
  overflow: hidden;
}
.canvas-host {
  position: relative;
  flex: 1;
  min-width: 0;
  z-index: 0;
}
/* 空态保留画布尺寸和视口；XYFlow 节点自设 visibility，需整层隐藏。 */
.canvas-host[inert] {
  opacity: 0;
}
.canvas-refresh-error {
  position: absolute;
  z-index: 10;
  top: 0;
  right: 0;
  left: 0;
}
.stage-state {
  display: grid;
  height: 100%;
  place-items: center;
  gap: 0.75rem;
  padding: 2rem;
  text-align: center;
  color: var(--muted-foreground);
  /* Windows Chromium 会在非滚动容器上残留 scrollbar-button 残影；此处无滚动语义，显式关闭 */
  scrollbar-width: none;
}
/* 覆盖常驻画布；低于检查器（z-index: 5）与刷新错误条（z-index: 10） */
.stage-state-overlay {
  position: absolute;
  inset: 0;
  z-index: 2;
}
.error-list-view {
  display: flex;
  flex: 1;
  min-height: 0;
}
.error-results {
  min-width: 0;
  display: flex;
  flex: 1;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
}
/* 三类错误列表共用工作区外角；只处理结果表，不影响详情中的表格。 */
.error-list-view :global(.desktop-table [data-slot='data-table-viewport']) {
  --data-table-header-background: color-mix(in oklab, var(--muted) 45%, var(--background));
  border: 0;
  border-radius: 0;
}
.error-list-view :global(.desktop-table [data-slot='table-container']),
.error-list-view :global(.mobile-list) {
  border-radius: 0;
}
/* 只在吸顶表头合成一次底色，避免滚动时透出行文字或每个单元格重复叠色。 */
.error-list-view :global(.desktop-table [data-slot='table-header']) {
  background-color: color-mix(
    in oklab,
    var(--data-table-header-background) var(--observation-header-opacity, 100%),
    transparent
  );
  backdrop-filter: var(--observation-header-filter, none);
  box-shadow: 0 1px 0 var(--border);
}
.error-list-view :global(.desktop-table [data-slot='table-head']) {
  background-color: transparent;
}
.error-list-view :global(.desktop-table :is(th, td):first-child) {
  padding-inline-start: 0.75rem;
}
.error-list-view :global(.desktop-table :is(th, td):last-child) {
  padding-inline-end: 0.75rem;
}
.canvas-stage[hidden],
.error-list-view[hidden] {
  display: none;
}
.error-list-view :global(:is(li, tr):has(button[aria-current='true'][data-observation-key])) {
  background: var(--accent);
}
.error-results > .stage-state {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
}
</style>
