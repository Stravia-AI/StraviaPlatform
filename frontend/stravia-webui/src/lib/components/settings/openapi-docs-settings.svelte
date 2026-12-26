<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import CheckIcon from '@lucide/svelte/icons/check'
import CopyIcon from '@lucide/svelte/icons/copy'
import { onDestroy } from 'svelte'
import { toast } from 'svelte-sonner'

import { isTauri } from '#lib/admin-client.js'
import { copyText } from '#lib/clipboard.js'
import { openExternalUrl } from '#lib/open-external.js'
import { initialOpenApiDocsUrls, openapiDocsUrlsQueryKey, resolveOpenApiDocsUrls } from '#lib/openapi-docs.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

type UrlTarget = 'interactive' | 'spec'

const baseId = $props.id()
const interactiveInputId = `${baseId}-interactive`
const specInputId = `${baseId}-spec`

const initialUrls = initialOpenApiDocsUrls()
const urlsQuery = createQuery(() => ({
  queryKey: openapiDocsUrlsQueryKey,
  queryFn: resolveOpenApiDocsUrls,
  enabled: initialUrls === null,
  staleTime: 0,
}))

const urls = $derived(initialUrls ?? urlsQuery.data ?? null)

let copiedTarget = $state<UrlTarget | null>(null)
let copiedTimer: ReturnType<typeof setTimeout> | undefined
let disposed = false

onDestroy(() => {
  disposed = true
  clearTimeout(copiedTimer)
})

async function copyUrl(target: UrlTarget, url: string, trigger: HTMLElement): Promise<void> {
  try {
    await copyText(url, trigger)
    if (disposed) return
    copiedTarget = target
    clearTimeout(copiedTimer)
    copiedTimer = setTimeout(() => {
      copiedTarget = null
    }, 1600)
    toast.success(m.settings_openapi_url_copied())
  } catch {
    if (disposed) return
    toast.error(m.common_not_copy_clipboard())
  }
}

async function openUrl(url: string): Promise<void> {
  try {
    await openExternalUrl(url)
  } catch {
    if (disposed) return
    toast.error(m.settings_openapi_open_failed())
  }
}
</script>

{#snippet urlControl(target: UrlTarget, inputId: string, url: string | undefined)}
  {#if url}
    <InputGroup.Root class="w-full min-w-0">
      <InputGroup.Input
        id={inputId}
        readonly
        value={url}
        class="font-technical text-xs text-foreground select-all"
        onclick={(event: MouseEvent & { currentTarget: HTMLInputElement }) => {
          event.currentTarget.select()
        }} />
      <InputGroup.Addon align="inline-end">
        <InputGroup.Button
          size="icon-sm"
          aria-label={m.settings_openapi_copy_url()}
          title={m.settings_openapi_copy_url()}
          onclick={(event: MouseEvent & { currentTarget: HTMLElement }) =>
            void copyUrl(target, url, event.currentTarget)}>
          {#if copiedTarget === target}
            <CheckIcon class="text-primary" />
          {:else}
            <CopyIcon />
          {/if}
        </InputGroup.Button>
        <InputGroup.Button
          size="icon-sm"
          aria-label={m.settings_openapi_open_new_window()}
          title={m.settings_openapi_open_new_window()}
          onclick={() => void openUrl(url)}>
          <ArrowUpRightIcon />
        </InputGroup.Button>
      </InputGroup.Addon>
    </InputGroup.Root>
  {:else if urlsQuery.isError}
    <p class="text-sm text-muted-foreground">{m.settings_openapi_url_unavailable()}</p>
  {:else}
    <Skeleton class="h-9 w-full" />
  {/if}
{/snippet}

<SettingsSection id="openapi-docs" title={m.settings_openapi_title()}>
  <SettingRow
    layout="stacked"
    title={m.settings_openapi_interactive_docs()}
    labelFor={interactiveInputId}
    description={isTauri
      ? m.settings_openapi_interactive_docs_description_desktop()
      : m.settings_openapi_interactive_docs_description_server()}>
    {@render urlControl('interactive', interactiveInputId, urls?.interactiveDocsUrl)}
  </SettingRow>
  <SettingRow
    layout="stacked"
    title={m.settings_openapi_spec_json()}
    labelFor={specInputId}
    description={m.settings_openapi_spec_json_description()}>
    {@render urlControl('spec', specInputId, urls?.specJsonUrl)}
  </SettingRow>
</SettingsSection>
