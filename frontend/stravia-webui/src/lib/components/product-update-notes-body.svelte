<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import { createQuery } from '@tanstack/svelte-query'

import { productUpdateNotesQueryOptions } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import MarkdownContent from '#lib/components/markdown-content.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { localeState } from '#lib/localization.svelte.js'
import { openExternalUrl } from '#lib/open-external.js'
import { formatVersionLabel, selectReleaseNotesLocale, type UpdateChannel } from '#lib/product-update.svelte.js'
import { cn } from '#lib/utils.js'

let {
  targetVersion,
  channel = 'release',
  enabled = true,
  releaseUrl = null,
  maxHeightClass,
  variant = 'compact',
}: {
  targetVersion?: string
  channel?: UpdateChannel
  enabled?: boolean
  releaseUrl?: string | null
  maxHeightClass?: string
  variant?: 'compact' | 'document'
} = $props()

const notesQuery = createQuery(() => productUpdateNotesQueryOptions(channel, targetVersion, enabled))
const currentLocale = $derived(localeState.current)

function formatPublishedDate(publishedAt: string, locale: string): string | null {
  if (!publishedAt) return null
  const date = new Date(publishedAt)
  if (Number.isNaN(date.getTime())) return null
  try {
    return new Intl.DateTimeFormat(locale, { dateStyle: 'medium' }).format(date)
  } catch {
    return new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' }).format(date)
  }
}

function fallbackLabel(locale: string): string {
  if (locale.toLowerCase().startsWith('en')) return m.settings_update_notes_fallback_en()
  return m.settings_update_notes_fallback_other({ locale })
}

const localizedEntries = $derived.by(() =>
  (notesQuery.data?.entries ?? []).map((entry) => ({
    entry,
    selected: selectReleaseNotesLocale(entry, currentLocale),
    publishedDate: formatPublishedDate(entry.published_at, currentLocale),
  })),
)

const hasRenderableNotes = $derived(
  localizedEntries.length > 0 && localizedEntries.some((item) => item.selected.markdown.trim().length > 0),
)
</script>

{#if enabled}
  {#if notesQuery.isPending}
    <div
      role="status"
      class={cn(
        'flex items-center gap-2 text-sm text-muted-foreground',
        maxHeightClass
          ? 'rounded-lg border border-border/70 bg-background/60 px-3.5 py-3 dark:bg-background/35'
          : 'py-2',
      )}>
      <Spinner />
      <span>{m.settings_update_notes_loading()}</span>
    </div>
  {:else if notesQuery.isError}
    <RequestFailure
      title={m.settings_update_notes_load_failed()}
      message={localizeBackendErrorMessage(notesQuery.error)}>
      <div class="flex flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={notesQuery.isFetching}
          onclick={() => void notesQuery.refetch()}>
          {#if notesQuery.isFetching}<Spinner data-icon="inline-start" />{/if}
          {m.common_retry()}
        </Button>
        {#if releaseUrl}
          {@const externalUrl = releaseUrl}
          <Button type="button" variant="outline" size="sm" onclick={() => void openExternalUrl(externalUrl)}>
            <ExternalLinkIcon data-icon="inline-start" />{m.settings_update_view_on_github()}
          </Button>
        {/if}
      </div>
    </RequestFailure>
  {:else if !hasRenderableNotes}
    <div
      class={cn(
        'flex flex-col items-start gap-2.5 text-sm text-muted-foreground',
        maxHeightClass
          ? 'rounded-lg border border-border/70 bg-background/60 px-3.5 py-3 dark:bg-background/35'
          : 'py-1',
      )}>
      <p>{m.settings_update_notes_empty()}</p>
      {#if releaseUrl}
        {@const externalUrl = releaseUrl}
        <Button type="button" variant="outline" size="sm" onclick={() => void openExternalUrl(externalUrl)}>
          <ExternalLinkIcon data-icon="inline-start" />{m.settings_update_view_on_github()}
        </Button>
      {/if}
    </div>
  {:else}
    <div
      class={cn(
        'min-w-0 divide-y divide-border/60',
        maxHeightClass &&
          'overflow-y-auto overscroll-contain rounded-lg border border-border/70 bg-background/60 dark:bg-background/35',
        maxHeightClass,
      )}>
      {#each localizedEntries as item (item.entry.tag_name || item.entry.version)}
        <article
          class={cn('flex min-w-0 flex-col gap-2', maxHeightClass ? 'px-3.5 py-3' : 'py-4 first:pt-0 last:pb-0')}>
          <header class="flex min-w-0 flex-wrap items-center justify-between gap-x-3 gap-y-1">
            <div class="flex min-w-0 flex-wrap items-center gap-2">
              <h3 class="font-technical text-sm font-semibold tracking-tight text-foreground tabular-nums">
                {formatVersionLabel(item.entry.version)}
              </h3>
              {#if item.entry.prerelease}
                <Badge variant="secondary">{m.settings_update_channel_beta()}</Badge>
              {/if}
              {#if item.selected.fallback}
                <Badge variant="outline">{fallbackLabel(item.selected.locale)}</Badge>
              {/if}
            </div>
            {#if item.publishedDate}
              <time
                datetime={item.entry.published_at}
                class="font-technical text-xs text-muted-foreground tabular-nums">
                {item.publishedDate}
              </time>
            {/if}
          </header>
          {#if item.selected.markdown.trim().length > 0}
            <div class="release-notes-markdown min-w-0 text-sm text-foreground" lang={item.selected.locale}>
              <MarkdownContent text={item.selected.markdown} minimumHeadingLevel={2} {variant} />
            </div>
          {:else}
            <p class="text-sm text-muted-foreground">{m.settings_update_notes_empty()}</p>
          {/if}
        </article>
      {/each}
    </div>
  {/if}
{/if}

<style>
.release-notes-markdown :global(:is(h2, h3, h4, h5, h6)) {
  margin-block: 0.75rem 0.3rem;
  color: var(--foreground);
}
.release-notes-markdown :global(.markdown-rendered-block:first-child > :is(h2, h3, h4, h5, h6):first-child) {
  margin-top: 0;
}
.release-notes-markdown :global(li + li) {
  margin-top: 0.2rem;
}
.release-notes-markdown :global(code) {
  border-radius: 4px;
  padding: 0.05rem 0.3rem;
  font-size: 0.92em;
}
.release-notes-markdown :global(pre) {
  border-radius: var(--radius-md);
  background: color-mix(in oklab, var(--muted) 65%, transparent);
  padding: 0.5rem 0.65rem;
  overflow-x: auto;
}
.release-notes-markdown :global(pre > code) {
  background: transparent;
  padding: 0;
}
.release-notes-markdown :global(hr) {
  border: 0;
  border-top: 1px solid var(--border);
  margin-block: 0.75rem;
}
</style>
