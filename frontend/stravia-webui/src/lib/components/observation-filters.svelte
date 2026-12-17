<script lang="ts">
import { createQuery } from '@tanstack/svelte-query'
import { page } from '$app/state'
import * as m from '#lib/paraglide/messages.js'
import { admin } from '#lib/admin-client.js'
import { keyLabeler } from '#lib/key-label.js'
import { logicalModelOption } from '#lib/logical-model.js'
import {
  clientErrorTypeLabel,
  observationStatusLabel,
  PLATFORM_ERROR_DOMAINS,
  platformErrorDomainLabel,
  upstreamErrorOutcomeLabel,
} from '#lib/observation-labels.js'
import { shouldShowWorkerFilter } from '#lib/observation-worker.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import {
  clearedObservationFilters,
  OBSERVATION_MIN_RUN_STOPS,
  type ObservationFilters,
} from '#lib/observation-workspace.js'
import type { ObservationWorkspace } from '#lib/observation-workspace.svelte.js'
import type { ClientErrorType, UpstreamErrorOutcome, WorkerSummaryView } from '#lib/types.js'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Sheet from '#lib/components/ui/sheet/index.js'
import { Slider } from '#lib/components/ui/slider/index.js'

let {
  ws,
  projectId,
  workers,
  workersEnabled,
  filterTrigger,
  portalTarget,
  platformDomain = $bindable(),
  platformSubject = $bindable(),
  open = $bindable(),
  onfilters,
}: {
  ws: ObservationWorkspace
  projectId?: string
  workers: WorkerSummaryView[]
  workersEnabled: boolean
  filterTrigger: HTMLElement | null
  portalTarget?: HTMLElement
  platformDomain: string
  platformSubject: string | null
  open: boolean
  onfilters: (filters: ObservationFilters) => void
} = $props()

const providersQuery = createQuery(() => ({ queryKey: ['providers'], queryFn: admin.providers.list }))
const modelsQuery = createQuery(() => ({
  queryKey: projectId ? ['project-models', projectId] : ['models'],
  queryFn: async () => (projectId ? admin.projects.models(projectId) : admin.models.list()),
}))
const keysQuery = createQuery(() => ({
  queryKey: projectId ? ['api-keys', { projectId }] : ['api-keys'],
  queryFn: projectId ? () => admin.apiKeys.listByProject(projectId) : admin.apiKeys.list,
}))
const projectsQuery = createQuery(() => ({ queryKey: ['projects'], queryFn: admin.projects.list, enabled: !projectId }))

const keyLabel = $derived(
  keyLabeler(
    keysQuery.data ?? [],
    (key) => key.name,
    (key) => key.id,
  ),
)
let filterTitle = $state<HTMLElement | null>(null)
const platformActive = $derived(ws.activeTab === 'platform-errors')
let draft = $state(clearedObservationFilters())
let draftDomain = $state('all')
let draftSubject = $state<string | null>(null)
const selectedKey = $derived(keysQuery.data?.find((item) => item.id === draft.apiKeyFilter))
const minRuns = $derived(OBSERVATION_MIN_RUN_STOPS[draft.minRunStop])
const showWorkerFilter = $derived(
  workersEnabled &&
    shouldShowWorkerFilter(workers.length, draft.workerFilter, page.url.searchParams.get('worker')?.trim()),
)

/** Snapshot the applied values each time; dismissal must not affect subsequent live requests. */
export function show(): void {
  if (platformActive) {
    draftDomain = platformDomain
    draftSubject = platformSubject
  } else draft = ws.captureFilters()
  open = true
}

function clearFilters(): void {
  if (platformActive) {
    draftDomain = 'all'
    draftSubject = null
  } else draft = clearedObservationFilters()
}

function applyFilters(): void {
  open = false
  if (platformActive) {
    platformDomain = draftDomain
    platformSubject = draftSubject
    return
  }
  onfilters(draft)
}
</script>

