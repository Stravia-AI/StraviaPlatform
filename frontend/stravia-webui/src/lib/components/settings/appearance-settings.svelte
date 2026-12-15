<script lang="ts">
import CheckIcon from '@lucide/svelte/icons/check'
import { setMode, userPrefersMode } from 'mode-watcher'

import { backgrounds, palettes } from '#lib/appearance.js'
import { appearance } from '#lib/appearance.svelte.js'
import * as Field from '#lib/components/ui/field/index.js'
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
      <Field.Set aria-labelledby={titleId} class="grid w-full max-w-[19rem] min-w-0 grid-cols-2 gap-2.5">
        {#each backgrounds as value (value)}
          {@const checked = appearance.background === value}
          <label class="choice">
            <input type="radio" name="background" {value} {checked} onchange={() => appearance.setBackground(value)} />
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
      </Field.Set>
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

.choice:has(:focus-visible) {
  outline: 2px solid var(--ring);
  outline-offset: 2px;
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
