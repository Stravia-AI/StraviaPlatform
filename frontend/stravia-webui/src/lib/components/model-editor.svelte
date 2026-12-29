<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { onMount, untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import { formatList } from '#lib/format.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import { formatMoney, hasMoneyRecords } from '#lib/money.js'
import { routeBillingDraftFromModel } from '#lib/route-billing-form.js'
import { liveStatsWindow } from '#lib/stats-window.js'
import {
  routePurposes,
  type Provider,
  type ProviderModelSummary,
  type Route,
  type TargetBackendKind,
  type ThinkingLevel,
} from '#lib/types.js'
import { isTextPurpose } from '#lib/worker-text.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import EditorActions from '@dawnroof/ui/components/editor-actions'
import PageHeader from '@dawnroof/ui/components/page-header'
import ResourceConflictDialog from '#lib/components/ResourceConflictDialog.svelte'
import RoutePage from '@dawnroof/ui/components/route-page'
import StatusIndicator from '@dawnroof/ui/components/status-indicator'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import {
  createRouteTargetForms,
  extractTargetGroupConfig,
  groupModelAlternatives,
  providersForRoutePurpose,
  removeRouteTarget,
  targetProviderType,
  workerModelCompositeKey,
  type RouteTargetForm,
  type RouteTargetGroupScope,
  type TargetGroupConfig,
} from './route-targets-form.js'
import BatchAddSheet from './model-editor/batch-add-sheet.svelte'
import GroupConfigSheet from './model-editor/group-config-sheet.svelte'
import { createGroupSheets } from './model-editor/group-sheets.svelte.js'
import ModelBillingSection from './model-editor/model-billing-section.svelte'
import ModelContractSection from './model-editor/model-contract-section.svelte'
import { createModelPersistence } from './model-editor/model-persistence.svelte.js'
import ModelThinkingSection from './model-editor/model-thinking-section.svelte'
import TargetDetailSheet from './model-editor/target-detail-sheet.svelte'
import {
  draftTarget,
  matchesScope,
  modelCandidates,
  providerTypeLabel,
  selectedSummary,
  selectedWorkerModel,
  targetModelIdentity,
  targetProviderLabel,
  targetPurposeMismatch,
  targetThinkingContext,
  UNSPECIFIED_THINKING_LEVEL,
  unwritableThinkingLevels,
  workerModelCandidates,
  type ModelEditorFormState,
} from './model-editor/target-display.js'
import { createTargetEditor } from './model-editor/target-editor.svelte.js'
import TargetLaneBoard from './model-editor/target-lane-board.svelte'
import { createTargetLanes } from './model-editor/target-lanes.svelte.js'
import { createTargetLoader } from './model-editor/target-loader.js'
import { createTargetRuntime } from './model-editor/target-runtime.svelte.js'

interface Props {
  model?: Route
  providers: Provider[]
  initialProviderId?: string
  initialModelId?: string
  onSaved?: () => void
}

let { model, providers, initialProviderId = '', initialModelId = '', onSaved }: Props = $props()
const initialModel = untrack(() => model)
const queryClient = useQueryClient()

let form = $state<ModelEditorFormState>({
  modelId: initialModel?.model_id ?? '',
  purpose: initialModel ? initialModel.purpose : 'inference',
  displayName: initialModel?.display_name ?? '',
  balance: initialModel?.balance ?? 'traffic_equalization',
  enabled: initialModel?.is_enabled ?? true,
  defaultThinkingLevel: initialModel?.default_thinking_level ?? UNSPECIFIED_THINKING_LEVEL,
})

let billing = $state(untrack(() => routeBillingDraftFromModel(initialModel?.billing)))
let billingTouched = $state(false)
let billingErrors = $state<string[]>([])

const billingCurrencyQuery = createQuery(() => currencyQueryOptions())
const routeCosts = createQuery(() => ({
  queryKey: ['stats-models', 'route-cost-30d'],
  queryFn: () => admin.stats.models(liveStatsWindow(30 * 86_400_000), undefined, 'route'),
  enabled: Boolean(initialModel),
}))
// Stats track the immutable route UUID, not the editable client-facing model ID.
const usage = $derived(routeCosts.data?.find((item) => item.model_id === initialModel?.id && !item.deleted))
const customCurrency = $derived(billingCurrencyQuery.data ?? null)

const targets = $state<RouteTargetForm[]>(
  untrack(() => createRouteTargetForms(initialModel, initialProviderId, initialModelId)),
)

const workersEnabled = $derived(experimentalFeatures.isEnabled('workers'))
const hasExistingWorkerTargets = $derived(targets.some((target) => target.backendKind === 'worker'))
const workerOnly = $derived(isTextPurpose(form.purpose))
const workersQueryEnabled = $derived(workersEnabled || hasExistingWorkerTargets)
const selectablePurposes = $derived(
  workersQueryEnabled || isTextPurpose(initialModel?.purpose)
    ? routePurposes
    : routePurposes.filter((purpose) => !isTextPurpose(purpose)),
)
const workersQuery = createQuery(() => ({
  queryKey: ['workers'],
  queryFn: admin.workers.list,
  enabled: workersQueryEnabled,
}))
const workers = $derived(workersQueryEnabled ? (workersQuery.data ?? []) : [])

const availableProviders = $derived(providersForRoutePurpose(providers, form.purpose))
const providerById = $derived(new Map(providers.map((provider) => [provider.id, provider] as const)))

const canonicalModelsQuery = createQuery(() => ({
  queryKey: ['catalog', 'canonical-models'],
  queryFn: ({ signal }) => admin.catalog.canonicalModels(signal),
}))
const canonicalModels = $derived(canonicalModelsQuery.data?.models ?? [])

const providerDescriptorsQuery = createQuery(() => ({
  queryKey: ['provider-descriptors'],
  queryFn: admin.providers.descriptors,
  retry: false,
}))
const providerDescriptorNames = $derived(
  new Map(
    (providerDescriptorsQuery.data ?? []).map(
      (descriptor) => [descriptor.provider_id, descriptor.display_name] as const,
    ),
  ),
)

const savedRouteId = $derived(model?.model_id ?? '')
const purposeBlockers = $derived(targets.filter((target) => targetPurposeMismatch(target, form.purpose, initialModel)))
const bindingBlocker = $derived.by(() => {
  if (!form.purpose || form.purpose === model?.purpose) return undefined
  if (model?.web_search_bound && form.purpose !== 'web_search') return 'web_search' as const
  return undefined
})

const loader = createTargetLoader(
  () => form.purpose,
  (target, defaults) => persistence.acceptDefaults(target, defaults),
)

const targetEditor = createTargetEditor({
  targets,
  route: initialModel,
  loader,
  providers: () => providers,
  workers: () => workers,
  unwritableThinkingLevels: (target) => unwritableThinkingLevels(target, form.purpose, providers),
  acceptImmediateThinkingMap: (target, map, level) => persistence.acceptImmediateThinkingMap(target, map, level),
  writeThinkingMap: (write) => persistence.writeThinkingMap(write),
})
const targetEditorTarget = $derived(targetEditor.target)

// 页面级 DraftGuard 必须先于子抽屉 targetGuard 注册，以维持 exitOwner 优先命中内层确认框的优先级不变量。
const persistence = createModelPersistence({
  queryClient,
  initialModel,
  form: () => form,
  billing: () => billing,
  targets,
  loader,
  providers: () => providers,
  providerById: () => providerById,
  workers: () => workers,
  workerOnly: () => workerOnly,
  purposeBlockers: () => purposeBlockers,
  savedRouteId: () => savedRouteId,
  targetEditorTarget: () => targetEditorTarget,
  editTarget,
  onBillingTouch: () => (billingTouched = true),
  onBillingErrors: (errors) => (billingErrors = errors),
  onSaved: () => onSaved,
})

// Parent and child edits are independent. Only overrides (not asynchronous generated defaults) are edits.
let targetBaseline = $state.raw<RouteTargetForm>()
const targetGuard = new DraftGuard({
  dirty: () =>
    Boolean(
      targetEditorTarget &&
      targetBaseline &&
      JSON.stringify(draftTarget(targetEditorTarget, true)) !== JSON.stringify(draftTarget(targetBaseline, true)),
    ),
  busy: () => targetEditor.saving,
})

const lanes = createTargetLanes({
  targets,
  providers: () => providers,
  targetProviderLabel: (target) => targetProviderLabel(target, providerById, workers),
  editTarget,
  blockEnableForUnwritableThinking,
})

const runtime = createTargetRuntime(
  () => savedRouteId,
  () => providerById,
  (target) => targetPurposeMismatch(target, form.purpose, initialModel),
)

const sheets = createGroupSheets({
  targets,
  loader,
  providers: () => providers,
  availableProviders: () => availableProviders,
  providerById: () => providerById,
  workers: () => workers,
  providerDescriptorNames: () => providerDescriptorNames,
  targetLanes: () => lanes.targetLanes,
  savedRouteId: () => savedRouteId,
  writeThinkingMap: persistence.writeThinkingMap,
  applyServerGroupThinkingResponse: persistence.applyServerGroupThinkingResponse,
})

const knownInventories = $derived(
  new Map(
    targets
      .filter(
        (target) =>
          target.backendKind === 'provider' && target.providerId && !target.loading && target.inventory.length > 0,
      )
      .toReversed()
      .map((target) => [target.providerId, target.inventory] as const),
  ),
)

const knownWorkerInventories = $derived(
  new Map(
    targets
      .filter(
        (target) =>
          target.backendKind === 'worker' && target.workerId && !target.loading && target.workerInventory.length > 0,
      )
      .map((target) => [target.workerId, target.workerInventory] as const),
  ),
)

const existingWorkerDestinations = $derived(
  new Set(
    targets
      .filter((target) => target.backendKind === 'worker' && target.workerId && target.engineId && target.model.trim())
      .map((target) => `${target.workerId}\u0000${workerModelCompositeKey(target.engineId, target.model.trim())}`),
  ),
)

// Derived state for TargetDetailSheet's group context
const targetEditorGroupPeers = $derived.by(() => {
  const edited = targetEditorTarget
  if (!edited || !edited.model.trim() || !edited.providerId.trim()) {
    return { count: 0, sharedPeerConfig: undefined as TargetGroupConfig | undefined }
  }
  const normalized = edited.model.trim()
  const editedType = targetProviderType(edited, providers)
  const scope: RouteTargetGroupScope = edited.enabled
    ? { enabled: true, priority: edited.priority }
    : { enabled: false }
  const peers = targets.filter(
    (candidate) =>
      candidate.key !== edited.key &&
      matchesScope(candidate, scope) &&
      candidate.model.trim() === normalized &&
      targetProviderType(candidate, providers) === editedType,
  )
  const sharedPeer = peers.find((candidate) => candidate.configMode === 'shared')
  return { count: peers.length + 1, sharedPeerConfig: sharedPeer ? extractTargetGroupConfig(sharedPeer) : undefined }
})

const targetEditorProviderTypeLabel = $derived(
  targetEditorTarget?.providerId
    ? providerTypeLabel(
        targetProviderType(targetEditorTarget, providers),
        providerById,
        workers,
        providerDescriptorNames,
      )
    : '',
)

onMount(() => {
  for (const target of targets) void loader.load(target)
  return () => {
    for (const target of targets) loader.cancel(target)
    if (targetEditorTarget) loader.cancel(targetEditorTarget)
  }
})

function addTarget(initialKind?: TargetBackendKind): void {
  const kind: TargetBackendKind = workerOnly
    ? 'worker'
    : (initialKind ?? (workersEnabled && providers.length === 0 && workers.length > 0 ? 'worker' : 'provider'))
  targetEditor.open(undefined, kind)
  targetBaseline = { ...targetEditorTarget!, thinkingLevelMap: [] }
}

function editTarget(target: RouteTargetForm) {
  sheets.closeAll()
  targetBaseline = target
  targetEditor.open(target)
}

function handleRemoveTarget(target: RouteTargetForm): void {
  const index = targets.indexOf(target)
  if (removeRouteTarget(targets, index)) loader.cancel(target)
  else toast.error(m.model_editor_last_enabled_target_required())
}

function targetIndex(target: RouteTargetForm): number {
  return targets.findIndex((candidate) => candidate.key === target.key)
}

async function blockEnableForUnwritableThinking(target: RouteTargetForm): Promise<boolean> {
  if (target.backendKind !== 'provider' || form.purpose !== 'inference') return false
  if (target.thinkingLevelMap.length === 0 && target.providerId && target.model.trim()) {
    if (!(await loader.load(target, 'details'))) {
      if (target.loadError) toast.error(target.loadError)
      return true
    }
  }
  const levels: ThinkingLevel[] = unwritableThinkingLevels(target, form.purpose, providers)
  if (levels.length === 0) return false
  toast.error(m.model_editor_thinking_enable_blocked({ levels: formatList(levels) }))
  editTarget(target)
  return true
}
</script>

<RoutePage variant="settings" class="@min-[64rem]/shell-content:[--route-column-width:76rem]">
  <PageHeader title={initialModel ? initialModel.display_name?.trim() || initialModel.model_id : m.common_add_model()}>
    {#snippet meta()}
      {#if initialModel}
        <StatusIndicator
          compact
          label={initialModel.is_enabled ? m.common_enabled_status() : m.common_disabled_status()}
          tone={initialModel.is_enabled ? 'healthy' : 'neutral'} />
        <span class="text-xs text-muted-foreground tabular-nums">
          {m.providers_cost_column()}: {routeCosts.isError
            ? m.providers_cost_not_loaded()
            : usage && hasMoneyRecords(usage.cost)
              ? formatMoney(usage.cost, usage.currency)
              : '—'}
        </span>
      {/if}
    {/snippet}
    {#snippet actions()}
      {#if initialModel}
        <Button
          type="button"
          variant="outline"
          class="text-destructive hover:text-destructive"
          disabled={persistence.writeLocked || persistence.deleting || persistence.saving}
          onclick={() => (persistence.deleteConfirmOpen = true)}>
          <Trash2Icon data-icon="inline-start" />{m.models_delete_model()}
        </Button>
      {/if}
    {/snippet}
  </PageHeader>

  <form
    inert={persistence.saving || persistence.deleting}
    aria-busy={persistence.saving || persistence.deleting}
    class="flex min-w-0 flex-1 flex-col gap-5 @2xl/route-page:gap-7"
    onsubmit={(event) => {
      event.preventDefault()
      void persistence.saveModel()
    }}>
    <div
      class="grid min-w-0 grid-cols-1 items-start gap-5 @min-[64rem]/route-page:grid-cols-[minmax(0,5fr)_minmax(0,3fr)] @min-[64rem]/route-page:gap-8">
      <ModelContractSection
        bind:form
        {initialModel}
        {canonicalModels}
        {selectablePurposes}
        {workerOnly}
        {bindingBlocker}
        saving={persistence.saving}
        saveError={persistence.saveError} />

      <ModelBillingSection
        bind:billing
        bind:billingTouched
        bind:billingErrors
        purpose={form.purpose}
        {customCurrency}
        saving={persistence.saving} />
    </div>

    <section class="route-section @container/targets border-t pt-5" aria-labelledby="route-targets-title">
      <TargetLaneBoard
        {targets}
        {lanes}
        {runtime}
        purpose={form.purpose}
        {providers}
        {availableProviders}
        {providerById}
        {workers}
        {providerDescriptorNames}
        {workersEnabled}
        {savedRouteId}
        onAddTarget={() => addTarget()}
        onEditTarget={editTarget}
        onRemoveTarget={handleRemoveTarget}
        onOpenGroupConfig={sheets.openGroupConfig}
        onOpenBatchAdd={sheets.openBatchAdd}
        onOpenWorkerBatchAddForLane={sheets.openWorkerBatchAddForLane} />

      <TargetDetailSheet
        open={Boolean(targetEditorTarget)}
        target={targetEditorTarget}
        index={targetEditorTarget && !targetEditor.isNew ? targetIndex(targetEditorTarget) : targets.length}
        isNew={targetEditor.isNew}
        saving={targetEditor.saving}
        wasInitiallyEnabled={targetEditor.initiallyEnabled}
        purpose={form.purpose}
        providers={availableProviders}
        allProviders={providers}
        {workers}
        allowWorkers={workersEnabled || workerOnly}
        workersLoading={workersQueryEnabled && workersQuery.isPending}
        workersError={workersQueryEnabled && workersQuery.isError
          ? localizeBackendErrorMessage(workersQuery.error)
          : ''}
        otherEnabledTargetCount={targets.filter(
          (candidate) => candidate.enabled && candidate.key !== targetEditorTarget?.key,
        ).length}
        groupMemberCount={targetEditorGroupPeers.count}
        sharedPeerConfig={targetEditorGroupPeers.sharedPeerConfig}
        providerTypeLabel={targetEditorProviderTypeLabel}
        providerLabel={(candidate: RouteTargetForm) => targetProviderLabel(candidate, providerById, workers)}
        modelDisplayName={(candidate: RouteTargetForm) =>
          targetModelIdentity(candidate, candidate.backendKind === 'provider' ? selectedSummary(candidate) : undefined)
            .label}
        {selectedSummary}
        modelCandidates={(candidate: RouteTargetForm) => modelCandidates(candidate, form.purpose)}
        {selectedWorkerModel}
        workerModelCandidates={(candidate: RouteTargetForm) => workerModelCandidates(candidate, form.purpose)}
        thinkingContextFor={(candidate: RouteTargetForm, summary?: ProviderModelSummary) =>
          targetThinkingContext(candidate, providers, summary)}
        onClose={(save: boolean) => {
          if (save) targetEditor.close(true)
          else targetGuard.request(() => targetEditor.close(false))
        }}
        onDelete={() => targetGuard.request(targetEditor.remove)}
        onRetryWorkers={() => void workersQuery.refetch()}
        onRetryLoad={(target: RouteTargetForm) =>
          void loader.load(target, target.inventory.length ? 'details' : 'inventory')}
        onChangeBackendKind={targetEditor.changeBackendKind}
        onChangeProvider={targetEditor.changeProvider}
        onSelectModel={targetEditor.selectModel}
        onChangeWorker={targetEditor.changeWorker}
        onSelectWorkerModel={targetEditor.selectWorkerModel}
        onUseInventory={targetEditor.clearModel}
        onEditCustomModel={targetEditor.editCustomModel}
        onResetThinkingRow={targetEditor.updateThinkingMap}
        onRegenerateThinkingMap={targetEditor.updateThinkingMap}
        onOpenGroupConfig={() =>
          targetGuard.request(() => {
            const current = targetEditorTarget
            if (!current) return
            const scope: RouteTargetGroupScope = current.enabled
              ? { enabled: true, priority: current.priority }
              : { enabled: false }
            const modelId = current.model
            const providerType = targetProviderType(current, providers)
            targetEditor.close(false)
            sheets.openGroupConfig(scope, modelId, providerType)
          })} />

      <GroupConfigSheet
        open={sheets.groupSheet.open && Boolean(sheets.activeGroupData)}
        sessionId={sheets.groupSheet.sessionId}
        model={sheets.groupSheet.model}
        modelDisplayName={sheets.activeGroupModelName}
        providerTypeLabel={sheets.activeGroupProviderTypeLabel}
        scope={sheets.groupSheet.scope}
        layerNumber={sheets.activeGroupLayerNumber}
        purpose={form.purpose}
        members={sheets.activeGroupMembers}
        initialConfig={sheets.activeGroupData?.sharedConfig ?? {
          firstTokenTimeoutSeconds: 120,
          targetRetryBudget: 5,
          targetCooldownSeconds: 120,
          thinkingLevelMap: [],
        }}
        specification={sheets.activeGroupSummary?.specification}
        {savedRouteId}
        providerLabel={(candidate: RouteTargetForm) => targetProviderLabel(candidate, providerById, workers)}
        isProviderDisabled={(member: RouteTargetForm) => runtime.targetProviderReason(member) === 'provider_disabled'}
        modelAlternatives={(members: RouteTargetForm[]) => groupModelAlternatives(targets, members, form.purpose)}
        onPrepareModel={sheets.prepareGroupModel}
        onRetryInventory={(member: RouteTargetForm) => void loader.load(member)}
        thinkingContextFor={(candidate: RouteTargetForm, modelId: string) =>
          targetThinkingContext(candidate, providers, selectedSummary(candidate, modelId))}
        onClose={sheets.closeGroupConfig}
        onApply={sheets.handleApplyGroupConfig}
        onInspectMember={(member: RouteTargetForm) => editTarget(member)}
        onRegenerateGroup={sheets.handleRegenerateGroupThinking}
        onResetGroupRow={sheets.handleResetGroupThinkingRow} />

      <BatchAddSheet
        open={sheets.batchAddSheet.open}
        sessionId={sheets.batchAddSheet.sessionId}
        initialSource={sheets.batchAddSheet.initialSource}
        model={sheets.batchAddSheet.model}
        modelDisplayName={sheets.batchAddModelName}
        providerType={sheets.batchAddSheet.providerType}
        providerTypeLabel={sheets.batchAddProviderTypeLabel}
        scope={sheets.batchAddSheet.scope}
        layerNumber={sheets.batchAddLayerNumber}
        purpose={form.purpose}
        providers={sheets.batchAddProviders}
        {workers}
        allowWorkers={workersEnabled || workerOnly}
        existingProviderIds={sheets.batchAddExistingProviders}
        existingInRouteIds={sheets.batchAddRouteProviders}
        {existingWorkerDestinations}
        {knownInventories}
        {knownWorkerInventories}
        onClose={sheets.closeBatchAdd}
        onSubmit={sheets.handleBatchAddSubmit}
        onSubmitWorkers={sheets.handleBatchAddWorkers} />
    </section>

    {#if form.purpose === 'inference'}
      <ModelThinkingSection bind:defaultThinkingLevel={form.defaultThinkingLevel} {targets} {providerById} {workers} />
    {/if}

    <EditorActions data-slot="model-editor-footer">
      <Button href="/admin/models" variant="outline">{m.common_cancel()}</Button>
      <Button type="submit" disabled={persistence.writeLocked || persistence.saving}>
        {#if persistence.saving}<Spinner data-icon="inline-start" />{/if}{m.common_save_model()}
      </Button>
    </EditorActions>
  </form>
</RoutePage>

{#if initialModel}
  <AlertDialog.Root bind:open={persistence.deleteConfirmOpen} pending={persistence.deleting}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>
          {m.models_delete_named_model({ name: effectiveModelDisplayName(initialModel) })}
        </AlertDialog.Title>
        <AlertDialog.Description>
          {m.models_removed_service_destinations({ count: initialModel.targets.length })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action variant="destructive" onclick={() => void persistence.deleteCurrentModel()}>
          {m.models_delete_model_label()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}

<ResourceConflictDialog
  bind:open={persistence.conflictOpen}
  title={persistence.conflictTitle}
  blockers={persistence.conflictBlockers}
  retrying={persistence.conflictRetrying}
  onRetry={persistence.retryConflictAction} />

<DraftDiscardDialog
  guard={persistence.guard}
  title={m.model_editor_discard_unsaved_changes()}
  description={m.model_editor_unsaved_changes_warning()} />
<DraftDiscardDialog guard={targetGuard} />
