<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import CheckIcon from '@lucide/svelte/icons/check'
import CopyIcon from '@lucide/svelte/icons/copy'
import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert'
import { onDestroy } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'

import { copyText } from '#lib/clipboard.js'
import { formatLogTime } from '#lib/format.js'
import type { IssuedEnrollmentTokenView, WorkerQuotaWarning } from '#lib/types/worker.js'
import { buildEnrollmentCommand, defaultPlatformOrigin } from '#lib/workers.js'
import TechnicalValue from '#lib/components/technical-value.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'

interface Props {
  token: IssuedEnrollmentTokenView
  quotaWarning?: WorkerQuotaWarning | null
  /** Optional action to open the CE quota switch dialog directly from a pre-registration warning. */
  quotaSwitchActionLabel?: string
  onRequestQuotaSwitch?: (warning: WorkerQuotaWarning) => void
}

let { token, quotaWarning = null, quotaSwitchActionLabel, onRequestQuotaSwitch }: Props = $props()

let platformUrl = $state(defaultPlatformOrigin())
let copiedCommand = $state(false)
let copiedTimer: Parameters<typeof clearTimeout>[0] | undefined
let disposed = false

const command = $derived(buildEnrollmentCommand(platformUrl, token.token))
const expiresLabel = $derived(formatLogTime(token.expires_at))

onDestroy(() => {
  disposed = true
  clearTimeout(copiedTimer)
})

const handleCopyCommand: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copyCommand(currentTarget)

async function copyCommand(trigger: HTMLElement): Promise<void> {
  try {
    await copyText(command, trigger)
    if (disposed) return
    copiedCommand = true
    clearTimeout(copiedTimer)
    copiedTimer = setTimeout(() => {
      copiedCommand = false
    }, 1400)
    toast.success(m.workers_enrollment_command_copied())
  } catch {
    if (disposed) return
    toast.error(m.common_not_copy_clipboard())
  }
}
</script>

<div class="flex min-w-0 flex-col gap-4" data-slot="worker-enrollment-command">
  <Alert.Root>
    <TriangleAlertIcon class="size-4 text-warning" />
    <Alert.Title>{m.workers_enrollment_once_title()}</Alert.Title>
    <Alert.Description>
      {m.workers_enrollment_once_description({ expiresAt: expiresLabel })}
    </Alert.Description>
  </Alert.Root>

  {#if quotaWarning}
    <Alert.Root variant="warning" data-slot="worker-enrollment-quota-warning">
      <TriangleAlertIcon class="size-4" />
      <Alert.Title>{m.workers_quota_warning_title()}</Alert.Title>
      <Alert.Description class="flex flex-col items-start gap-2">
        <span>
          {m.workers_quota_warning_description({
            activeWorker: quotaWarning.active_online_worker.name,
            max: quotaWarning.max_online_workers,
          })}
        </span>
        {#if onRequestQuotaSwitch}
          <Button type="button" variant="outline" size="sm" onclick={() => onRequestQuotaSwitch(quotaWarning)}>
            {quotaSwitchActionLabel ?? m.workers_quota_warning_switch_action()}
          </Button>
        {/if}
      </Alert.Description>
    </Alert.Root>
  {/if}

  <Field.Field>
    <Field.Label for="worker-enroll-platform-url">
      {m.workers_enrollment_platform_url()}
    </Field.Label>
    <Input
      id="worker-enroll-platform-url"
      class="font-technical"
      bind:value={platformUrl}
      placeholder="https://stravia.example.com"
      autocomplete="off" />
    <Field.Description>{m.workers_enrollment_platform_url_hint()}</Field.Description>
  </Field.Field>

  <div class="flex min-w-0 flex-col gap-2">
    <div class="flex items-center justify-between gap-2">
      <span class="text-sm font-medium">{m.workers_enrollment_command_label()}</span>
      <Button
        type="button"
        variant="outline"
        size="sm"
        class={copiedCommand ? 'border-signal/50 text-signal' : undefined}
        onclick={handleCopyCommand}>
        {#if copiedCommand}
          <CheckIcon data-icon="inline-start" class="text-signal" />{m.common_copied()}
        {:else}
          <CopyIcon data-icon="inline-start" />{m.workers_enrollment_copy_command()}
        {/if}
      </Button>
    </div>
    <pre
      class="max-w-full overflow-x-auto rounded-lg border bg-muted/45 p-3 font-technical text-xs leading-relaxed whitespace-pre-wrap [overflow-wrap:anywhere] text-foreground select-all"
      data-technical>{command}</pre>
  </div>

  <div class="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/70 px-3 py-2">
    <span class="text-xs font-medium text-muted-foreground">{m.workers_enrollment_raw_token_label()}</span>
    <TechnicalValue value={token.token} copyable class="max-w-full" />
  </div>
</div>
