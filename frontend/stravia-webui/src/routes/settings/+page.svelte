<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { page } from '$app/state'
import { afterNavigate } from '$app/navigation'
import { createQuery } from '@tanstack/svelte-query'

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
import ExtensionSettings from '#lib/components/settings/extension-settings.svelte'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import SettingsNav from '#lib/components/settings/settings-nav.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import ProductUpdateSettings from '#lib/components/product-update-settings.svelte'
import RpmManagement from '#lib/components/rpm-management.svelte'
import { resolveSettingsGroup, settingsGroupLabels } from '#lib/settings-groups.js'

// 行内输入的未保存草稿：切换分组或离开设置页前确认，没有草稿时不打扰。
const inlineDrafts = provideInlineDraftRegistry()
const guard = new DraftGuard({ dirty: () => inlineDrafts.dirty, busy: () => inlineDrafts.busy })

const requested = $derived(page.url.searchParams.get('view'))
const group = $derived(resolveSettingsGroup(requested))

// 与壳层共用能力查询缓存：社区版构建不注册扩展模块，仅在扩展贡献非空时渲染插槽与分组。
const extensions = ensureBuildExtensionsRegistered()
const capabilitiesQuery = createQuery(() => capabilitiesQueryOptions())
const capabilities = $derived(capabilitiesQuery.data?.capabilities ?? [])
const hasBrowserCapability = $derived(hasBrowserCapabilitySignal({ capabilities }))

const extensionSettingsGroups = $derived(
  extensions
    .activeSettingsGroups(capabilities)
    .map((item) => ({ id: item.id, label: item.label().trim(), description: item.description?.().trim() }))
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

function focusHeading(heading: HTMLHeadingElement) {
  heading.focus({ preventScroll: true })
  heading.scrollIntoView({ block: 'start' })
}

// The shell scrolls independently of the document. Reset it only after a
// category navigation succeeds, never while a dirty draft is still pending.
afterNavigate(({ from, shallow }) => {
  if (!shallow && from && !page.url.hash) categories.closest('.shell-main')?.scrollTo({ top: 0 })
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

{#snippet extensionGroup(item: (typeof extensionSettingsGroups)[number])}
  {@const slotName = `settings:${item.id}`}
  <ExtensionSettings group={item} {slotName} contributions={extensions.activeSlots(capabilities, slotName)} />
{/snippet}

<RoutePage class="route-tabbed">
  <PageHeader title={m.settings_settings()} />

  <div class="route-tab-bar settings-categories" bind:this={categories} bind:offsetHeight={navHeight}>
    <SettingsNav current={group} />
  </div>
  <div class="content-column settings-column" style:--category-height={navHeight + 'px'}>
    {#if activeExtensionGroup}
      {@render extensionGroup(activeExtensionGroup)}
    {:else if group === 'general'}
      <ExtensionSettings
        slotName="settings:general:top"
        contributions={extensions.activeSlots(capabilities, 'settings:general:top')} />
      <CurrencySettings />
      <PlatformLlmSettings />
      <PlatformToolDisplaySettings />
      <ProductUpdateSettings />
      <AboutSettings />
      {#each extensionSettingsGroups as extGroup (extGroup.id)}
        {@render extensionGroup(extGroup)}
      {/each}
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
</RoutePage>

<DraftDiscardDialog {guard} />

<style>
.settings-categories {
  position: sticky;
  top: 0;
  z-index: 1;
  container-type: scroll-state;
}

/* 吸顶时连同壳层上边距一起模糊，避免正文穿过标签栏。旧版 WebView 保留模糊。 */
.settings-categories::before {
  content: '';
  position: absolute;
  inset: calc(-1 * var(--page-inset)) 0 0;
  z-index: -1;
  backdrop-filter: blur(12px);
}

@container scroll-state(stuck: none) {
  .settings-categories::before {
    content: none;
  }
}

.settings-column {
  display: flex;
  flex-direction: column;
  gap: 1.5rem;
  overflow-wrap: anywhere;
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

@container route-page (width < 24rem) {
  .settings-column {
    --settings-row-inset: 0px;
    gap: 1rem;
  }
}

@container route-page (width < 18rem) {
  .settings-column :global([data-slot='setting-row-control']) {
    flex-wrap: wrap;
  }

  .settings-categories {
    position: static;
  }

  .settings-categories::before {
    content: none;
  }
}

/* 键盘聚焦和锚点定位时让出吸顶导航的实际高度。 */
@container route-page (width >= 18rem) {
  .settings-column :global(:is(section, h2, button, input, a, [tabindex])) {
    scroll-margin-block-start: calc(var(--category-height) + 1rem);
  }
}

@container route-page (width >= 48rem) {
  .settings-column {
    --settings-row-inset: 0px;
  }
}
</style>
