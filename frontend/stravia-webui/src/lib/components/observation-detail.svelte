<script lang="ts">
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { CredentialHitHighlight } from '#lib/credential-hit-highlights.js'
import type { ObservationWorkspace, ObservationInspectorLayout } from '#lib/observation-workspace.svelte.js'
import ObservationInspector from '#lib/components/observation-inspector.svelte'

let {
  ws,
  inspectorLayout,
  workerNames,
  credentialHits,
  clearHighlight,
  openErrorInteraction,
  downloadBundle,
}: {
  ws: ObservationWorkspace
  inspectorLayout: ObservationInspectorLayout
  workerNames: ReadonlyMap<string, string>
  credentialHits?: CredentialHitHighlight
  clearHighlight: () => void
  openErrorInteraction: (kind: 'client' | 'upstream') => Promise<void>
  downloadBundle: () => Promise<void>
} = $props()
</script>

{#if ws.selectedInteraction}
  <ObservationInspector
    {...inspectorLayout}
    canvas
    selection={`interaction:${ws.selectedInteraction.id}`}
    interaction={ws.interactionDetail}
    liveBlocks={ws.selectedLiveBlocks}
    liveActive={ws.selectedLiveActive}
    liveContentEpoch={ws.liveContentEpoch + ws.liveTerminalEpoch}
    error={ws.detailError ? localizeBackendErrorMessage(ws.detailError) : undefined}
    onretry={() => void ws.refreshSelectedDetail()}
    liveGap={ws.liveGaps.includes(ws.selectedInteraction.id)}
    liveCapacity={ws.liveCapacityGaps.includes(ws.selectedInteraction.id)}
    olderLoading={ws.olderLoading}
    onolder={ws.loadOlderEvents}
    {credentialHits}
    loading={ws.detailLoading}
    onclose={() => {
      clearHighlight()
      ws.closeInspector()
    }}
    onbundle={() => void downloadBundle()}
    {workerNames}
    onlatest={ws.selectedMigrated && ws.migratedRoots.has(ws.selectedMigrated)
      ? () => void ws.refreshAnchor(ws.selectedInteraction?.id)
      : undefined} />
{:else if ws.selectedClientError}<ObservationInspector
    {...inspectorLayout}
    selection={`client:${ws.selectedClientError.kind}:${ws.selectedClientError.id}`}
    clientError={ws.clientErrorDetail}
    error={ws.clientErrorDetailError ? localizeBackendErrorMessage(ws.clientErrorDetailError) : undefined}
    onretry={() => void ws.refreshSelectedDetail()}
    oninteraction={ws.clientErrorDetail?.request.interaction_id ? () => void openErrorInteraction('client') : undefined}
    loading={ws.clientErrorDetailLoading}
    onclose={ws.closeInspector}
    onbundle={() => void downloadBundle()}
    {workerNames} />
{:else if ws.selectedUpstreamError}<ObservationInspector
    {...inspectorLayout}
    selection={`upstream:${ws.selectedUpstreamError.id}`}
    upstreamError={ws.upstreamErrorDetail}
    error={ws.upstreamErrorDetailError ? localizeBackendErrorMessage(ws.upstreamErrorDetailError) : undefined}
    onretry={() => void ws.refreshSelectedDetail()}
    oninteraction={ws.upstreamErrorDetail?.error.interaction_id
      ? () => void openErrorInteraction('upstream')
      : undefined}
    loading={ws.upstreamErrorDetailLoading}
    onclose={ws.closeInspector}
    onbundle={() => void downloadBundle()}
    {workerNames} />{/if}
