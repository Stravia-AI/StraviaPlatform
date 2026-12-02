<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import LockIcon from '@lucide/svelte/icons/lock'
import ShieldCheckIcon from '@lucide/svelte/icons/shield-check'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import {
  deriveUpstreamLicenseUrl,
  licenseClassPresentation,
  type LicenseGateContext,
} from '#lib/worker-models-workspace.js'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Badge } from '#lib/components/ui/badge/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  open?: boolean
  context: LicenseGateContext | null
  submitting?: boolean
  error?: unknown
  onAccept: () => void | Promise<void>
  onConfigureHubToken?: () => void
}

let {
  open = $bindable(false),
  context,
  submitting = false,
  error = null,
  onAccept,
  onConfigureHubToken,
}: Props = $props()

let acknowledged = $state(false)

$effect(() => {
  if (!open) {
    acknowledged = false
  }
})

const licMeta = $derived(context ? licenseClassPresentation(context.licenseClass) : null)
const safeUpstreamUrl = $derived(
  context ? deriveUpstreamLicenseUrl(context.licenseUrl, context.hub, context.repoId) : null,
)

function handleOpenChange(nextOpen: boolean): void {
  if (submitting) return
  open = nextOpen
}
</script>

<Dialog.Root {open} onOpenChange={handleOpenChange}>
  <Dialog.Content
    data-slot="worker-license-gate-dialog"
    class="max-w-[calc(100%-2rem)]! sm:max-w-lg! shadow-lg"
    showCloseButton={!submitting}>
    <Dialog.Header>
      <Dialog.Title class="flex items-center gap-2">
        <ShieldCheckIcon class="size-4 shrink-0 text-warning" aria-hidden="true" />
        <span>{m.workers_license_gate_title()}</span>
      </Dialog.Title>
      <Dialog.Description>
        {m.workers_license_gate_description({ name: context?.modelDisplayName ?? '' })}
      </Dialog.Description>
    </Dialog.Header>

    {#if context && licMeta}
      <div class="flex flex-col gap-4">
        <dl class="grid grid-cols-1 gap-3 rounded-lg border border-border bg-card p-3 text-xs sm:grid-cols-2">
          <div class="min-w-0">
            <dt class="text-muted-foreground">{m.workers_license_source_key()}</dt>
            <dd class="mt-0.5 font-technical text-xs text-foreground break-all">{context.modelSourceKey}</dd>
          </div>
          <div class="min-w-0">
            <dt class="text-muted-foreground">{m.workers_license_id_label()}</dt>
            <dd class="mt-0.5 flex flex-wrap items-center gap-1.5">
              <Badge variant="outline" class="font-technical text-[11px]">{context.licenseId}</Badge>
              <StatusIndicator compact tone={licMeta.tone} label={licMeta.label} />
            </dd>
          </div>
        </dl>

        {#if licMeta.warningDetail}
          <Alert.Root variant="warning">
            <Alert.Title>{licMeta.label}</Alert.Title>
            <Alert.Description>{licMeta.warningDetail}</Alert.Description>
          </Alert.Root>
        {/if}

        {#if context.gated}
          <div class="flex flex-col gap-2 rounded-lg border border-border bg-muted/35 p-3 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex items-center gap-1.5 font-medium text-foreground">
                <LockIcon class="size-3.5 text-warning" aria-hidden="true" />
                <span>{m.workers_license_gated_section_title()}</span>
              </div>
              <StatusIndicator
                compact
                tone={context.gatedTokenConfigured ? 'healthy' : 'warning'}
                label={context.gatedTokenConfigured
                  ? m.workers_license_token_configured()
                  : m.workers_license_token_missing()} />
            </div>
            <p class="text-muted-foreground">
              {context.gatedTokenConfigured
                ? m.workers_license_gated_configured_note()
                : m.workers_license_gated_missing_note()}
            </p>
            {#if !context.gatedTokenConfigured && onConfigureHubToken}
              <div>
                <Button type="button" variant="outline" size="xs" onclick={onConfigureHubToken}>
                  <KeyRoundIcon data-icon="inline-start" />{m.workers_license_configure_token()}
                </Button>
              </div>
            {/if}
          </div>
        {/if}

        {#if safeUpstreamUrl}
          <div class="text-xs">
            <a
              href={safeUpstreamUrl}
              target="_blank"
              rel="external noopener noreferrer"
              referrerpolicy="no-referrer"
              class="inline-flex items-center gap-1 text-primary underline underline-offset-2">
              <span>{m.workers_license_view_upstream()}</span>
              <ArrowUpRightIcon class="size-3.5" />
            </a>
          </div>
        {/if}

        <label class="flex cursor-pointer items-start gap-2.5 rounded-lg border border-border/80 bg-background p-3 text-xs">
          <Checkbox bind:checked={acknowledged} disabled={submitting} class="mt-0.5" />
          <span class="leading-relaxed text-foreground">{m.workers_license_gate_checkbox()}</span>
        </label>

        {#if error}
          <p class="text-sm text-destructive" role="alert">{localizeBackendErrorMessage(error)}</p>
        {/if}
      </div>
    {/if}

    <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
      <Button type="button" variant="outline" disabled={submitting} onclick={() => handleOpenChange(false)}>
        {m.common_cancel()}
      </Button>
      <Button
        type="button"
        disabled={submitting || !acknowledged || !context}
        onclick={() => void onAccept()}>
        {#if submitting}<Spinner data-icon="inline-start" />{/if}
        {m.workers_license_gate_accept_action()}
      </Button>
    </Dialog.Footer>
  </Dialog.Content>
</Dialog.Root>
