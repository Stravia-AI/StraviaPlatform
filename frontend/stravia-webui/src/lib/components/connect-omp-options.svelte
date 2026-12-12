<script lang="ts">
import { resolve } from '$app/paths'
import * as m from '#lib/paraglide/messages.js'
import { projectPath } from '#lib/project-workspace.js'
import type { OmpOptions, OmpSettings } from '#lib/connect.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import ConnectControlRow from '#lib/components/connect-control-row.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  options: OmpOptions
  settings: OmpSettings
  projectId: string
  disabled: boolean
  onChange: (settings: OmpSettings) => void
  onNavigate: () => void
}

let { options, settings, projectId, disabled, onChange, onNavigate }: Props = $props()

function modelOption({ modelId, displayName }: OmpOptions['models'][number]) {
  return idNameOption({ id: modelId, name: displayName })
}

const chatModels = $derived(options.models.map(modelOption))
const imageModels = $derived(options.imageModels.map(modelOption))
</script>

<ConnectControlRow label={m.connect_omp_compaction()} labelFor="omp-compaction" hint={m.connect_omp_compaction_hint()}>
  <SearchCombobox
    id="omp-compaction"
    value={settings.compactionModel ?? ''}
    options={chatModels}
    placeholder={m.connect_omp_default()}
    emptyText={m.common_no_matching_models()}
    clearLabel={m.connect_omp_default()}
    disabled={disabled || !chatModels.length}
    onValueChange={(value: string) => onChange({ ...settings, compactionModel: value || undefined })} />
  {#snippet below()}
    {#if settings.compactionModel}
      <TechnicalValue value={settings.compactionModel} />
      <p class="text-pretty text-sm">{m.connect_omp_compaction_risk()}</p>
    {:else if !chatModels.length}
      <p class="text-sm text-muted-foreground">{m.connect_omp_no_chat()}</p>
    {:else}
      <p class="text-sm text-muted-foreground">{m.connect_omp_catalog({ count: chatModels.length })}</p>
    {/if}
  {/snippet}
</ConnectControlRow>

<div class="flex flex-col gap-2">
  <div class="flex items-center justify-between gap-4">
    <Field.FieldLabel for="omp-search" hint={m.connect_omp_search_hint()}>{m.connect_omp_search()}</Field.FieldLabel>
    <Switch
      id="omp-search"
      disabled={disabled || options.webSearch !== 'available'}
      checked={settings.webSearch}
      onCheckedChange={(webSearch: boolean) => onChange({ ...settings, webSearch })} />
  </div>
  {#if options.webSearch !== 'available'}
    <p class="text-sm text-muted-foreground">
      {options.webSearch === 'disabled' ? m.connect_omp_search_disabled() : m.connect_omp_search_unbound()}
    </p>
  {/if}
</div>

<ConnectControlRow label={m.connect_omp_image()} labelFor="omp-image">
  <SearchCombobox
    id="omp-image"
    value={settings.imageModel ?? ''}
    options={imageModels}
    placeholder={m.connect_omp_disconnected()}
    emptyText={m.common_no_matching_models()}
    clearLabel={m.connect_omp_disconnected()}
    disabled={disabled || !imageModels.length}
    onValueChange={(value: string) => onChange({ ...settings, imageModel: value || undefined })} />
  {#snippet below()}
    {#if settings.imageModel}
      <TechnicalValue value={settings.imageModel} />
      <p class="text-sm">{m.connect_omp_image_enabled()}</p>
    {:else if !imageModels.length}
      <p class="text-sm text-muted-foreground">{m.connect_omp_no_image()}</p>
    {/if}
  {/snippet}
</ConnectControlRow>

{#if options.webSearch === 'available' || imageModels.length}
  <p class="text-pretty text-sm">{m.connect_omp_tool_risk()}</p>
{/if}
{#if options.webSearch !== 'available'}
  <Button
    variant="outline"
    size="sm"
    class="self-start"
    href={resolve(projectPath(projectId, 'features/web-search'))}
    onclick={onNavigate}>
    {m.web_search_title()}
  </Button>
{/if}
{#if !chatModels.length || !imageModels.length}
  <Button
    variant="outline"
    size="sm"
    class="self-start"
    href={resolve(projectPath(projectId, 'models'))}
    onclick={onNavigate}>
    {m.connect_go_models()}
  </Button>
{/if}
