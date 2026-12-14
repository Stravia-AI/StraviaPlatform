<script lang="ts">
import { resolve } from '$app/paths'
import * as m from '#lib/paraglide/messages.js'
import { projectPath } from '#lib/project-workspace.js'
import type { OmpOptions, OmpSettings } from '#lib/connect.js'
import { idNameOption } from '#lib/search-combobox-option.js'
import ConnectControlRow from '#lib/components/connect-control-row.svelte'
import SearchCombobox from '#lib/components/search-combobox.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  client: string
  supportsCompaction: boolean
  options?: OmpOptions
  settings?: OmpSettings
  projectId: string
  disabled: boolean
  showUpgradeToggle?: boolean
  upgradeOnly?: boolean
  onUpgradeChange?: (upgradeOnly: boolean) => void
  onChange: (settings: OmpSettings) => void
  onNavigate: () => void
}

let {
  client,
  supportsCompaction,
  options,
  settings,
  projectId,
  disabled,
  showUpgradeToggle = false,
  upgradeOnly = false,
  onUpgradeChange,
  onChange,
  onNavigate,
}: Props = $props()

function modelOption({ modelId, displayName }: OmpOptions['models'][number]) {
  return idNameOption({ id: modelId, name: displayName })
}

const chatModels = $derived(options?.models ?? [])
</script>

<SettingsSection
  id="connect-omp-options"
  title={m.connect_section_client_options({ client: client === 'omp' ? 'OMP' : client })}>
  {#if showUpgradeToggle}
    <SettingRow
      layout="inline"
      title={m.connect_omp_upgrade()}
      labelFor="omp-upgrade"
      description={upgradeOnly ? m.connect_omp_upgrade_hint() : undefined}>
      <Switch
        id="omp-upgrade"
        checked={upgradeOnly}
        {disabled}
        onCheckedChange={(checked: boolean) => onUpgradeChange?.(checked)} />
    </SettingRow>
  {/if}

  {#if !upgradeOnly && options && settings}
    <SettingRow
      layout="inline"
      title={m.connect_omp_chat_models()}
      hint={m.connect_omp_chat_models_hint({ client })}
      value={m.connect_omp_chat_models_count({ count: chatModels.length })}>
      {#snippet note()}
        {#if !chatModels.length}
          <div class="mt-1 flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
            <span>{m.connect_omp_no_chat()}</span>
            <a
              href={resolve(projectPath(projectId, 'models'))}
              onclick={onNavigate}
              class="shrink-0 font-medium text-primary underline-offset-2 hover:underline">
              {m.connect_action_configure_access()} →
            </a>
          </div>
        {/if}
      {/snippet}
    </SettingRow>

    {#if supportsCompaction}
      <ConnectControlRow
        label={m.connect_omp_compaction()}
        labelFor="omp-compaction"
        hint={client === 'omp' ? m.connect_omp_compaction_hint() : m.connect_harness_compaction_hint()}>
        <SearchCombobox
          id="omp-compaction"
          value={settings.compactionModel ?? ''}
          options={chatModels.map(modelOption)}
          placeholder={m.connect_omp_default({ client })}
          emptyText={m.common_no_matching_models()}
          clearLabel={m.connect_omp_default({ client })}
          disabled={disabled || !chatModels.length}
          onValueChange={(value: string) => onChange({ ...settings, compactionModel: value || undefined })} />
        {#snippet below()}
          {#if settings.compactionModel}
            <TechnicalValue value={settings.compactionModel} />
            <p class="text-xs leading-relaxed text-pretty text-muted-foreground">
              {client === 'omp' ? m.connect_omp_compaction_risk() : m.connect_harness_compaction_risk()}
            </p>
          {/if}
        {/snippet}
      </ConnectControlRow>
    {/if}

    <SettingRow
      layout="inline"
      class="border-t border-border/60"
      title={m.connect_omp_search()}
      labelFor="omp-search"
      hint={m.connect_omp_search_hint()}>
      {#snippet note()}
        {#if options.webSearch !== 'available'}
          <div class="mt-1 flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
            <span>
              {options.webSearch === 'disabled' ? m.connect_omp_search_disabled() : m.connect_omp_search_unbound()}
            </span>
            <a
              href={resolve(projectPath(projectId, 'features/web-search'))}
              onclick={onNavigate}
              class="shrink-0 font-medium text-primary underline-offset-2 hover:underline">
              {options.webSearch === 'disabled' ? m.connect_action_enable() : m.connect_action_bind()} →
            </a>
          </div>
        {/if}
      {/snippet}
      <Switch
        id="omp-search"
        disabled={disabled || options.webSearch !== 'available'}
        checked={settings.webSearch}
        onCheckedChange={(webSearch: boolean) => onChange({ ...settings, webSearch })} />
    </SettingRow>

    <SettingRow layout="inline" title={m.connect_omp_image()} labelFor="omp-image" hint={m.connect_omp_image_hint()}>
      {#snippet note()}
        {#if options.imageGeneration !== 'available'}
          <div class="mt-1 flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
            <span>
              {options.imageGeneration === 'disabled'
                ? m.connect_omp_image_disabled()
                : m.connect_omp_image_no_models()}
            </span>
            <a
              href={resolve(
                projectPath(projectId, options.imageGeneration === 'disabled' ? 'features/media-generation' : 'models'),
              )}
              onclick={onNavigate}
              class="shrink-0 font-medium text-primary underline-offset-2 hover:underline">
              {options.imageGeneration === 'disabled' ? m.connect_action_enable() : m.connect_action_configure_access()} →
            </a>
          </div>
        {/if}
      {/snippet}
      {#if options.imageGeneration === 'available'}
        <span class="font-technical text-xs text-muted-foreground">
          {m.connect_omp_image_available({ count: options.imageModelCount })}
        </span>
      {/if}
      <Switch
        id="omp-image"
        disabled={disabled || options.imageGeneration !== 'available'}
        checked={settings.imageGeneration}
        onCheckedChange={(imageGeneration: boolean) => onChange({ ...settings, imageGeneration })} />
    </SettingRow>
  {/if}
</SettingsSection>
