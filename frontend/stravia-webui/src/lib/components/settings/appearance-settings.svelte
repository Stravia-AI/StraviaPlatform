<script lang="ts">
import CheckIcon from '@lucide/svelte/icons/check'
import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import UploadIcon from '@lucide/svelte/icons/upload'
import { userPrefersMode } from 'mode-watcher'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import type { PreferenceValues } from '#lib/account-preferences.js'
import { numberScale, type NumberScale } from '#lib/number-scale.js'

import {
  CUSTOM_BACKGROUND_FORMATS,
  builtinBackgrounds,
  PALETTES,
  validateCustomBackgroundFile,
} from '#lib/appearance.js'
import { appearance } from '#lib/appearance.svelte.js'
import { CustomBackgroundError, type CustomBackground } from '#lib/custom-background-store.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import BackgroundEditor from './background-editor.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as m from '#lib/paraglide/messages.js'
import winterPreview from '../../../assets/backgrounds/winter-preview.webp'

import { localeState, type Locale } from '#lib/localization.svelte.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'

type ThemePreference = PreferenceValues['theme']

const currentTheme = $derived<ThemePreference>(userPrefersMode.current ?? 'system')

const themeOptions = $derived<readonly SegmentedControlOption<ThemePreference>[]>([
  { value: 'system', label: m.settings_follow_system_label() },
  { value: 'light', label: m.settings_light() },
  { value: 'dark', label: m.settings_dark() },
])

const languageOptions = $derived<readonly SegmentedControlOption<Locale>[]>([
  { value: 'en-US', label: m.locale_english_autonym() },
  { value: 'zh-CN', label: m.locale_simplified_chinese_autonym() },
])

const scaleOptions = $derived<readonly SegmentedControlOption<NumberScale>[]>([
  { value: 'international', label: m.settings_number_scale_international() },
  { value: 'chinese', label: m.settings_number_scale_chinese() },
])

const surfaceOptions = $derived([
  { value: 'slate' as const, label: m.settings_surface_slate() },
  { value: 'mineral' as const, label: m.settings_surface_mineral() },
])
const paletteLabels = {
  ink: m.settings_palette_ink,
  steel: m.settings_palette_steel,
  sky: m.settings_palette_sky,
  teal: m.settings_palette_teal,
  emerald: m.settings_palette_emerald,
  amber: m.settings_palette_amber,
  coral: m.settings_palette_coral,
  rose: m.settings_palette_rose,
  iris: m.settings_palette_iris,
}

const backgroundLabels = { none: m.settings_background_none, winter: m.settings_background_winter }

let fileInput = $state<HTMLInputElement>()
let uploading = $state(false)
let removing = $state(false)
let editing = $state.raw<(CustomBackground & { url: string }) | null>(null)
let deleting = $state.raw<CustomBackground | null>(null)
let uploadError = $state('')

async function selectBackgroundFile(input: HTMLInputElement): Promise<void> {
  const file = input.files?.[0]
  input.value = ''
  if (!file || uploading || removing) return
  uploadError = ''
  if (validateCustomBackgroundFile(file) !== null) {
    uploadError = m.settings_background_file_requirements()
    return
  }
  uploading = true
  try {
    await personalSettings.uploadCustomBackground(file)
    if (appearance.background === 'custom') editing = appearance.customBackground ?? null
  } catch (cause) {
    uploadError =
      cause instanceof CustomBackgroundError && cause.kind === 'storage_failed'
        ? m.settings_background_storage_failed()
        : m.settings_background_file_invalid()
  } finally {
    uploading = false
  }
}

async function removeCustomBackground(): Promise<void> {
  if (!deleting || uploading || removing) return
  uploadError = ''
  removing = true
  try {
    await personalSettings.removeCustomBackground(deleting)
    deleting = null
  } catch {
    uploadError = m.settings_background_storage_failed()
  } finally {
    removing = false
  }
}
</script>

