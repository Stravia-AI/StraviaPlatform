<script lang="ts">
import type { MouseEventHandler } from 'svelte/elements'
import ChevronRightIcon from '@lucide/svelte/icons/chevron-right'
import ClipboardCopyIcon from '@lucide/svelte/icons/clipboard-copy'
import DownloadIcon from '@lucide/svelte/icons/download'
import * as m from '#lib/paraglide/messages.js'
import { isTauri } from '#lib/admin-client.js'
import type { ConnectClientApplyPlan } from '#lib/connect-client-apply.js'
import { fileBasename, isExecutableHarnessFile, parseHarnessPreview } from '#lib/connect-harness.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  clientName: string
  clientVersion?: string
  plan: ConnectClientApplyPlan
  upgradeOnly: boolean
  applying: boolean
  installSummary: string
  migrationTitle?: string
  migrationItems?: string[]
  desktopDescription: string
  confirmTitle: string
  applyLabel: string
  confirmApplyLabel: string
  onApply: () => Promise<void>
  onCopy?: (value: string, trigger: HTMLElement) => void
}

let {
  clientName,
  clientVersion,
  plan,
  upgradeOnly,
  applying,
  installSummary,
  migrationTitle,
  migrationItems = [],
  desktopDescription,
  confirmTitle,
  applyLabel,
  confirmApplyLabel,
  onApply,
  onCopy,
}: Props = $props()

let confirming = $state(false)

const parsed = $derived(parseHarnessPreview(plan.preview))
const orderedDownloads = $derived(
  [...(plan.downloads ?? [])].sort(
    (left, right) => Number(isExecutableHarnessFile(left.path)) - Number(isExecutableHarnessFile(right.path)),
  ),
)

function download(filename: string, content: string): void {
  const href = URL.createObjectURL(new Blob([content], { type: 'application/octet-stream' }))
  const anchor = document.createElement('a')
  anchor.href = href
  anchor.download = filename
  anchor.click()
  URL.revokeObjectURL(href)
}

const copyPrimary: MouseEventHandler<HTMLElement> = ({ currentTarget }) => {
  if (parsed.primary) onCopy?.(parsed.primary, currentTarget)
}
</script>

