<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import AudioLinesIcon from '@lucide/svelte/icons/audio-lines'
import ImageIcon from '@lucide/svelte/icons/image'
import ListOrderedIcon from '@lucide/svelte/icons/list-ordered'
import MessageSquareIcon from '@lucide/svelte/icons/message-square'
import MicIcon from '@lucide/svelte/icons/mic'
import OrbitIcon from '@lucide/svelte/icons/orbit'
import SearchIcon from '@lucide/svelte/icons/search'
import { modelIdFromCatalogId } from '#lib/catalog-model-id.js'
import { routePurposeLabels } from '#lib/logical-model.js'
import { idNameOption, type SearchComboboxOption } from '#lib/search-combobox-option.js'
import type { CanonicalModelSummary, Route, RoutePurpose, RouteSelectionStrategy } from '#lib/types.js'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { strategyHelp, type ModelEditorFormState } from './target-display.js'

interface Props {
  form: ModelEditorFormState
  initialModel?: Route
  canonicalModels: readonly CanonicalModelSummary[]
  selectablePurposes: readonly RoutePurpose[]
  workerOnly: boolean
  bindingBlocker: 'web_search' | undefined
  saving: boolean
  saveError: string
}

const purposeIcons = {
  inference: MessageSquareIcon,
  image_generation: ImageIcon,
  web_search: SearchIcon,
  audio_speech: AudioLinesIcon,
  audio_transcription: MicIcon,
  embedding: OrbitIcon,
  rerank: ListOrderedIcon,
} satisfies Record<RoutePurpose, typeof MessageSquareIcon>

let {
  form = $bindable(),
  initialModel,
  canonicalModels,
  selectablePurposes,
  workerOnly,
  bindingBlocker,
  saving,
  saveError,
}: Props = $props()

const balanceOptions = $derived<readonly SegmentedControlOption<RouteSelectionStrategy>[]>([
  { value: 'traffic_equalization', label: m.model_editor_traffic_equalization() },
  { value: 'latency_preference', label: m.model_editor_latency_preference() },
])
</script>

<section class="route-section @container/model-contract" aria-labelledby="route-contract-title">
  <div class="route-section-header">
    <div class="flex min-w-0 items-center gap-2">
      <h2 id="route-contract-title" class="route-section-title">{m.model_editor_client_model()}</h2>
      <Field.Help hint={m.model_editor_set_model_name_request_type_client_apps_use()} />
    </div>
  </div>
  <!-- 设置列够宽（≥42rem）时两两并排：Model ID｜显示名称、用途｜请求发送方式；开关行独占一行。 -->
  <Field.Group
    class="gap-3 @2xl/model-contract:grid @2xl/model-contract:grid-cols-2 @2xl/model-contract:gap-y-4 @2xl/model-contract:gap-x-6">
    <SettingRow title={m.common_enable_action()} layout="inline" class="min-h-9 py-0 @2xl/model-contract:col-span-2">
      {#snippet children({ titleId })}
        <div data-slot="model-enabled-control" class="flex shrink-0 items-center">
          <Switch
            id="route-enabled"
            aria-labelledby={titleId}
            aria-label={m.common_enable_action()}
            bind:checked={() => form.enabled, (checked: boolean) => (form.enabled = checked)} />
        </div>
      {/snippet}
    </SettingRow>
    <Field.Field>
      <Field.Label for="route-model-id">{m.model_editor_model_id()}</Field.Label>
      <SearchCombobox
        id="route-model-id"
        value={form.modelId}
        options={canonicalModels.map(idNameOption)}
        freeText
        placeholder={m.model_editor_model_id_placeholder()}
        emptyText={m.common_no_matching_models()}
        ariaLabel={m.model_editor_model_id()}
        clearLabel={m.model_editor_clear_selected_model()}
        onValueChange={(value: string, option?: SearchComboboxOption) => {
          form.modelId = option ? modelIdFromCatalogId(option.value) : value
          if (option) form.displayName = option.label
        }}
        onClear={() => (form.displayName = '')} />
    </Field.Field>
    <Field.Field>
      <Field.Label for="route-display-name">{m.model_editor_model_name()}</Field.Label>
      <Input
        id="route-display-name"
        bind:value={form.displayName}
        placeholder={m.model_editor_model_name_placeholder()} />
    </Field.Field>
    <Field.Field size="setting">
      <Field.Label for="route-purpose">{m.route_purpose_label()}</Field.Label>
      <Select.Root
        type="single"
        bind:value={
          () => form.purpose ?? undefined, (value: RoutePurpose | undefined) => (form.purpose = value ?? null)
        }>
        <Select.Trigger id="route-purpose" class="w-full" aria-label={m.route_purpose_label()}>
          {#if form.purpose}
            {@const Icon = purposeIcons[form.purpose]}
            <span class="flex min-w-0 items-center gap-2">
              <Icon class="text-muted-foreground" aria-hidden="true" />
              {routePurposeLabels[form.purpose]()}
            </span>
          {:else}
            {m.route_purpose_placeholder()}
          {/if}
        </Select.Trigger>
        <Select.Content>
          <Select.Group>
            {#each selectablePurposes as value (value)}
              {@const Icon = purposeIcons[value]}
              {@const label = routePurposeLabels[value]()}
              <Select.Item {value} {label} class="pr-1.5 [&_.cn-select-item-indicator-icon]:hidden">
                <Icon class="text-muted-foreground" aria-hidden="true" />{label}
              </Select.Item>
            {/each}
          </Select.Group>
        </Select.Content>
      </Select.Root>
    </Field.Field>
    <Field.Field>
      <Field.Label id="route-balance-label">
        {m.model_editor_how_requests_sent()}
      </Field.Label>
      <SegmentedControl
        id="route-balance"
        options={balanceOptions}
        value={form.balance}
        onValueChange={(value: RouteSelectionStrategy) => {
          form.balance = value
        }}
        ariaLabelledby="route-balance-label"
        ariaDescribedby="route-balance-help"
        disabled={saving} />
      <Field.Description id="route-balance-help">{strategyHelp(form.balance)}</Field.Description>
    </Field.Field>
  </Field.Group>
  {#if workerOnly}
    <p class="mt-3 text-sm text-muted-foreground">{m.route_purpose_text_worker_only()}</p>
  {/if}
  {#if initialModel && !initialModel.purpose}
    <p class="mt-3 text-sm text-warning" role="status">{m.route_purpose_reconfigure()}</p>
  {/if}
  {#if bindingBlocker}
    <p class="mt-3 text-sm text-warning" role="status">
      {m.backend_error_route_web_search_bound()}
      <a class="underline underline-offset-2" href={resolve('admin/web-search')}>
        {m.route_purpose_open_search()}
      </a>
    </p>
  {/if}
  {#if saveError}<p class="mt-3 text-sm text-destructive" role="alert">{saveError}</p>{/if}
</section>
