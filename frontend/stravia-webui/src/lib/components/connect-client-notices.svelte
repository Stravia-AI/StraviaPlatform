<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'

import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import type { CapabilityStatus } from '#lib/capability-status.js'
import {
  cliToolSupportsWebSearchNotice,
  connectWebSearchNoticeState,
  isNonLoopbackHttpUrl,
  type CliToolId,
} from '#lib/connect.js'
import type { ApiKey } from '#lib/types.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'

const project = getProjectWorkspace()
const CODEX_DISABLE_WEB_SEARCH_LINE = 'web_search = "disabled"'

interface Props {
  toolId: CliToolId
  toolName: string
  host: string
  apiKey: ApiKey | undefined
  webSearchStatus: CapabilityStatus
  onNavigate: () => void
}

let { toolId, toolName, host, apiKey, webSearchStatus, onNavigate }: Props = $props()

const showAntigravityHttpsWarning = $derived(toolId === 'antigravity' && isNonLoopbackHttpUrl(host))
const supportsWebSearchNotice = $derived(cliToolSupportsWebSearchNotice(toolId))
const searchState = $derived(supportsWebSearchNotice ? connectWebSearchNoticeState(webSearchStatus, apiKey) : undefined)
const isWarningState = $derived(
  searchState === 'missing_both' || searchState === 'missing_platform' || searchState === 'missing_key',
)
const showOpenWebSearchAction = $derived(searchState === 'missing_both' || searchState === 'missing_platform')
const showEditKeyAction = $derived(
  (searchState === 'missing_both' || searchState === 'missing_key') && apiKey !== undefined,
)

const webSearchTitle = $derived.by(() => {
  if (!isWarningState) return m.connect_web_search_requirements_title()
  return toolId === 'codex-cli'
    ? m.connect_codex_web_search_not_ready_title()
    : m.connect_client_web_search_not_ready_title()
})

const webSearchDescription = $derived.by(() => {
  if (toolId === 'codex-cli') {
    if (searchState === 'missing_both') return m.connect_codex_web_search_missing_both()
    if (searchState === 'missing_platform') return m.connect_codex_web_search_missing_platform()
    if (searchState === 'missing_key') return m.connect_codex_web_search_missing_key()
    return m.connect_codex_web_search_unknown()
  }
  if (searchState === 'missing_both') return m.connect_client_web_search_missing_both({ client: toolName })
  if (searchState === 'missing_platform') return m.connect_client_web_search_missing_platform({ client: toolName })
  if (searchState === 'missing_key') return m.connect_client_web_search_missing_key({ client: toolName })
  return m.connect_client_web_search_unknown({ client: toolName })
})
</script>

{#if showAntigravityHttpsWarning || (supportsWebSearchNotice && searchState !== 'loading')}
  <div data-slot="connect-client-notices" class="mt-4 flex flex-col gap-3">
    {#if showAntigravityHttpsWarning}
      <Alert.Root variant="warning" role="status">
        <Alert.Title>{m.connect_antigravity_https_required_title()}</Alert.Title>
        <Alert.Description class="flex flex-col gap-2 [&_p:not(:last-child)]:mb-0">
          <p>{m.connect_antigravity_https_required_description()}</p>
          <div class="inline-flex w-fit max-w-full rounded-md border border-border/80 bg-muted/50 px-2 py-1">
            <TechnicalValue value={host} />
          </div>
        </Alert.Description>
      </Alert.Root>
    {/if}

    {#if supportsWebSearchNotice && searchState && searchState !== 'loading'}
      {#if searchState === 'ready'}
        <div class="flex flex-col gap-2">
          <StatusIndicator tone="healthy" label={m.connect_web_search_ready()} />
          {#if toolId === 'codex-cli'}
            <div class="flex flex-col gap-1.5 text-xs text-muted-foreground">
              <p class="text-pretty">{m.connect_codex_web_search_disable_hint()}</p>
              <div
                class="inline-flex w-fit max-w-full rounded-md border border-border/80 bg-muted/50 px-2 py-0.5 text-foreground">
                <TechnicalValue value={CODEX_DISABLE_WEB_SEARCH_LINE} copyable />
              </div>
            </div>
          {/if}
        </div>
      {:else}
        <Alert.Root variant={isWarningState ? 'warning' : 'default'} role="status">
          <Alert.Title>{webSearchTitle}</Alert.Title>
          <Alert.Description class="flex flex-col gap-2 [&_p:not(:last-child)]:mb-0">
            <p>{webSearchDescription}</p>
            {#if showOpenWebSearchAction || showEditKeyAction}
              <div class="flex flex-wrap gap-1.5">
                {#if showOpenWebSearchAction}
                  <Button
                    variant="outline"
                    size="sm"
                    class="no-underline!"
                    href={resolve(projectPath(project().id, 'features/web-search'))}
                    onclick={onNavigate}>
                    {m.connect_open_web_search()}
                  </Button>
                {/if}
                {#if showEditKeyAction && apiKey}
                  <Button
                    variant="outline"
                    size="sm"
                    class="no-underline!"
                    href={resolve(projectPath(project().id, 'api-keys') + '?edit=' + encodeURIComponent(apiKey.id))}
                    onclick={onNavigate}>
                    {m.connect_edit_key_web_search()}
                  </Button>
                {/if}
              </div>
            {/if}
            {#if toolId === 'codex-cli'}
              <div class="flex flex-col gap-1.5 border-t border-border/60 pt-2">
                <p class="text-xs text-muted-foreground">{m.connect_codex_web_search_disable_hint()}</p>
                <div
                  class="inline-flex w-fit max-w-full rounded-md border border-border/80 bg-muted/50 px-2 py-0.5 text-foreground">
                  <TechnicalValue value={CODEX_DISABLE_WEB_SEARCH_LINE} copyable />
                </div>
              </div>
            {/if}
          </Alert.Description>
        </Alert.Root>
      {/if}
    {/if}
  </div>
{/if}