<div data-slot="connect-harness-install" class="flex min-w-0 flex-col gap-5 text-sm text-pretty">
  {#if isTauri}
    <div class="flex flex-col gap-5">
      <div class="grid grid-cols-[1.5rem_minmax(0,1fr)] items-start gap-3">
        <span
          class="font-technical mt-0.5 flex size-6 items-center justify-center rounded-full border border-border bg-card text-xs font-medium text-foreground">
          1
        </span>
        <div class="flex min-w-0 flex-col gap-3">
          <div class="flex min-h-6 flex-wrap items-center justify-between gap-2">
            <h3 class="text-sm font-semibold">
              {upgradeOnly ? m.connect_harness_step_upgrade_local() : m.connect_harness_step_apply_local()}
            </h3>
            {#if clientVersion}
              <span class="font-technical text-xs text-muted-foreground">{clientVersion}</span>
            {/if}
          </div>
          <p class="text-xs leading-relaxed text-muted-foreground">{desktopDescription}</p>
          {#if plan.paths.length}
            <ul
              class="font-technical divide-y divide-border/60 overflow-hidden rounded-xl border border-border/75 bg-card/70 text-xs break-all dark:bg-card/55">
              {#each plan.paths as path (path)}
                <li class="px-3.5 py-2 text-foreground">{path}</li>
              {/each}
            </ul>
          {/if}
          <Button
            class="self-start"
            variant={upgradeOnly ? 'default' : 'outline'}
            disabled={applying}
            onclick={() => (confirming = true)}>
            {#if applying}<Spinner data-icon="inline-start" />{/if}
            {applying ? m.connect_applying() : applyLabel}
          </Button>
          <AlertDialog.Root bind:open={confirming}>
            <AlertDialog.Content>
              <AlertDialog.Header>
                <AlertDialog.Title>{confirmTitle}</AlertDialog.Title>
                <AlertDialog.Description>{desktopDescription}</AlertDialog.Description>
              </AlertDialog.Header>
              <AlertDialog.Footer>
                <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
                <AlertDialog.Action onclick={() => void onApply()}>
                  {confirmApplyLabel}
                </AlertDialog.Action>
              </AlertDialog.Footer>
            </AlertDialog.Content>
          </AlertDialog.Root>
        </div>
      </div>

      <div class="grid grid-cols-[1.5rem_minmax(0,1fr)] items-start gap-3">
        <span
          class="font-technical mt-0.5 flex size-6 items-center justify-center rounded-full border border-border bg-card text-xs font-medium text-foreground">
          2
        </span>
        <div class="flex min-w-0 flex-col gap-2.5">
          <div class="flex min-h-6 flex-wrap items-center justify-between gap-2">
            <h3 class="text-sm font-semibold">{m.connect_harness_step_preview_changes()}</h3>
            {#if onCopy && parsed.primary}
              <Button variant="ghost" size="sm" onclick={copyPrimary}>
                <ClipboardCopyIcon data-icon="inline-start" />{m.common_copy()}
              </Button>
            {/if}
          </div>
          <pre class="route-code-plane shrink-0">{parsed.primary}</pre>
          {#each parsed.executables as executable (executable.path)}
            <details class="group overflow-hidden rounded-lg border border-border/75 bg-card/50 text-xs">
              <summary
                class="flex cursor-pointer list-none items-center justify-between gap-3 px-3 py-2 font-medium text-muted-foreground select-none hover:text-foreground [&::-webkit-details-marker]:hidden">
                <span class="flex min-w-0 items-center gap-1.5">
                  <ChevronRightIcon class="size-3.5 shrink-0 transition-transform duration-150 group-open:rotate-90" />
                  <span class="truncate">
                    {m.connect_harness_view_source({
                      name: parsed.executables.length === 1 ? executable.filename : executable.path,
                    })}
                  </span>
                </span>
                {#if parsed.executables.length === 1 && parsed.extensionDigest}
                  <span class="font-technical shrink-0 text-[11px] text-muted-foreground">
                    sha256: {parsed.extensionDigest}
                  </span>
                {/if}
              </summary>
              <div class="border-t border-border/60">
                <pre class="route-code-plane max-h-72 rounded-none border-0">{executable.content}</pre>
              </div>
            </details>
          {/each}
        </div>
      </div>
    </div>
  {:else}
    <div class="flex flex-col gap-5">
      <div class="grid grid-cols-[1.5rem_minmax(0,1fr)] items-start gap-3">
        <span
          class="font-technical mt-0.5 flex size-6 items-center justify-center rounded-full border border-border bg-card text-xs font-medium text-foreground">
          1
        </span>
        <div class="flex min-w-0 flex-col gap-2.5">
          <div class="flex min-h-6 flex-wrap items-center justify-between gap-2">
            <h3 class="text-sm font-semibold">{m.connect_harness_step_download()}</h3>
            {#if clientVersion}
              <span class="font-technical text-xs text-muted-foreground">{clientVersion}</span>
            {/if}
          </div>
          {#if orderedDownloads.length}
            <div
              class="divide-y divide-border/60 overflow-hidden rounded-xl border border-border/75 bg-card/70 dark:bg-card/55">
              {#each orderedDownloads as file (file.path)}
                {@const name = fileBasename(file.path)}
                {@const executable = isExecutableHarnessFile(file.path)}
                {@const duplicate = orderedDownloads.some(
                  (other) => other !== file && fileBasename(other.path) === name,
                )}
                <div class="flex flex-wrap items-center justify-between gap-3 px-3.5 py-2.5">
                  <div class="flex min-w-0 flex-col gap-0.5">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="font-technical text-xs font-medium text-foreground">{name}</span>
                      {#if executable}
                        <Badge variant="secondary" class="px-1.5 py-0 text-[11px] font-normal">
                          {m.connect_harness_badge_extension()}
                        </Badge>
                      {:else if name === 'stravia.json'}
                        <Badge
                          variant="outline"
                          class="border-warning/35 bg-warning/10 px-1.5 py-0 text-[11px] font-normal text-warning">
                          {m.connect_harness_badge_secret()}
                        </Badge>
                      {/if}
                    </div>
                    <code class="font-technical text-[11.5px] break-all text-muted-foreground">{file.path}</code>
                  </div>
                  <Button
                    aria-label={duplicate ? m.connect_harness_download({ name: file.path }) : undefined}
                    variant="outline"
                    size="sm"
                    onclick={() => download(name, file.content)}>
                    <DownloadIcon data-icon="inline-start" />{m.connect_harness_download({ name })}
                  </Button>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      </div>

      <div class="grid grid-cols-[1.5rem_minmax(0,1fr)] items-start gap-3">
        <span
          class="font-technical mt-0.5 flex size-6 items-center justify-center rounded-full border border-border bg-card text-xs font-medium text-foreground">
          2
        </span>
        <div class="flex min-w-0 flex-col gap-2.5">
          <h3 class="flex min-h-6 items-center text-sm font-semibold">
            {m.connect_harness_step_install({ client: clientName })}
          </h3>
          <p class="text-xs leading-relaxed text-muted-foreground">{installSummary}</p>
          {#if migrationTitle && migrationItems.length}
            <details class="group overflow-hidden rounded-lg border border-border/75 bg-card/50 text-xs">
              <summary
                class="flex cursor-pointer list-none items-center gap-1.5 px-3 py-2 font-medium text-muted-foreground select-none hover:text-foreground [&::-webkit-details-marker]:hidden">
                <ChevronRightIcon class="size-3.5 shrink-0 transition-transform duration-150 group-open:rotate-90" />
                <span>{migrationTitle}</span>
              </summary>
              <ul class="flex flex-col gap-1.5 border-t border-border/60 px-3.5 py-2.5 text-muted-foreground">
                {#each migrationItems as item (item)}
                  <li class="leading-relaxed wrap-anywhere">{item}</li>
                {/each}
              </ul>
            </details>
          {/if}
        </div>
      </div>

      <div class="grid grid-cols-[1.5rem_minmax(0,1fr)] items-start gap-3">
        <span
          class="font-technical mt-0.5 flex size-6 items-center justify-center rounded-full border border-border bg-card text-xs font-medium text-foreground">
          3
        </span>
        <div class="flex min-w-0 flex-col gap-2.5">
          <div class="flex min-h-6 flex-wrap items-center justify-between gap-2">
            <h3 class="text-sm font-semibold">{m.connect_harness_step_preview()}</h3>
            {#if onCopy && parsed.primary}
              <Button variant="ghost" size="sm" onclick={copyPrimary}>
                <ClipboardCopyIcon data-icon="inline-start" />{m.common_copy()}
              </Button>
            {/if}
          </div>
          <pre class="route-code-plane shrink-0">{parsed.primary}</pre>
          {#each parsed.executables as executable (executable.path)}
            <details class="group overflow-hidden rounded-lg border border-border/75 bg-card/50 text-xs">
              <summary
                class="flex cursor-pointer list-none items-center justify-between gap-3 px-3 py-2 font-medium text-muted-foreground select-none hover:text-foreground [&::-webkit-details-marker]:hidden">
                <span class="flex min-w-0 items-center gap-1.5">
                  <ChevronRightIcon class="size-3.5 shrink-0 transition-transform duration-150 group-open:rotate-90" />
                  <span class="truncate">
                    {m.connect_harness_view_source({
                      name: parsed.executables.length === 1 ? executable.filename : executable.path,
                    })}
                  </span>
                </span>
                {#if parsed.executables.length === 1 && parsed.extensionDigest}
                  <span class="font-technical shrink-0 text-[11px] text-muted-foreground">
                    sha256: {parsed.extensionDigest}
                  </span>
                {/if}
              </summary>
              <div class="border-t border-border/60">
                <pre class="route-code-plane max-h-72 rounded-none border-0">{executable.content}</pre>
              </div>
            </details>
          {/each}
        </div>
      </div>
    </div>
  {/if}
</div>