<SettingsSection id="appearance" title={m.settings_appearance()}>
  <SettingRow title={m.settings_theme()}>
    <SegmentedControl
      id="theme-preference"
      options={themeOptions}
      value={currentTheme}
      onValueChange={(value: ThemePreference) => personalSettings.change('theme', value)}
      ariaLabel={m.settings_theme_preference()} />
  </SettingRow>
  <SettingRow title={m.settings_surface()}>
    <SegmentedControl
      id="surface-preference"
      options={surfaceOptions}
      value={appearance.surface}
      onValueChange={(value: 'mineral' | 'slate') => appearance.setSurface(value)}
      ariaLabel={m.settings_surface()} />
  </SettingRow>
  <SettingRow title={m.settings_palette()} description={m.settings_palette_local()}>
    {#snippet children({ titleId })}
      <Field.Set aria-labelledby={titleId} class="flex-row flex-wrap items-center gap-2.5">
        {#each PALETTES as { id: value, legacyAlias, light, dark } (value)}
          <label class="swatch" data-palette={value} style:--swatch-light={light} style:--swatch-dark={dark}>
            <input
              type="radio"
              name="palette"
              {value}
              checked={appearance.accent === value}
              disabled={personalSettings.verifying.has('palette')}
              onchange={() => {
                appearance.setInk(!legacyAlias)
                if (legacyAlias) personalSettings.change('palette', legacyAlias)
              }} />
            {#if appearance.accent === value}
              <CheckIcon aria-hidden="true" class="swatch-check" />
            {/if}
            <span class="sr-only">{paletteLabels[legacyAlias ?? 'ink']()}</span>
          </label>
        {/each}
      </Field.Set>
    {/snippet}
  </SettingRow>
  <SettingRow
    title={m.settings_background()}
    description={appearance.customBackground?.localOnly
      ? m.settings_background_local_only()
      : m.settings_background_sync()}
    layout="stacked">
    {#snippet children({ titleId })}
      <div class="flex min-w-0 flex-col gap-2.5">
        <Field.Set
          aria-labelledby={titleId}
          class="grid w-full max-w-[29rem] min-w-0 grid-cols-2 gap-2.5 sm:grid-cols-3">
          {#each builtinBackgrounds as value (value)}
            {@const checked = appearance.background === value}
            <label class="choice">
              <input
                type="radio"
                name="background"
                {value}
                {checked}
                onchange={() => {
                  uploadError = ''
                  personalSettings.change('background', value)
                }} />
              <span aria-hidden="true" data-scene={value} class="preview scene">
                {#if value === 'winter'}
                  <img src={winterPreview} alt="" class="size-full object-cover" />
                {/if}
              </span>
              <span class="text-xs font-medium">{backgroundLabels[value]()}</span>
              {#if checked}
                <span aria-hidden="true" class="indicator"><CheckIcon strokeWidth={3} /></span>
              {/if}
            </label>
          {/each}
          {#if appearance.customBackground}
            {@const item = appearance.customBackground}
            {@const checked = appearance.background === 'custom'}
            {@const name = item.name || m.settings_background_custom()}
            <div class="custom-choice">
              <label class="choice" title={name}>
                <input
                  type="radio"
                  name="background"
                  value="custom"
                  {checked}
                  onclick={() => {
                    if (checked) editing = item
                  }}
                  onchange={() => {
                    uploadError = ''
                    if (item.localOnly) {
                      appearance.setBackground('custom')
                      editing = item
                    } else personalSettings.change('background', 'custom')
                  }} />
                <span aria-hidden="true" data-scene="custom" class="preview scene">
                  <img src={item.url} alt="" loading="lazy" class="size-full object-cover" />
                </span>
                <span class="truncate px-1 text-xs font-medium" dir="auto">{name}</span>
                {#if checked}
                  <span aria-hidden="true" class="indicator"><CheckIcon strokeWidth={3} /></span>
                {/if}
              </label>
              <div class="choice-actions">
                <Button
                  type="button"
                  variant="secondary"
                  size="icon-sm"
                  aria-label="{m.settings_background_edit()}: {name}"
                  title={m.settings_background_edit()}
                  onclick={() => (editing = item)}>
                  <SlidersHorizontalIcon />
                </Button>
                <Button
                  type="button"
                  variant="secondary"
                  size="icon-sm"
                  aria-label="{m.settings_background_remove()}: {name}"
                  title={m.settings_background_remove()}
                  disabled={uploading || removing || personalSettings.verifying.has('background')}
                  onclick={() => {
                    uploadError = ''
                    deleting = item
                  }}>
                  <Trash2Icon />
                </Button>
              </div>
            </div>
          {:else}
            <button
              type="button"
              class="choice upload-choice"
              disabled={appearance.customBackground === undefined ||
                uploading ||
                removing ||
                personalSettings.verifying.has('background')}
              onclick={() => fileInput?.click()}>
              <span aria-hidden="true" data-scene="upload" class="preview scene upload-preview">
                {#if uploading}
                  <Spinner class="size-4 text-muted-foreground" />
                {:else}
                  <UploadIcon class="size-4 text-muted-foreground" />
                {/if}
              </span>
              <span class="text-xs font-medium">{m.settings_background_upload()}</span>
            </button>
            <input
              bind:this={fileInput}
              type="file"
              accept={CUSTOM_BACKGROUND_FORMATS.join(',')}
              hidden
              aria-label={m.settings_background_upload()}
              onchange={(event) => selectBackgroundFile(event.currentTarget)} />
          {/if}
        </Field.Set>
        {#if uploadError && !deleting}<Field.FieldError role="alert">{uploadError}</Field.FieldError>{/if}
      </div>
    {/snippet}
  </SettingRow>
  <SettingRow title={m.locale_language_label()}>
    <SegmentedControl
      id="interface-language"
      options={languageOptions}
      value={localeState.current}
      onValueChange={(value: Locale) => personalSettings.change('locale', value)}
      ariaLabel={m.locale_language_label()} />
  </SettingRow>
  <SettingRow title={m.settings_number_scale()} description={m.settings_number_scale_description()}>
    {#snippet children({ descriptionId })}
      <SegmentedControl
        options={scaleOptions}
        value={numberScale.current}
        onValueChange={(value: NumberScale) => personalSettings.change('number_scale', value)}
        ariaLabel={m.settings_number_scale_preference()}
        ariaDescribedby={descriptionId} />
    {/snippet}
  </SettingRow>
</SettingsSection>

{#if editing}
  <BackgroundEditor item={editing} onclose={() => (editing = null)} />
{/if}

<AlertDialog.Root
  pending={removing}
  bind:open={
    () => !!deleting,
    (open) => {
      if (!open) {
        deleting = null
        uploadError = ''
      }
    }
  }>
  <AlertDialog.Content>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.settings_background_remove_title()}</AlertDialog.Title>
      <AlertDialog.Description class="wrap-anywhere">
        {#if appearance.customBackground?.localOnly}
          {m.settings_background_remove_local({ name: deleting?.name || m.settings_background_custom() })}
        {:else}
          {m.settings_background_remove_hint({ name: deleting?.name || m.settings_background_custom() })}
        {/if}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {#if uploadError}<Field.FieldError role="alert">{uploadError}</Field.FieldError>{/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" onclick={() => void removeCustomBackground()}>
        {m.settings_background_remove()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>

<style>
.choice {
  position: relative;
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  min-width: 0;
  align-content: start;
  gap: 0.375rem;
  padding: 0.1875rem 0.1875rem 0.375rem;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--card);
  text-align: center;
  cursor: pointer;
}

.choice input {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  opacity: 0;
  cursor: pointer;
}

.choice:hover {
  border-color: var(--input);
}

.choice:has(:checked) {
  border-color: var(--brand);
  box-shadow: inset 0 0 0 1px var(--brand);
  color: var(--accent-foreground);
  background: var(--accent);
}

.choice:has(:focus-visible),
.choice:focus-visible {
  outline: 2px solid var(--ring);
  outline-offset: 2px;
}

.custom-choice {
  position: relative;
  min-width: 0;
}

.choice-actions {
  position: absolute;
  top: 0.5rem;
  left: 0.5rem;
  display: flex;
  gap: 0.25rem;
}

@media (hover: hover) and (pointer: fine) {
  .custom-choice:not(:hover, :has(:focus-visible)) .choice-actions {
    opacity: 0;
    pointer-events: none;
  }
}

.upload-choice {
  border-style: dashed;
  color: inherit;
  font: inherit;
}

.upload-choice:disabled {
  opacity: 0.6;
  cursor: not-allowed;
}

.indicator {
  position: absolute;
  top: 0.375rem;
  right: 0.375rem;
  width: 1.125rem;
  height: 1.125rem;
  padding: 0.125rem;
  border-radius: 50%;
  background: var(--brand);
  color: var(--brand-foreground);
  box-shadow: 0 0 0 1.5px var(--card);
  pointer-events: none;
}

.indicator :global(svg) {
  width: 100%;
  height: 100%;
}

.preview {
  display: block;
  overflow: hidden;
  border-radius: calc(var(--radius) - 0.1875rem);
  background: var(--background);
  pointer-events: none;
}

.upload-preview {
  display: grid;
  place-items: center;
}

.swatch {
  --brand: var(--swatch-light);
  position: relative;
  display: inline-grid;
  place-items: center;
  width: 1.75rem;
  height: 1.75rem;
  border-radius: 999px;
  background: var(--brand);
  color: var(--brand-foreground);
  box-shadow: inset 0 0 0 1px color-mix(in oklab, var(--foreground) 16%, transparent);
  cursor: pointer;
}

:global(.dark) .swatch {
  --brand: var(--swatch-dark);
}
.swatch input {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  opacity: 0;
  cursor: pointer;
}

.swatch:hover {
  transform: scale(1.08);
}

.swatch:has(:checked) {
  box-shadow:
    0 0 0 2px var(--background),
    0 0 0 4px var(--brand);
}

.swatch:has(:focus-visible) {
  outline: 2px solid var(--ring);
  outline-offset: 4px;
}

.swatch :global(.swatch-check) {
  width: 0.9375rem;
  height: 0.9375rem;
  stroke-width: 2.5;
  pointer-events: none;
}

.scene {
  aspect-ratio: 9 / 5;
}

@media (prefers-reduced-motion: no-preference) {
  .choice {
    transition:
      border-color 140ms ease-out,
      box-shadow 140ms ease-out;
  }

  .swatch {
    transition:
      transform 140ms ease-out,
      box-shadow 140ms ease-out;
  }
}
</style>
