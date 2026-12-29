<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { resolve } from '$app/paths'
import { useQueryClient } from '@tanstack/svelte-query'
import ArrowUpRightIcon from '@lucide/svelte/icons/arrow-up-right'
import { toast } from 'svelte-sonner'

import { admin, workerSlotPending, verifyWorkerFailure } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import type { CreateWorkerResponse, WorkerDetailView, WorkerQuotaWarning } from '#lib/types/worker.js'
import WorkerEnrollmentCommand from './worker-enrollment-command.svelte'
import WorkerSwitchVerification from './worker-switch-verification.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  open?: boolean
  onCreated?: (response: CreateWorkerResponse) => void
  /** Optional label override for the quota switch button (e.g. when the active online node is the local Sidecar). */
  quotaSwitchActionLabel?: string
  /** Whether the quota warning on the current created worker has been resolved via quota switch. */
  quotaWarningCleared?: boolean
  /** Callback invoked when the user requests to disable/drain the currently online node from the quota warning. */
  onRequestQuotaSwitch?: (warning: WorkerQuotaWarning, createdWorker: WorkerDetailView) => void
}

let {
  open = $bindable(false),
  onCreated,
  quotaSwitchActionLabel,
  quotaWarningCleared = false,
  onRequestQuotaSwitch,
}: Props = $props()

const queryClient = useQueryClient()
let name = $state('')
let notes = $state('')
let tagsInput = $state('')
let submitting = $state(false)
let errorMessage = $state('')
let created = $state<CreateWorkerResponse | null>(null)

function resetState(): void {
  name = ''
  notes = ''
  tagsInput = ''
  errorMessage = ''
  created = null
}

function handleOpenChange(nextOpen: boolean): void {
  if (submitting) return
  open = nextOpen
  if (!nextOpen) resetState()
}

function parseTags(raw: string): string[] {
  return raw
    .split(',')
    .map((tag) => tag.trim())
    .filter((tag, index, arr) => tag.length > 0 && arr.indexOf(tag) === index)
}

async function handleSubmit(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (submitting || workerSlotPending(queryClient)) return
  const trimmedName = name.trim()
  if (!trimmedName) {
    errorMessage = m.workers_create_name_required()
    return
  }

  submitting = true
  errorMessage = ''
  try {
    const tags = parseTags(tagsInput)
    const response = await admin.workers.create({
      name: trimmedName,
      notes: notes.trim() || undefined,
      tags: tags.length > 0 ? tags : undefined,
    })
    created = response
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    toast.success(m.workers_create_success({ name: response.worker.name }))
    onCreated?.(response)
  } catch (error) {
    await verifyWorkerFailure(queryClient, error)
    errorMessage = localizeBackendErrorMessage(error)
  } finally {
    submitting = false
  }
}
</script>

<Dialog.Root {open} onOpenChange={handleOpenChange}>
  <Dialog.Content class="max-w-[calc(100%-2rem)]! sm:max-w-[36rem]! shadow-popover" showCloseButton={!submitting}>
    <Dialog.Header>
      <Dialog.Title>
        {created ? m.workers_create_ready_title({ name: created.worker.name }) : m.workers_add_remote()}
      </Dialog.Title>
      {#if !created}
        <Dialog.Description>{m.workers_create_description()}</Dialog.Description>
      {/if}
    </Dialog.Header>

    <WorkerSwitchVerification />
    {#if created}
      {@const createdWorker = created.worker}

      <div class="min-w-0 py-1">
        <WorkerEnrollmentCommand
          token={created.enrollment_token}
          quotaWarning={quotaWarningCleared || workerSlotPending(queryClient) ? null : created.quota_warning}
          {quotaSwitchActionLabel}
          onRequestQuotaSwitch={onRequestQuotaSwitch
            ? (warning: WorkerQuotaWarning) => onRequestQuotaSwitch(warning, createdWorker)
            : undefined} />
      </div>
      <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
        <Button
          variant="outline"
          href={resolve(`admin/workers/${encodeURIComponent(created.worker.id)}`)}
          onclick={() => handleOpenChange(false)}>
          {m.workers_open_details()}
          <ArrowUpRightIcon data-icon="inline-end" />
        </Button>
        <Button type="button" onclick={() => handleOpenChange(false)}>{m.common_done()}</Button>
      </Dialog.Footer>
    {:else}
      <form class="flex min-w-0 flex-col gap-5" onsubmit={handleSubmit}>
        <fieldset class="m-0 flex min-w-0 flex-col gap-4 border-0 p-0" disabled={submitting}>
          <Field.Field data-invalid={errorMessage && !name.trim() ? true : undefined}>
            <Field.Label for="worker-create-name">{m.common_name()}</Field.Label>
            <Input
              id="worker-create-name"
              bind:value={name}
              placeholder={m.workers_create_name_placeholder()}
              autocomplete="off"
              required />
          </Field.Field>

          <Field.Field>
            <Field.Label for="worker-create-tags" hint={m.workers_tags_hint()}>
              {m.workers_tags_label()}
            </Field.Label>
            <Input
              id="worker-create-tags"
              bind:value={tagsInput}
              placeholder={m.workers_tags_placeholder()}
              autocomplete="off" />
          </Field.Field>

          <Field.Field>
            <Field.Label for="worker-create-notes">{m.workers_notes_label()}</Field.Label>
            <Textarea
              id="worker-create-notes"
              bind:value={notes}
              rows={2}
              placeholder={m.workers_notes_placeholder()} />
          </Field.Field>
        </fieldset>

        {#if errorMessage}
          <p class="text-sm text-destructive" role="alert">{errorMessage}</p>
        {/if}

        <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
          <Button type="button" variant="outline" disabled={submitting} onclick={() => handleOpenChange(false)}>
            {m.common_cancel()}
          </Button>
          <Button type="submit" disabled={submitting || workerSlotPending(queryClient)}>
            {#if submitting}<Spinner data-icon="inline-start" />{/if}
            {m.workers_create_submit()}
          </Button>
        </Dialog.Footer>
      </form>
    {/if}
  </Dialog.Content>
</Dialog.Root>
