<script lang="ts">
import CheckIcon from '@lucide/svelte/icons/check'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import UploadIcon from '@lucide/svelte/icons/upload'
import { setMode, userPrefersMode } from 'mode-watcher'

import {
  CUSTOM_BACKGROUND_FORMATS,
  builtinBackgrounds,
  palettes,
  validateCustomBackgroundFile,
} from '#lib/appearance.js'
import { appearance } from '#lib/appearance.svelte.js'
import { CustomBackgroundError } from '#lib/custom-background-store.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as m from '#lib/paraglide/messages.js'
import winterPreview from '../../../assets/backgrounds/winter-preview.webp'

import { localeState, type Locale } from '#lib/localization.svelte.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'

type ThemePreference = 'system' | 'light' | 'dark'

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

const paletteLabels = {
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

let fileInput: HTMLInputElement
let uploading = $state(false)
let removing = $state(false)
let uploadError = $state('')

async function selectBackgroundFile(): Promise<void> {
  const file = fileInput.files?.[0]
  fileInput.value = ''
  if (!file || uploading || removing) return
  uploadError = ''
  if (validateCustomBackgroundFile(file) !== null) {
    uploadError = m.settings_background_file_requirements()
    return
  }
  uploading = true
  try {
    await appearance.uploadCustomBackground(file)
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
  if (uploading || removing) return
  uploadError = ''
  removing = true
  try {
    await appearance.removeCustomBackground()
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
      onValueChange={setMode}
      ariaLabel={m.settings_theme_preference()} />
  </SettingRow>
  <SettingRow title={m.settings_palette()}>
    {#snippet children({ titleId })}
      <Field.Set aria-labelledby={titleId} class="flex-row flex-wrap items-center gap-2.5">
        {#each palettes as value (value)}
          <label class="swatch" data-palette={value}>
            <input
              type="radio"
              name="palette"
              {value}
              checked={appearance.palette === value}
              onchange={() => appearance.setPalette(value)} />
            {#if appearance.palette === value}
              <CheckIcon aria-hidden="true" class="swatch-check" />
            {/if}
            <span class="sr-only">{paletteLabels[value]()}</span>
          </label>
        {/each}
      </Field.Set>
    {/snippet}
  </SettingRow>
  <SettingRow title={m.settings_background()} layout="stacked">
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
                  appearance.setBackground(value)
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
          {#if appearance.customBackgroundUrl}
            {@const checked = appearance.background === 'custom'}
            <label class="choice">
              <input
                type="radio"
                name="background"
                value="custom"
                {checked}
                onchange={() => {
                  uploadError = ''
                  appearance.setBackground('custom')
                }} />
              <span aria-hidden="true" data-scene="custom" class="preview scene">
                <img src={appearance.customBackgroundUrl} alt="" class="size-full object-cover" />
              </span>
              <span class="text-xs font-medium">{m.settings_background_custom()}</span>
              {#if checked}
                <span aria-hidden="true" class="indicator"><CheckIcon strokeWidth={3} /></span>
              {/if}
            </label>
          {:else}
            <button
              type="button"
              class="choice upload-choice"
              disabled={uploading || removing}
              onclick={() => fileInput.click()}>
              <span aria-hidden="true" data-scene="upload" class="preview scene upload-preview">
                {#if uploading}
                  <Spinner class="size-4 text-muted-foreground" />
                {:else}
                  <UploadIcon class="size-4 text-muted-foreground" />
                {/if}
              </span>
              <span class="text-xs font-medium">{m.settings_background_upload()}</span>
            </button>
          {/if}
        </Field.Set>
        <input
          bind:this={fileInput}
          type="file"
          accept={CUSTOM_BACKGROUND_FORMATS.join(',')}
          hidden
          aria-label={appearance.hasCustomBackground ? m.settings_background_replace() : m.settings_background_upload()}
          onchange={selectBackgroundFile} />
        {#if appearance.hasCustomBackground}
          <div class="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={uploading || removing}
              onclick={() => fileInput.click()}>
              {#if uploading}<Spinner data-icon="inline-start" />{:else}<UploadIcon data-icon="inline-start" />{/if}
              {m.settings_background_replace()}
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={uploading || removing}
              onclick={removeCustomBackground}>
              <Trash2Icon data-icon="inline-start" />
              {m.settings_background_remove()}
            </Button>
          </div>
        {/if}
        {#if uploadError}<Field.FieldError role="alert">{uploadError}</Field.FieldError>{/if}
      </div>
    {/snippet}
  </SettingRow>
  <SettingRow title={m.locale_language_label()}>
    <SegmentedControl
      id="interface-language"
      options={languageOptions}
      value={localeState.current}
      onValueChange={(value: Locale) => localeState.set(value)}
      ariaLabel={m.locale_language_label()} />
  </SettingRow>
</SettingsSection>

<style>
.choice {
  position: relative;
  display: grid;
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
  border-color: var(--primary);
  box-shadow: inset 0 0 0 1px var(--primary);
  color: var(--accent-foreground);
  background: var(--accent);
}

.choice:has(:focus-visible),
.choice:focus-visible {
  outline: 2px solid var(--ring);
  outline-offset: 2px;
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

.upload-preview {
  display: grid;
  place-items: center;
}

.indicator {
  position: absolute;
  top: 0.375rem;
  right: 0.375rem;
  width: 1.125rem;
  height: 1.125rem;
  padding: 0.125rem;
  border-radius: 50%;
  background: var(--primary);
  color: var(--primary-foreground);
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

.swatch {
  position: relative;
  display: inline-grid;
  place-items: center;
  width: 1.75rem;
  height: 1.75rem;
  border-radius: 999px;
  background: var(--primary);
  color: var(--primary-foreground);
  box-shadow: inset 0 0 0 1px color-mix(in oklab, var(--foreground) 16%, transparent);
  cursor: pointer;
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
    0 0 0 4px var(--primary);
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
