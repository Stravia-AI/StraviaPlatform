<script lang="ts">
import { cliDecideApproval, cliInspectApproval, type ApprovalPrompt } from '#lib/generated/admin/index.js'
import { onMount } from 'svelte'
import { adminSdk } from '#lib/admin-sdk.js'
import { renewAuthentication } from '#lib/auth.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as m from '#lib/paraglide/messages.js'
import ShieldExclamationPointIcon from '@lucide/svelte/icons/shield-exclamation-point'

let {
  prompt,
  onfinish,
  onsignin,
}: { prompt: ApprovalPrompt; onfinish?: (approved: boolean | null) => void; onsignin?: () => void } = $props()
let session = $state<'ready' | 'review' | 'signed-out'>('ready')
let expired = $state(false)
let submitting = $state(false)
let decision = $state<boolean | null>(null)
const deadline = $derived(prompt.expires_at * 1000)
const rows = $derived([
  [m.cli_step_requester(), prompt.requester],
  [m.cli_step_action(), m.cli_step_reveal()],
  [m.cli_step_target(), prompt.target_key],
  [m.cli_step_parameters(), m.cli_step_project({ project: prompt.project_id })],
  [m.cli_step_expiry(), new Date(deadline).toLocaleString()],
])

onMount(() => {
  const timeout = setTimeout(() => (expired = true), Math.max(0, deadline - Date.now()))
  return () => clearTimeout(timeout)
})

async function reviewAfterRenewal(id: string) {
  try {
    if (!(await renewAuthentication())) {
      session = 'signed-out'
      return
    }
    // 会话可能切换用户；只重新读取原申请，不能重放决定。
    const { data } = await cliInspectApproval({ ...adminSdk, path: { id } })
    if (data.id !== id || data.status !== 'pending') expired = true
    else session = 'review'
  } catch (error) {
    if ((error as { status?: number } | null)?.status === 403) expired = true
    else session = 'signed-out'
  }
}

async function decide(approved: boolean) {
  if (submitting || decision !== null || expired || session === 'signed-out') return
  submitting = true
  const id = prompt.id
  try {
    await cliDecideApproval({ ...adminSdk, path: { id }, body: { approved } })
    decision = approved
    onfinish?.(approved)
  } catch (error) {
    if ((error as { status?: number } | null)?.status === 401) await reviewAfterRenewal(id)
    else expired = true
  } finally {
    submitting = false
  }
}
</script>

{#if decision !== null}
  <p role="status">{decision ? m.cli_step_approved() : m.cli_step_denied()}</p>
{:else if expired || prompt.status !== 'pending' || prompt.operation_id !== 'api_key_reveal'}
  <p role="alert">{m.cli_step_unavailable()}</p>
  {#if onfinish}<Button variant="outline" onclick={() => onfinish?.(null)}>{m.common_close()}</Button>{/if}
{:else if session === 'signed-out'}
  <p role="alert">{m.cli_authorize_signin_description()}</p>
  {#if onsignin}
    <Button onclick={onsignin}>{m.cli_authorize_signin_action()}</Button>
  {:else}
    <Button variant="outline" onclick={() => onfinish?.(null)}>{m.common_close()}</Button>
  {/if}
{:else}
  {#if session === 'review'}<p role="alert" class="text-sm font-medium">{m.cli_step_review_again()}</p>{/if}
  <dl class="divide-y rounded-xl border bg-muted/45 text-sm">
    {#each rows as [label, value] (label)}
      <div class="flex flex-col gap-1 px-3.5 py-2.5 sm:flex-row sm:justify-between sm:gap-3">
        <dt class="shrink-0 text-muted-foreground">{label}</dt>
        <dd class="min-w-0 font-medium wrap-anywhere sm:text-right"><bdi>{value}</bdi></dd>
      </div>
    {/each}
  </dl>
  <Alert.Root variant="warning">
    <ShieldExclamationPointIcon aria-hidden="true" />
    <Alert.Description>{m.cli_step_warning()}</Alert.Description>
  </Alert.Root>
  <div class="grid gap-2.5 sm:grid-cols-2">
    <Button variant="outline" disabled={submitting} onclick={() => void decide(false)}>{m.cli_device_deny()}</Button>
    <Button disabled={submitting} onclick={() => void decide(true)}>{m.cli_step_confirm()}</Button>
  </div>
{/if}
