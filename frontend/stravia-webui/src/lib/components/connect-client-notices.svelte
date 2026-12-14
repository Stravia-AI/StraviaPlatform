<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'

import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import type { CapabilityStatus } from '#lib/capability-status.js'
import { cliToolSupportsWebSearchNotice, isNonLoopbackHttpUrl, type CliToolId } from '#lib/connect.js'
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
  webSearchStatus: CapabilityStatus
  onNavigate: () => void
}

let { toolId, toolName, host, webSearchStatus, onNavigate }: Props = $props()

const showAntigravityHttpsWarning = $derived(toolId === 'antigravity' && isNonLoopbackHttpUrl(host))
const supportsWebSearchNotice = $derived(cliToolSupportsWebSearchNotice(toolId))
const isWarningState = $derived(webSearchStatus === 'disabled')

const webSearchTitle = $derived.by(() => {
  if (!isWarningState) return m.connect_web_search_requirements_title()
  return toolId === 'codex-cli'
    ? m.connect_codex_web_search_not_ready_title()
    : m.connect_client_web_search_not_ready_title()
})

const webSearchDescription = $derived.by(() => {
  if (toolId === 'codex-cli') {
    return isWarningState ? m.connect_codex_web_search_missing_platform() : m.connect_codex_web_search_unknown()
  }
  return isWarningState
    ? m.connect_client_web_search_missing_platform({ client: toolName })
    : m.connect_client_web_search_unknown({ client: toolName })
})
</script>

{#if showAntigravityHttpsWarning || (supportsWebSearchNotice && webSearchStatus !== 'loading')}
  <div data-slot="connect-client-notices" class="flex min-w-0 flex-col gap-3">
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

    {#if supportsWebSearchNotice && webSearchStatus !== 'loading'}
      {#if webSearchStatus === 'enabled'}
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
            {#if isWarningState}
              <Button
                variant="outline"
                size="sm"
                class="w-fit no-underline!"
                href={resolve(projectPath(project().id, 'features/web-search'))}
                onclick={onNavigate}>
                {m.connect_open_web_search()}
              </Button>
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

{#if toolId === 'opencode' || toolId === 'claude-code' || toolId === 'codex-cli'}
  <details class="order-last min-w-0 text-xs leading-relaxed text-muted-foreground">
    <summary class="cursor-pointer py-2 font-medium hover:text-foreground">{m.connect_plugin_tools()}</summary>
    <div class="flex flex-col gap-2 text-pretty [overflow-wrap:anywhere]">
      {#if toolId === 'opencode'}
        <p>{m.connect_plugin_opencode()}</p>
      {/if}
      <p>{m.connect_plugin_scope()}</p>
      {#if toolId === 'codex-cli'}
        <p>{m.connect_plugin_codex()}</p>
        <code class="font-technical text-foreground">X-Stravia-Skip-Injection = "web_search.query"</code>
      {:else}
        {#if toolId === 'claude-code'}
          <p>{m.connect_plugin_claude()}</p>
        {/if}
        <code class="font-technical text-foreground">X-Stravia-Skip-Injection: web_search.query</code>
      {/if}
      <p>{m.connect_plugin_static()}</p>
      <p>{m.connect_plugin_reconnect()}</p>
    </div>
  </details>
{/if}
