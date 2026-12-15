<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { page } from '$app/state'
import { afterNavigate } from '$app/navigation'
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import ChevronDownIcon from '@lucide/svelte/icons/chevron-down'
import { Button } from '#lib/components/ui/button/index.js'
import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js'

import { capabilitiesQueryOptions, isTauri } from '#lib/admin-client.js'
import { hasBrowserCapabilitySignal } from '#lib/desktop-worker.js'
import { experimentalFeatures } from '#lib/experimental-features.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import { provideInlineDraftRegistry } from '#lib/inline-draft-registry.svelte.js'
import AboutSettings from '#lib/components/settings/about-settings.svelte'
import ArtifactSettings from '#lib/components/settings/artifact-settings.svelte'
import CurrencySettings from '#lib/components/settings/currency-settings.svelte'
import DesktopServiceSettings from '#lib/components/settings/desktop-service-settings.svelte'
import DesktopWorkerRuntimeSettings from '#lib/components/settings/desktop-worker-runtime-settings.svelte'
import DiagnosticsSettings from '#lib/components/settings/diagnostics-settings.svelte'
import PlatformLlmSettings from '#lib/components/settings/platform-llm-settings.svelte'
import PlatformToolDisplaySettings from '#lib/components/settings/platform-tool-display-settings.svelte'
import ProxySettings from '#lib/components/settings/proxy-settings.svelte'
import RequestHistorySettings from '#lib/components/settings/request-history-settings.svelte'
import { provideSettingsSections } from '#lib/components/settings/section-index.js'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import SettingsNav from '#lib/components/settings/settings-nav.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import ProductUpdateSettings from '#lib/components/product-update-settings.svelte'
import RpmManagement from '#lib/components/rpm-management.svelte'
import { resolveSettingsGroup, settingsGroupLabels } from '#lib/settings-groups.js'

// 行内输入的未保存草稿：切换分组或离开设置页前确认，没有草稿时不打扰。
const inlineDrafts = provideInlineDraftRegistry()
const guard = new DraftGuard({ dirty: () => inlineDrafts.dirty, busy: () => false })

const requested = $derived(page.url.searchParams.get('view'))
const group = $derived(resolveSettingsGroup(requested))

// 与壳层共用能力查询缓存：社区版构建不注册扩展模块，仅在扩展贡献非空时渲染插槽与分组。
const extensions = ensureBuildExtensionsRegistered()
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const hasBrowserCapability = $derived(hasBrowserCapabilitySignal({ capabilities }))

interface RenderableSlotContribution {
  id: string
  title: string | null
  description: string | null
  href?: string
}

interface RenderableExtensionSettingsGroup {
  id: string
  label: string
  description: string | null
  slots: RenderableSlotContribution[]
}

function renderableSlots(slot: string): RenderableSlotContribution[] {
  return extensions
    .activeSlots(capabilities, slot)
    .map((contribution) => ({
      id: contribution.id,
      title: contribution.title?.().trim() || null,
      description: contribution.description?.().trim() || null,
      href: contribution.href,
    }))
    .filter((contribution) => contribution.title !== null || contribution.description !== null)
}

const generalTopSlots = $derived(renderableSlots('settings:general:top'))
const extensionSettingsGroups = $derived.by((): RenderableExtensionSettingsGroup[] =>
  extensions
    .activeSettingsGroups(capabilities)
    .map((item) => ({
      id: item.id,
      label: item.label().trim(),
      description: item.description?.().trim() || null,
      slots: renderableSlots(`settings:${item.id}`),
    }))
    .filter((item) => item.label.length > 0),
)
const activeExtensionGroup = $derived(
  requested ? (extensionSettingsGroups.find((item) => item.id === requested) ?? null) : null,
)
const groupTitle = $derived(activeExtensionGroup ? activeExtensionGroup.label : settingsGroupLabels[group]())

const sections = provideSettingsSections()
let categories: HTMLDivElement
let navHeight = $state(0)
const navReady = $derived(navHeight > 0)
let jumpTarget: HTMLHeadingElement | undefined