<Sheet.Root bind:open>
  <Sheet.Content
    portalProps={{ to: portalTarget }}
    side="right"
    width="24rem"
    class="gap-4"
    closeLabel={m.observation_close_filters()}
    aria-describedby={undefined}
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      filterTitle?.focus({ preventScroll: true })
    }}
    onCloseAutoFocus={(event: Event) => {
      event.preventDefault()
      filterTrigger?.focus({ preventScroll: true })
    }}>
    <Sheet.Header>
      <div class="flex items-center gap-1.5">
        <Sheet.Title bind:ref={filterTitle} tabindex={-1}>{m.observation_filters()}</Sheet.Title>
        {#if !platformActive}<Field.Help hint={m.observation_filters_description()} />{/if}
      </div>
    </Sheet.Header>
    <div class="route-overlay-body">
      {#if !platformActive}
        <Field.FieldGroup>
          <Field.Field>
            <Field.FieldLabel for="observation-provider">{m.common_model_service()}</Field.FieldLabel><SearchCombobox
              id="observation-provider"
              value={draft.providerFilter === 'all' ? '' : draft.providerFilter}
              options={(providersQuery.data ?? []).map((provider) => ({ value: provider.id, label: provider.name }))}
              placeholder={m.logs_all_model_services()}
              emptyText={m.common_no_matching_providers()}
              clearLabel={m.common_table_clear_filter()}
              onValueChange={(value: string) => (draft.providerFilter = value || 'all')} />
          </Field.Field>
          {#if showWorkerFilter}
            <Field.Field data-worker-filter-field="">
              <Field.FieldLabel for="observation-worker">
                {m.observation_worker_filter()}
              </Field.FieldLabel><SearchCombobox
                id="observation-worker"
                value={draft.workerFilter === 'all' ? '' : draft.workerFilter}
                options={workers.map(idNameOption)}
                placeholder={m.logs_all_workers()}
                emptyText={m.observation_no_matching_workers()}
                clearLabel={m.common_table_clear_filter()}
                onValueChange={(value: string) => (draft.workerFilter = value || 'all')} />
            </Field.Field>
          {/if}
          <Field.Field>
            <Field.FieldLabel for="observation-model">{m.common_model()}</Field.FieldLabel><SearchCombobox
              id="observation-model"
              value={draft.modelFilter === 'all' ? '' : draft.modelFilter}
              options={(modelsQuery.data ?? []).map(logicalModelOption)}
              placeholder={m.common_all_models()}
              emptyText={m.common_no_matching_models()}
              clearLabel={m.common_table_clear_filter()}
              onValueChange={(value: string) => (draft.modelFilter = value || 'all')} />
          </Field.Field>
          <Field.Field>
            <Field.FieldLabel for="observation-key">{m.common_api_key()}</Field.FieldLabel><Select.Root
              type="single"
              bind:value={draft.apiKeyFilter}>
              <Select.Trigger id="observation-key" class="w-full">
                {selectedKey ? keyLabel(selectedKey) : m.observation_all()}
              </Select.Trigger><Select.Content portalProps={{ to: portalTarget }}>
                <Select.Group>
                  <Select.Item value="all">
                    {m.observation_all()}
                  </Select.Item>{#each keysQuery.data ?? [] as key (key.id)}<Select.Item
                      value={key.id}
                      label={keyLabel(key)}>
                      {keyLabel(key)}
                    </Select.Item>{/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
          {#if !projectId}<Field.Field>
              <Field.FieldLabel for="observation-project">{m.common_project()}</Field.FieldLabel><Select.Root
                type="single"
                bind:value={draft.projectFilter}>
                <Select.Trigger id="observation-project" class="w-full">
                  {projectsQuery.data?.find((item) => item.id === draft.projectFilter)?.name ?? m.observation_all()}
                </Select.Trigger><Select.Content portalProps={{ to: portalTarget }}>
                  <Select.Group>
                    <Select.Item value="all">
                      {m.observation_all()}
                    </Select.Item>{#each projectsQuery.data ?? [] as project (project.id)}<Select.Item
                        value={project.id}
                        label={project.name}>
                        {project.name}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>{/if}
          {#if ws.activeTab === 'client-errors'}<Field.Field>
              <Field.FieldLabel for="observation-client-error-type">
                {m.observation_client_error_type()}
              </Field.FieldLabel><Select.Root
                type="single"
                bind:value={
                  () => draft.clientErrorTypeFilter,
                  (value: string) => (draft.clientErrorTypeFilter = value as ClientErrorType | 'all')
                }>
                <Select.Trigger id="observation-client-error-type" class="w-full">
                  {draft.clientErrorTypeFilter === 'all'
                    ? m.observation_all()
                    : clientErrorTypeLabel(draft.clientErrorTypeFilter)}
                </Select.Trigger><Select.Content portalProps={{ to: portalTarget }}>
                  <Select.Group>
                    {#each ['all', 'failed', 'rejected'] as type (type)}<Select.Item value={type}>
                        {type === 'all' ? m.observation_all() : clientErrorTypeLabel(type)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {:else if ws.activeTab === 'upstream-errors'}<Field.Field>
              <Field.FieldLabel for="observation-upstream-outcome">
                {m.observation_upstream_result()}
              </Field.FieldLabel><Select.Root
                type="single"
                bind:value={
                  () => draft.upstreamErrorOutcomeFilter,
                  (value: string) => (draft.upstreamErrorOutcomeFilter = value as UpstreamErrorOutcome | 'all')
                }>
                <Select.Trigger id="observation-upstream-outcome" class="w-full">
                  {draft.upstreamErrorOutcomeFilter === 'all'
                    ? m.observation_all()
                    : upstreamErrorOutcomeLabel(draft.upstreamErrorOutcomeFilter)}
                </Select.Trigger><Select.Content portalProps={{ to: portalTarget }}>
                  <Select.Group>
                    {#each ['all', 'recovered', 'caused_failure', 'in_progress', 'interrupted'] as outcome (outcome)}<Select.Item
                        value={outcome}>
                        {outcome === 'all' ? m.observation_all() : upstreamErrorOutcomeLabel(outcome)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {/if}
          {#if ws.activeTab === 'interactions'}<Field.Field>
              <Field.FieldLabel for="observation-status">{m.common_status()}</Field.FieldLabel><Select.Root
                type="single"
                bind:value={draft.statusFilter}>
                <Select.Trigger id="observation-status" class="w-full">
                  {draft.statusFilter === 'all' ? m.observation_all() : observationStatusLabel(draft.statusFilter)}
                </Select.Trigger><Select.Content portalProps={{ to: portalTarget }}>
                  <Select.Group>
                    {#each ['all', 'running', 'waiting_client', 'completed', 'interrupted'] as status (status)}<Select.Item
                        value={status}>
                        {status === 'all' ? m.observation_all() : observationStatusLabel(status)}
                      </Select.Item>{/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
            <Field.Field>
              <Field.FieldLabel for="observation-min-runs" hint={m.observation_min_runs_hint()}>
                {m.observation_min_runs()}
              </Field.FieldLabel>
              <div class="flex items-center gap-3">
                <Slider
                  id="observation-min-runs"
                  bind:value={draft.minRunStop}
                  min={0}
                  max={OBSERVATION_MIN_RUN_STOPS.length - 1}
                  step={1}
                  class="flex-1"
                  aria-label={m.observation_min_runs()} />
                <span class="font-technical w-14 shrink-0 text-right text-sm tabular-nums" aria-live="polite">
                  {minRuns > 1 ? minRuns : m.observation_all()}
                </span>
              </div>
            </Field.Field>
          {/if}
        </Field.FieldGroup>
      {:else}
        <Field.FieldGroup>
          <Field.Field>
            <Field.FieldLabel for="observation-domain">{m.observation_platform_error_domain()}</Field.FieldLabel>
            <Select.Root
              type="single"
              value={draftDomain}
              onValueChange={(value: string) => (draftDomain = value || 'all')}>
              <Select.Trigger id="observation-domain" class="w-full">
                {platformErrorDomainLabel(draftDomain)}
              </Select.Trigger>
              <Select.Content portalProps={{ to: portalTarget }}>
                <Select.Group>
                  {#each PLATFORM_ERROR_DOMAINS as domain (domain)}
                    <Select.Item value={domain}>{platformErrorDomainLabel(domain)}</Select.Item>
                  {/each}
                </Select.Group>
              </Select.Content>
            </Select.Root>
          </Field.Field>
          {#if draftSubject}
            <Field.Field>
              <span class="font-technical text-xs wrap-anywhere">
                {m.observation_platform_error_subject_filter({ subject: draftSubject })}
              </span>
              <Button variant="outline" onclick={() => (draftSubject = null)}>
                {m.observation_platform_error_clear_subject_filter()}
              </Button>
            </Field.Field>
          {/if}
        </Field.FieldGroup>
      {/if}
    </div>
    <Sheet.Footer>
      <Button variant="ghost" onclick={clearFilters}>{m.observation_clear_filters()}</Button>
      <Button onclick={applyFilters}>{m.observation_apply_filters()}</Button>
    </Sheet.Footer>
  </Sheet.Content>
</Sheet.Root>
