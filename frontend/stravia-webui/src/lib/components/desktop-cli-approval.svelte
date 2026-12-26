<script lang="ts">
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { onMount } from 'svelte'
import { toast } from 'svelte-sonner'
import { adminSdk } from '#lib/admin-sdk.js'
import CliStepUp from '#lib/components/cli-step-up.svelte'
import { cliPendingApproval, type ApprovalPrompt } from '#lib/generated/admin/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as m from '#lib/paraglide/messages.js'

interface Prompt {
  id: string
  hint: string
  user: string
  projects: { id: string; name: string }[]
}

let prompt = $state.raw<Prompt | null>(null)
let projectId = $state('')
let submitting = $state(false)
const feedback = { id: 'cli-approval' }
let step = $state.raw<ApprovalPrompt | null>(null)
let stepRevision = 0

async function refreshStep() {
  const current = ++stepRevision
  try {
    const { pending } = (await cliPendingApproval(adminSdk)).data
    if (current === stepRevision) step = pending
  } catch {
    if (current === stepRevision) toast.error(m.cli_step_unavailable())
  }
}

function finishStep(approved: boolean | null) {
  step = null
  if (approved !== null) toast.success(approved ? m.cli_step_approved() : m.cli_step_denied())
  void refreshStep()
}

onMount(() => {
  let disposed = false
  let disconnect: (() => void) | undefined
  void listen('cli-step-up-changed', () => void refreshStep()).then(
    (stop) => {
      if (disposed) return stop()
      disconnect = stop
      void refreshStep()
    },
    () => toast.error(m.cli_step_unavailable()),
  )
  return () => {
    disposed = true
    stepRevision++
    disconnect?.()
  }
})

onMount(() => {
  let revision = 0
  let disposed = false
  async function refresh() {
    const current = ++revision
    try {
      const next = await invoke<Prompt | null>('get_cli_approval')
      if (disposed || current !== revision || next?.id === prompt?.id) return
      if (next) toast.dismiss(feedback.id)
      prompt = next
      projectId = ''
      submitting = false
    } catch {
      if (!disposed && current === revision) toast.error(m.cli_authorize_failed(), feedback)
    }
  }
  let disconnect: (() => void) | undefined
  void listen<string | null>('cli-approval-changed', ({ payload: endedId }) => {
    if (disposed) return
    if (endedId && prompt?.id === endedId) {
      prompt = null
      toast.error(m.cli_desktop_expired(), feedback)
    }
    void refresh()
  }).then(
    (stop) => {
      if (disposed) return stop()
      disconnect = stop
      void refresh()
    },
    () => {
      if (!disposed) toast.error(m.cli_authorize_failed(), feedback)
    },
  )
  return () => {
    disposed = true
    disconnect?.()
  }
})

async function decide(approved: boolean) {
  if (!prompt || submitting) return
  submitting = true
  const id = prompt.id
  try {
    await invoke('decide_cli_approval', { id, approved, projectId: approved ? projectId : null })
    if (approved) window.dispatchEvent(new Event('stravia-cli-approved'))
    toast.success(approved ? m.cli_desktop_approved() : m.cli_desktop_denied(), feedback)
  } catch (error) {
    toast.error(error === 'expired_token' ? m.cli_desktop_expired() : m.cli_authorize_failed(), feedback)
  } finally {
    if (prompt?.id === id) prompt = null
  }
}
</script>

{#if prompt}
  {#key prompt.id}
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) void decide(false)
      }}>
      <Dialog.Content class="sm:max-w-md" showCloseButton={false}>
        <Dialog.Header>
          <Dialog.Title>{m.cli_authorize_title()}</Dialog.Title>
          <Dialog.Description>{m.cli_authorize_user({ username: prompt.user })}</Dialog.Description>
        </Dialog.Header>
        <p>{m.cli_desktop_compare({ hint: prompt.hint })}</p>
        <p class="text-muted-foreground">{m.cli_authorize_warning()}</p>
        <Field.FieldGroup>
          {#if prompt.projects.length}
            <Field.Field>
              <Field.FieldLabel for="cli-project">{m.cli_authorize_project()}</Field.FieldLabel>
              <Select.Root type="single" bind:value={projectId} disabled={submitting}>
                <Select.Trigger id="cli-project" class="w-full">
                  <span class="truncate">
                    {prompt.projects.find((item) => item.id === projectId)?.name ?? m.cli_authorize_select()}
                  </span>
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    {#each prompt.projects as project (project.id)}
                      <Select.Item value={project.id} label={project.name}>{project.name}</Select.Item>
                    {/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {:else}
            <Field.FieldError>{m.cli_authorize_no_projects()}</Field.FieldError>
          {/if}
        </Field.FieldGroup>
        <Dialog.Footer>
          <Button variant="outline" disabled={submitting} onclick={() => void decide(false)}>
            {m.common_cancel()}
          </Button>
          <Button disabled={submitting || !projectId} onclick={() => void decide(true)}>
            {m.cli_authorize_confirm()}
          </Button>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  {/key}
{:else if step}
  {#key step.id}
    <Dialog.Root open>
      <Dialog.Content
        class="sm:max-w-md"
        showCloseButton={false}
        onEscapeKeydown={(event: KeyboardEvent) => event.preventDefault()}
        onInteractOutside={(event: Event) => event.preventDefault()}>
        <Dialog.Header>
          <Dialog.Title>{m.cli_step_title()}</Dialog.Title>
          <Dialog.Description>Stravia CLI</Dialog.Description>
        </Dialog.Header>
        <CliStepUp prompt={step} onfinish={finishStep} />
      </Dialog.Content>
    </Dialog.Root>
  {/key}
{/if}