function focusHeading(heading: HTMLHeadingElement) {
  heading.focus({ preventScroll: true })
  heading.scrollIntoView({ block: 'start' })
}

// The shell scrolls independently of the document. Reset it only after a
// category navigation succeeds, never while a dirty draft is still pending.
afterNavigate(({ from, shallow }) => {
  if (!shallow && from && !page.url.hash) categories.closest('main')?.scrollTo({ top: 0 })
})

// Wait for the host-specific target of a deep link to mount.
$effect(() => {
  const hash = page.url.hash.slice(1)
  const section = hash && sections.get(hash)
  if (!section || !navReady) return
  const frame = requestAnimationFrame(() => focusHeading(section.heading))
  return () => cancelAnimationFrame(frame)
})
</script>

<svelte:head><title>{groupTitle} · {m.settings_settings()} · Stravia</title></svelte:head>

{#snippet extensionSlotList(slotName: string, items: readonly RenderableSlotContribution[])}
  {#if items.length > 0}
    <div class="flex min-w-0 flex-col gap-2" data-extension-slot={slotName}>
      {#each items as contribution (contribution.id)}
        <div
          class="flex min-w-0 flex-col gap-0.5 border-t py-2.5 text-sm"
          data-extension-contribution={contribution.id}>
          {#if contribution.title && contribution.href}
            <a
              class="w-fit font-medium break-words text-pretty text-primary underline-offset-4 hover:underline"
              href={resolve(contribution.href)}>
              {contribution.title}
            </a>
          {:else if contribution.title}
            <p class="font-medium break-words text-pretty">{contribution.title}</p>
          {/if}
          {#if contribution.description}
            {#if !contribution.title && contribution.href}
              <a
                class="w-fit text-xs break-words text-pretty text-primary underline-offset-4 hover:underline"
                href={resolve(contribution.href)}>
                {contribution.description}
              </a>
            {:else}
              <p class="text-xs break-words text-pretty text-muted-foreground">{contribution.description}</p>
            {/if}
          {/if}
        </div>
      {/each}
    </div>
  {/if}
{/snippet}

{#snippet extensionSettingsGroupSection(extGroup: RenderableExtensionSettingsGroup)}
  <SettingsSection id={extGroup.id} title={extGroup.label}>
    {#if extGroup.description || extGroup.slots.length > 0}
      <div class="flex min-w-0 flex-col gap-2 p-4" data-extension-settings-group={extGroup.id}>
        {#if extGroup.description}
          <p class="text-sm break-words text-pretty text-muted-foreground">{extGroup.description}</p>
        {/if}
        {@render extensionSlotList(`settings:${extGroup.id}`, extGroup.slots)}
      </div>
    {/if}
  </SettingsSection>
{/snippet}

<RoutePage variant="settings" class="settings-page">
  <PageHeader title={m.settings_settings()}>
    {#snippet meta()}
      {#if sections.size > 1}
        <DropdownMenu.Root>
          <DropdownMenu.Trigger>
            {#snippet child({ props })}
              <Button
                {...props}
                variant="outline"
                class="h-auto min-h-8 max-w-full shrink wrap-anywhere whitespace-normal pointer-coarse:min-h-11">
                {m.settings_jump_section()}<ChevronDownIcon data-icon="inline-end" />
              </Button>
            {/snippet}
          </DropdownMenu.Trigger>
          <DropdownMenu.Content
            class="max-h-(--bits-dropdown-menu-content-available-height) w-fit max-w-[calc(100vw-2rem)]"
            onCloseAutoFocus={(event: Event) => {
              if (!jumpTarget) return
              event.preventDefault()
              focusHeading(jumpTarget)
              jumpTarget = undefined
            }}>
            <DropdownMenu.Group>
              {#each sections as [id, section] (id)}
                <DropdownMenu.Item
                  class="wrap-anywhere pointer-coarse:min-h-11"
                  onSelect={() => {
                    jumpTarget = section.heading
                  }}>
                  {section.title}
                </DropdownMenu.Item>
              {/each}
            </DropdownMenu.Group>
          </DropdownMenu.Content>
        </DropdownMenu.Root>
      {/if}
    {/snippet}
  </PageHeader>

  <div class="settings-layout">
    <div class="settings-categories" bind:this={categories} bind:clientHeight={navHeight}>
      <SettingsNav current={group} />
    </div>
    <div class="settings-column" style:--category-height={navHeight + 'px'}>
      {#if activeExtensionGroup}
        {@render extensionSettingsGroupSection(activeExtensionGroup)}
      {:else if group === 'general'}
        {@render extensionSlotList('settings:general:top', generalTopSlots)}
        <CurrencySettings />
        <PlatformLlmSettings />
        <PlatformToolDisplaySettings />
        <ProductUpdateSettings />
        <AboutSettings />
        {#if extensionSettingsGroups.length > 0}
          {#each extensionSettingsGroups as extGroup (extGroup.id)}
            {@render extensionSettingsGroupSection(extGroup)}
          {/each}
        {/if}
      {:else if group === 'network'}
        <ProxySettings />
        {#if isTauri}<DesktopServiceSettings />{/if}
      {:else if group === 'data'}
        <RequestHistorySettings />
        <ArtifactSettings />
        {#if isTauri && experimentalFeatures.isEnabled('workers')}<DesktopWorkerRuntimeSettings
            {hasBrowserCapability} />{/if}
      {:else}
        <RpmManagement />
        <DiagnosticsSettings />
      {/if}
    </div>
  </div>
</RoutePage>

<DraftDiscardDialog {guard} />

<style>
/* 窄时页签在页头下方，设置列居中；宽时导航与设置列作为一组居中，页头与导航左缘对齐。 */
.settings-layout {
  display: flex;
  min-width: 0;
  flex-direction: column;
  gap: 1.5rem;
}

.settings-categories {
  position: sticky;
  top: 0;
  z-index: 1;
  flex: none;
  background: var(--background);
}

.settings-column {
  display: flex;
  width: 100%;
  min-width: 0;
  max-width: var(--content-column-max-width);
  flex-direction: column;
  gap: 1.75rem;
  overflow-wrap: anywhere;
}

:global(.settings-page .route-page-header > div) {
  max-width: 100%;
}

.settings-column
  :global(:is([data-slot='button'], [data-slot='popover-trigger'], [data-slot='dropdown-menu-trigger'])) {
  max-width: 100%;
  min-height: min-content;
  white-space: normal;
  overflow-wrap: anywhere;
}

@media (pointer: coarse) {
  .settings-column :global(:is(button, input, [data-slot='button'])) {
    min-height: 44px;
    min-width: 44px;
  }

  .settings-column :global([data-slot='field-hint']) {
    margin-block: -0.5rem;
  }

  .settings-column :global([data-slot='setting-row']) {
    padding-block: 0.5rem;
  }
}

@container route-page (width < 18rem) {
  .settings-column {
    --settings-row-inset: 0px;
  }

  .settings-column :global([data-slot='setting-row-control']) {
    flex-wrap: wrap;
  }

  .settings-categories {
    position: static;
  }
}

/* Include all wrapped rows of pinned tabs in keyboard and section scrolling. */
@container route-page (18rem <= width < 64rem) {
  .settings-column :global(:is(section, h2, button, input, a, [tabindex])) {
    scroll-margin-block-start: calc(var(--category-height) + 1rem);
  }
}

@container route-page (width >= 48rem) {
  :global(.settings-page .route-page-header h1) {
    font-size: 1.375rem;
  }

  .settings-column {
    --settings-row-inset: 0px;
  }
}

/* 导航形态随 route 容器宽度切换：不小于 64rem 时纵向导航在左，设置列保持设置列宽度。 */
@container route-page (min-width: 64rem) {
  :global(.settings-page > .route-page-header),
  .settings-layout {
    --settings-nav-width: 12rem;
    --settings-layout-gap: 1.75rem;
    --route-column-width: calc(
      var(--settings-nav-width) + var(--settings-layout-gap) + var(--content-column-max-width)
    );
  }

  .settings-layout {
    flex-direction: row;
    align-items: flex-start;
    gap: var(--settings-layout-gap);
  }

  .settings-column {
    flex: 1;
  }
}
</style>
