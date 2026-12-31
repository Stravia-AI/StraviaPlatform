<script lang="ts">
import { writeOutcome } from '#lib/resource-writes.js'
import { verifySnapshot, verifyingWrites } from '#lib/snapshot-policy.js'
import type { Snippet } from 'svelte'
import { untrack } from 'svelte'
import { useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import PencilIcon from '@lucide/svelte/icons/pencil'
import * as m from '#lib/paraglide/messages.js'
import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { localeState } from '#lib/localization.svelte.js'
import ModalitySelect from '#lib/components/modality-select.svelte'
import ReasoningEffortSelect from '#lib/components/reasoning-effort-select.svelte'
import { validOutputLimit } from '#lib/provider-model-editing.js'
import { providerModelSelectionPolicyLabel } from '#lib/provider-model-labels.js'
import { inputValue } from '#lib/utils.js'
import type {
  ProviderModelChanges,
  ProviderModelDetail,
  ProviderModelOperation,
  ProviderModelSelectionPolicy,
  ProviderModelSummary,
  VendorCapability,
} from '#lib/types.js'
import { normalizeProviderModelEfforts } from '../provider-model-form.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Popover from '#lib/components/ui/popover/index.js'
import * as Select from '#lib/components/ui/select/index.js'

import OperationSelect from './operation-select.svelte'
import { declarationChanges } from './operations.js'

interface Props {
  channelCapabilities?: readonly VendorCapability[]
  paused: boolean
  providerId: string
  model: ProviderModelSummary
  field: 'context' | 'output' | 'modalities' | 'efforts' | 'availability'
  /** 窄屏紧凑行：触发器更矮，并显示编辑图标让入口可见。 */
  compact?: boolean
  children: Snippet
}
let { providerId, model, field, paused, compact = false, children, channelCapabilities = [] }: Props = $props()
const queryClient = useQueryClient()
const uid = $props.id()
const targets = ['input', 'output'] as const
let open = $state(false)
let loading = $state(false)
let saving = $state(false)
let detail = $state.raw<ProviderModelDetail>()
let error = $state('')
let limit = $state('')
let operations = $state<ProviderModelOperation[]>()
let input = $state<string[]>([])
let output = $state<string[]>([])
let efforts = $state<string[]>([])
let policy = $state<ProviderModelSelectionPolicy>('auto')
let generation = 0
const pending = verifyingWrites(queryClient, 'provider-models')
const locked = $derived.by(() => {
  const verifying = pending.has(providerId)
  return paused || verifying
})
let read: AbortController | undefined
const identity = $derived(JSON.stringify([providerId, model.id, field]))
let label = $derived(
  field === 'context'
    ? m.provider_model_editor_context()
    : field === 'output'
      ? m.provider_model_editor_output()
      : field === 'modalities'
        ? m.provider_model_editor_modalities()
        : field === 'efforts'
          ? m.provider_model_editor_reasoning_efforts()
          : m.common_availability_adding_models(),
)
let registeredModalities = $derived([
  ...(detail?.metadata.modalities?.input ?? []),
  ...(detail?.metadata.modalities?.output ?? []),
])

$effect(() => {
  const isOpen = open
  // 刷新列表会替换行对象；同一编辑目标不能因此重置草稿或使保存结果失效。
  void identity
  untrack(() => {
    generation++
    detail = undefined
    error = ''
    saving = false
    loading = false
    if (isOpen) void load(providerId, model.id, field)
  })
  return () => {
    read?.abort()
    generation++
  }
})

async function load(id = providerId, modelId = model.id, currentField = field): Promise<void> {
  const request = ++generation
  loading = true
  error = ''
  detail = undefined
  try {
    read?.abort()
    read = new AbortController()
    const result = await admin.providers.model(id, modelId, read.signal)
    if (!isCurrent(request, id, modelId, currentField)) return
    detail = result
    if (currentField === 'context' || currentField === 'output') {
      limit = String(result.metadata.limit?.[currentField] ?? '')
    }
    operations = undefined
    input = [...(result.metadata.modalities?.input ?? [])]
    output = [...(result.metadata.modalities?.output ?? [])]
    efforts = normalizeProviderModelEfforts(result.metadata.reasoning_efforts ?? [])
    policy = result.selection_policy
  } catch (cause) {
    if (isCurrent(request, id, modelId, currentField)) {
      error = m.model_editor_model_details_load_failed({ error: localizeBackendErrorMessage(cause) })
    }
  } finally {
    if (isCurrent(request, id, modelId, currentField)) loading = false
  }
}

function isCurrent(request: number, id: string, modelId: string, currentField: Props['field']): boolean {
  return open && request === generation && providerId === id && model.id === modelId && field === currentField
}

async function save(selection?: ProviderModelSelectionPolicy): Promise<void> {
  if (!detail || loading || saving || locked) return
  const snapshot = detail
  const id = providerId
  const modelId = model.id
  const currentField = field
  const request = generation
  saving = true
  error = ''
  try {
    if (currentField === 'availability') {
      if (!selection) return
      await admin.providers.updateModelSelection(id, snapshot.id, selection, snapshot.revision)
    } else {
      // 单元格保存只提交实际变化的字段；出现的字段由服务端固定。
      const changes: ProviderModelChanges = {}
      if (currentField === 'context' || currentField === 'output') {
        const next = limit === '' ? null : Number(limit)
        if (currentField === 'output' && !validOutputLimit(next)) {
          error = m.provider_model_editor_invalid_output()
          return
        }
        if (next !== (snapshot.metadata.limit?.[currentField] ?? null)) changes[`limit.${currentField}`] = next
      } else if (currentField === 'modalities') {
        if (JSON.stringify(input) !== JSON.stringify(snapshot.metadata.modalities?.input ?? [])) {
          changes['modalities.input'] = [...input]
        }
        if (JSON.stringify(output) !== JSON.stringify(snapshot.metadata.modalities?.output ?? [])) {
          changes['modalities.output'] = [...output]
        }
        if (operations) Object.assign(changes, declarationChanges(operations, { input, output }))
      } else {
        const next = normalizeProviderModelEfforts(efforts)
        if (
          JSON.stringify(next) !==
          JSON.stringify(normalizeProviderModelEfforts(snapshot.metadata.reasoning_efforts ?? []))
        ) {
          changes.reasoning_efforts = next
        }
      }
      if (Object.keys(changes).length === 0) {
        if (isCurrent(request, id, modelId, currentField)) open = false
        return
      }
      await admin.providers.updateModel(id, snapshot.id, changes, snapshot.revision)
    }
    const result = await verifySnapshot(queryClient, 'provider-models', id, [['models'], ['providers']])
    if (result === 'stale') toast.warning(m.operation_refresh_failed())
    else toast.success(m.provider_model_catalog_model_details_saved())
    if (isCurrent(request, id, modelId, currentField)) open = false
  } catch (cause) {
    const outcome = writeOutcome(cause)
    if (outcome !== 'none') {
      const result = await verifySnapshot(queryClient, 'provider-models', id, [['models'], ['providers']])
      toast.warning(
        outcome === 'unknown'
          ? m.providers_write_unknown()
          : result === 'stale'
            ? m.operation_refresh_failed()
            : m.operation_committed(),
      )
      if (isCurrent(request, id, modelId, currentField)) open = false
      return
    }
    const message = localizeBackendErrorMessage(cause)
    if (isCurrent(request, id, modelId, currentField)) error = message
    else toast.error(message)
  } finally {
    if (isCurrent(request, id, modelId, currentField)) saving = false
  }
}
</script>

<Popover.Root bind:open>
  <Popover.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        type="button"
        variant="ghost"
        class={[
          'h-auto min-h-6 w-fit max-w-full justify-start rounded-md px-1.5 py-0.5 text-left focus-visible:outline-offset-1',
          field !== 'modalities' && 'whitespace-normal',
          compact ? 'min-h-7 gap-1.5' : '-mx-1.5',
        ]}
        aria-label={`${label} ${model.id}`}>
        {@render children()}
        {#if compact}<PencilIcon class="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />{/if}
      </Button>
    {/snippet}
  </Popover.Trigger>
  <Popover.Content
    align="start"
    class="flex max-h-[min(80vh,40rem)] w-80 max-w-[calc(100vw-2rem)] flex-col p-0"
    role="dialog">
    <!-- 字段名已由表单标签给出；标题只交代正在编辑哪个模型，避免「字段 · ID」与标签重复。 -->
    <Popover.Header class="border-b border-border/60 px-4 py-3">
      <Popover.Title class="truncate">{model.name || model.id}</Popover.Title>
      {#if model.name && model.name !== model.id}
        <Popover.Description class="truncate font-technical text-xs">{model.id}</Popover.Description>
      {/if}
    </Popover.Header>
    {#if loading}
      <div class="flex min-h-24 items-center justify-center" aria-busy="true"><Spinner /></div>
    {/if}
    {#if error}
      <div class="flex flex-col items-start gap-3 px-4 pt-4" class:pb-4={!detail && !loading}>
        <Alert.Root variant="destructive" role="alert">
          <Alert.Description class="whitespace-pre-line">{error}</Alert.Description>
        </Alert.Root>
        {#if !detail && !loading}<Button variant="outline" onclick={() => load()}>{m.common_retry()}</Button>{/if}
      </div>
    {/if}
    {#if detail && !loading}
      <form
        class="flex min-h-0 flex-col"
        onsubmit={(event) => {
          event.preventDefault()
          void save(field === 'availability' ? policy : undefined)
        }}>
        <Field.Group class="min-h-0 overflow-y-auto p-4">
          {#if field === 'context' || field === 'output'}
            <Field.Field>
              <Field.Label for={`${uid}-${field}`}>{label}</Field.Label>
              <Input
                id={`${uid}-${field}`}
                type="number"
                min={field === 'output' ? 1 : 0}
                step="1"
                class="font-technical"
                value={limit}
                oninput={(event: Event) => {
                  limit = inputValue(event)
                }}
                disabled={saving || locked}
                placeholder={m.model_specification_not_registered()} />
            </Field.Field>
          {:else if field === 'modalities'}
            <OperationSelect
              {channelCapabilities}
              disabled={saving || locked}
              value={operations ?? detail.metadata.operations ?? []}
              onChange={(next: ProviderModelOperation[]) => {
                operations = next
                const changes = declarationChanges(next, { input, output })
                input = changes['modalities.input'] ?? input
                output = changes['modalities.output'] ?? output
              }} />
            {#each targets as target (target)}
              <Field.Field>
                <Field.Label for={`${uid}-${target}`}>
                  {target === 'input'
                    ? m.provider_model_editor_accepted_input_types()
                    : m.provider_model_editor_generated_output_types()}
                </Field.Label>
                {#if target === 'input'}
                  <ModalitySelect
                    id={`${uid}-${target}`}
                    {target}
                    registered={registeredModalities}
                    disabled={saving || locked}
                    bind:value={input} />
                {:else}
                  <ModalitySelect
                    id={`${uid}-${target}`}
                    {target}
                    registered={registeredModalities}
                    disabled={saving || locked}
                    bind:value={output} />
                {/if}
              </Field.Field>
            {/each}
          {:else if field === 'efforts'}
            <Field.Field>
              <Field.Label for={`${uid}-efforts`} hint={m.provider_model_editor_effort_help()}>{label}</Field.Label>
              <ReasoningEffortSelect
                id={`${uid}-efforts`}
                disabled={saving || locked}
                registered={detail?.metadata.reasoning_efforts}
                bind:value={efforts} />
            </Field.Field>
          {:else}
            <Field.Field>
              <Field.Label for={`${uid}-availability`} hint={m.provider_model_editor_visibility_help()}>
                {label}
              </Field.Label>
              <Select.Root
                type="single"
                value={policy}
                disabled={saving || locked}
                onValueChange={(value: string) => {
                  if (value) {
                    policy = value as ProviderModelSelectionPolicy
                    void save(policy)
                  }
                }}>
                <Select.Trigger id={`${uid}-availability`} class="w-full">
                  {providerModelSelectionPolicyLabel(policy, localeState.current)}
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    <Select.Item value="auto">{m.common_use_synced_status()}</Select.Item>
                    <Select.Item value="force_enabled">{m.common_always_allow()}</Select.Item>
                    <Select.Item value="force_disabled">{m.common_don_t_allow()}</Select.Item>
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {/if}
        </Field.Group>
        <div class="flex items-center justify-end gap-2 border-t border-border/60 px-4 py-3">
          <Button
            type="button"
            variant="outline"
            disabled={saving || locked}
            onclick={() => {
              open = false
            }}>
            {m.common_cancel()}
          </Button>
          {#if field !== 'availability' || error}
            <Button type="submit" disabled={saving || locked}>
              {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save()}
            </Button>
          {:else if saving}<Spinner />{/if}
        </div>
      </form>
    {/if}
  </Popover.Content>
</Popover.Root>
