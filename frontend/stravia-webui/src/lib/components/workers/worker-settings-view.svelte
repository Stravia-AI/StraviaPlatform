<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import KeyRoundIcon from '@lucide/svelte/icons/key-round'
import PlusIcon from '@lucide/svelte/icons/plus'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import Trash2Icon from '@lucide/svelte/icons/trash-2'
import { untrack } from 'svelte'
import type { Snippet } from 'svelte'
import { toast } from 'svelte-sonner'

import { admin, workerSwitchPending, verifyWorkerFailure, refreshRotatedCredential } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import { formatLogTime } from '#lib/format.js'
import type {
  IssuedEnrollmentTokenView,
  NodePolicy,
  OutboundProxyPolicy,
  WorkerDetailView,
  WorkerEnrollmentTokenStatus,
  WorkerEnrollmentTokenView,
} from '#lib/types/worker.js'
import { bytesPerSecToMibInput, formatGraceRemaining, mibToBytesPerSec } from '#lib/workers.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import EditorActions from '#lib/components/editor-actions.svelte'
import RequestFailure from '#lib/components/request-failure.svelte'
import SecretInput from '#lib/components/secret-input.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import StatusIndicator from '#lib/components/status-indicator.svelte'
import WorkerEnrollmentCommand from './worker-enrollment-command.svelte'
import WorkerSwitchVerification from './worker-switch-verification.svelte'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Checkbox } from '#lib/components/ui/checkbox/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl, type SegmentedControlOption } from '#lib/components/ui/segmented-control/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'

interface Props {
  worker: WorkerDetailView
  onUpdated?: (worker: WorkerDetailView) => void
  /** Optional Desktop Sidecar host section rendered at the top of the settings column (Tauri + managed_sidecar only). */
  hostSection?: Snippet<[WorkerDetailView]>
  /** Incrementing signal from header primary action to open the Issue Enrollment Token dialog. */
  issueTokenSignal?: number
  /** Incrementing signal from header overflow menu to open the Rotate Credentials confirmation dialog. */
  rotateSignal?: number
}

let { worker, onUpdated, hostSection, issueTokenSignal = 0, rotateSignal = 0 }: Props = $props()

const queryClient = useQueryClient()
const isRemote = $derived(worker.deployment_mode === 'remote')
const isOnline = $derived(worker.connection_state === 'online')
const isRevoked = $derived(worker.admin_state === 'revoked')

const enrollmentTokensQuery = createQuery(() => ({
  queryKey: ['worker-enrollment-tokens', worker.id],
  queryFn: ({ signal }) => admin.workers.enrollmentTokens.list(worker.id, signal),
  enabled: isRemote,
}))

// Live 1s clock while any remote worker credential is in the 5-minute retiring dual-key grace window.
let nowMs = $state(Date.now())
const hasRetiringCredential = $derived(
  isRemote && worker.credentials.some((cred) => cred.status === 'retiring' && cred.expires_at),
)

$effect(() => {
  if (!hasRetiringCredential) return
  nowMs = Date.now()
  const timer = setInterval(() => {
    nowMs = Date.now()
  }, 1000)
  return () => clearInterval(timer)
})

// ── Enrollment Token Issuance & Revocation ──

let issueDialogOpen = $state(false)
let revokeExistingTokens = $state(false)
let issuingToken = $state(false)
let issuedToken = $state<IssuedEnrollmentTokenView | null>(null)
let issueError = $state('')
let revokingTokenId = $state<string>()
let revokeTokenTarget = $state<WorkerEnrollmentTokenView | null>(null)
let revokeTokenConfirmOpen = $state(false)
let lastIssueSignal = untrack(() => issueTokenSignal)

$effect(() => {
  if (issueTokenSignal > lastIssueSignal) {
    lastIssueSignal = issueTokenSignal
    openIssueDialog()
  }
})

function openIssueDialog(): void {
  if (!isRemote || isRevoked) return
  issuedToken = null
  issueError = ''
  revokeExistingTokens = false
  issueDialogOpen = true
}

function handleIssueDialogOpenChange(nextOpen: boolean): void {
  if (issuingToken) return
  issueDialogOpen = nextOpen
  if (!nextOpen) {
    issuedToken = null
    issueError = ''
  }
}

async function handleIssueToken(): Promise<void> {
  if (issuingToken || workerSwitchPending(queryClient, worker.id)) return
  issuingToken = true
  issueError = ''
  const targetId = worker.id
  try {
    issuedToken = await admin.workers.enrollmentTokens.create(targetId, { revoke_existing: revokeExistingTokens })
    await queryClient.invalidateQueries({ queryKey: ['worker-enrollment-tokens', targetId] })
    toast.success(m.workers_enrollment_token_issued())
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    issueError = localizeBackendErrorMessage(error)
  } finally {
    issuingToken = false
  }
}

function askRevokeToken(token: WorkerEnrollmentTokenView): void {
  if (revokingTokenId) return
  revokeTokenTarget = token
  revokeTokenConfirmOpen = true
}

async function handleRevokeToken(): Promise<void> {
  const target = revokeTokenTarget
  if (!target || revokingTokenId || workerSwitchPending(queryClient, worker.id)) return
  revokingTokenId = target.id
  const targetId = worker.id
  try {
    await admin.workers.enrollmentTokens.revoke(targetId, target.id)
    await queryClient.invalidateQueries({ queryKey: ['worker-enrollment-tokens', targetId] })
    revokeTokenConfirmOpen = false
    revokeTokenTarget = null
    toast.success(m.workers_enrollment_token_revoked())
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    revokingTokenId = undefined
  }
}

function enrollmentTokenStatusMeta(status: WorkerEnrollmentTokenStatus): {
  label: string
  tone: 'healthy' | 'warning' | 'error' | 'neutral'
} {
  switch (status) {
    case 'active':
      return { label: m.workers_token_status_active(), tone: 'healthy' }
    case 'consumed':
      return { label: m.workers_token_status_consumed(), tone: 'neutral' }
    case 'revoked':
      return { label: m.workers_token_status_revoked(), tone: 'error' }
    case 'expired':
      return { label: m.workers_token_status_expired(), tone: 'warning' }
  }
}

// ── 5-Minute Dual-Key Credential Rotation (Remote Workers Only) ──

let rotateConfirmOpen = $state(false)
let rotatingCredentials = $state(false)
let lastRotateSignal = untrack(() => rotateSignal)

$effect(() => {
  if (rotateSignal > lastRotateSignal) {
    lastRotateSignal = rotateSignal
    if (isRemote && isOnline && !isRevoked) rotateConfirmOpen = true
  }
})

async function handleRotateCredentials(): Promise<void> {
  if (!isRemote || rotatingCredentials || workerSwitchPending(queryClient, worker.id)) return
  const targetId = worker.id
  rotatingCredentials = true
  try {
    await admin.workers.rotateCredentials(targetId)
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId, 'rotation')
    toast.error(localizeBackendErrorMessage(error))
    return
  } finally {
    rotatingCredentials = false
  }
  rotateConfirmOpen = false
  toast.success(m.workers_credentials_rotated())
  if (!(await refreshRotatedCredential(queryClient, targetId))) {
    toast.warning(m.workers_credentials_rotation_refresh_failed())
  }
}

// ── General Identity & `node_policy` Settings Form ──

type ProxyOverrideMode = 'keep' | 'inherit' | 'none' | 'system' | 'explicit'

interface WorkerSettingsForm {
  name: string
  notes: string
  tagsText: string
  maxConcurrentTasks: string
  maxConcurrentSessions: string
  maxVramMb: string
  idleUnloadSecs: string
  keepWarm: boolean
  maxDownloadMib: string
  proxyMode: ProxyOverrideMode
  proxyUrl: string
  proxyNoProxy: string
}

function settingsFormFromWorker(source: WorkerDetailView): WorkerSettingsForm {
  const policy = source.node_policy ?? {}
  const proxy = policy.proxy_override
  let proxyMode: ProxyOverrideMode = 'inherit'
  let proxyNoProxy = ''
  if (proxy) {
    if (proxy.mode === 'none') proxyMode = 'none'
    else if (proxy.mode === 'system') proxyMode = 'system'
    else if (proxy.mode === 'explicit') {
      proxyMode = 'keep'
      proxyNoProxy = (proxy.no_proxy ?? []).join(', ')
    }
  }
  return {
    name: source.name,
    notes: source.notes,
    tagsText: source.tags.join(', '),
    maxConcurrentTasks: policy.max_concurrent_tasks != null ? String(policy.max_concurrent_tasks) : '',
    maxConcurrentSessions: policy.max_concurrent_sessions != null ? String(policy.max_concurrent_sessions) : '',
    maxVramMb: policy.max_vram_mb != null ? String(policy.max_vram_mb) : '',
    idleUnloadSecs: policy.idle_unload_secs != null ? String(policy.idle_unload_secs) : '',
    keepWarm: Boolean(policy.keep_warm),
    maxDownloadMib: bytesPerSecToMibInput(policy.max_download_bytes_per_sec),
    proxyMode,
    proxyUrl: '',
    proxyNoProxy,
  }
}

let form = $state<WorkerSettingsForm>(settingsFormFromWorker(untrack(() => worker)))
let savingSettings = $state(false)
let settingsError = $state('')
let syncedWorkerId = untrack(() => worker.id)
let syncedWorkerUpdatedAt = untrack(() => worker.updated_at)

const baseline = new DraftBaseline(() => form)
const guard = new DraftGuard({ dirty: () => baseline.dirty, busy: () => savingSettings })

$effect(() => {
  if (worker.id !== syncedWorkerId) {
    syncedWorkerId = worker.id
    syncedWorkerUpdatedAt = worker.updated_at
    form = settingsFormFromWorker(worker)
    baseline.reset()
    settingsError = ''
    return
  }
  if (worker.updated_at !== syncedWorkerUpdatedAt && !baseline.dirty && !savingSettings) {
    syncedWorkerUpdatedAt = worker.updated_at
    form = settingsFormFromWorker(worker)
    baseline.reset()
  }
})

const proxyOptions: SegmentedControlOption<ProxyOverrideMode>[] = $derived([
  ...(worker.node_policy?.proxy_override?.mode === 'explicit'
    ? [{ value: 'keep' as const, label: m.workers_policy_proxy_keep() }]
    : []),
  { value: 'inherit', label: m.workers_policy_proxy_inherit() },
  { value: 'none', label: m.workers_policy_proxy_none() },
  { value: 'system', label: m.workers_policy_proxy_system() },
  { value: 'explicit', label: m.workers_policy_proxy_explicit() },
])

function parseOptionalInt(raw: string, min: number): { value: number | null; valid: boolean } {
  const trimmed = raw.trim()
  if (!trimmed) return { value: null, valid: true }
  const parsed = Number(trimmed)
  if (!Number.isInteger(parsed) || parsed < min) return { value: null, valid: false }
  return { value: parsed, valid: true }
}

const validationIssue = $derived.by(() => {
  if (!form.name.trim()) return { field: 'worker-edit-name', message: m.workers_create_name_required() }
  if (!parseOptionalInt(form.maxConcurrentTasks, 1).valid)
    return { field: 'worker-policy-max-tasks', message: m.workers_policy_positive_int_error() }
  if (!parseOptionalInt(form.maxConcurrentSessions, 1).valid)
    return { field: 'worker-policy-max-sessions', message: m.workers_policy_positive_int_error() }
  if (!parseOptionalInt(form.maxVramMb, 1).valid)
    return { field: 'worker-policy-max-vram', message: m.workers_policy_positive_int_error() }
  if (!parseOptionalInt(form.idleUnloadSecs, 0).valid)
    return { field: 'worker-policy-idle-unload', message: m.workers_policy_non_negative_int_error() }
  if (form.maxDownloadMib.trim() && mibToBytesPerSec(form.maxDownloadMib) === null) {
    return { field: 'worker-policy-download-rate', message: m.workers_download_rate_limit_invalid() }
  }
  if (form.proxyMode === 'explicit' && !form.proxyUrl.trim()) {
    return { field: 'worker-policy-proxy-url', message: m.workers_policy_proxy_url_required() }
  }
  return null
})

function resetSettingsForm(): void {
  form = settingsFormFromWorker(worker)
  baseline.reset()
  settingsError = ''
}

async function saveWorkerSettings(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (savingSettings || !baseline.dirty || validationIssue || workerSwitchPending(queryClient, worker.id)) return

  savingSettings = true
  settingsError = ''
  const targetId = worker.id
  try {
    const tags = form.tagsText
      .split(',')
      .map((tag) => tag.trim())
      .filter((tag, index, arr) => tag.length > 0 && arr.indexOf(tag) === index)

    let proxyOverride: OutboundProxyPolicy | null = null
    if (form.proxyMode === 'none') {
      proxyOverride = { mode: 'none' }
    } else if (form.proxyMode === 'system') {
      proxyOverride = { mode: 'system' }
    } else if (form.proxyMode === 'explicit') {
      const noProxy = form.proxyNoProxy
        .split(',')
        .map((item) => item.trim())
        .filter(Boolean)
      proxyOverride = { mode: 'explicit', url: form.proxyUrl.trim(), no_proxy: noProxy }
    }

    const existingPolicy = worker.node_policy ?? {}
    const nextPolicy: NodePolicy = {
      ...existingPolicy,
      max_concurrent_tasks: parseOptionalInt(form.maxConcurrentTasks, 1).value,
      max_concurrent_sessions: parseOptionalInt(form.maxConcurrentSessions, 1).value,
      max_vram_mb: parseOptionalInt(form.maxVramMb, 1).value,
      idle_unload_secs: parseOptionalInt(form.idleUnloadSecs, 0).value,
      keep_warm: form.keepWarm,
      max_download_bytes_per_sec: mibToBytesPerSec(form.maxDownloadMib),
      proxy_override: proxyOverride,
    }

    const updated = await admin.workers.update(targetId, {
      name: form.name.trim(),
      notes: form.notes.trim(),
      tags,
      clear_proxy_override: form.proxyMode === 'inherit',
      node_policy: nextPolicy,
    })

    syncedWorkerUpdatedAt = updated.updated_at
    form = settingsFormFromWorker(updated)
    baseline.reset()
    queryClient.setQueryData(['worker', targetId], updated)
    await queryClient.invalidateQueries({ queryKey: ['workers'] })
    onUpdated?.(updated)
    toast.success(m.workers_settings_saved())
  } catch (error) {
    await verifyWorkerFailure(queryClient, error, targetId)
    settingsError = localizeBackendErrorMessage(error)
  } finally {
    savingSettings = false
  }
}
</script>

<div class="content-column flex min-w-0 flex-col gap-8">
  {#if hostSection}
    {@render hostSection(worker)}
  {/if}

  {#if isRemote}
    <SettingsSection id="worker-enrollment-tokens" title={m.workers_enrollment_tokens_section()}>
      {#snippet action()}
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={isRevoked || workerSwitchPending(queryClient, worker.id)}
          onclick={openIssueDialog}>
          <PlusIcon data-icon="inline-start" />{m.workers_issue_enrollment_token()}
        </Button>
      {/snippet}

      {#if isRevoked}
        <div class="px-4 py-3 text-xs text-muted-foreground">{m.workers_enrollment_disabled_revoked()}</div>
      {:else if enrollmentTokensQuery.isPending}
        <div class="flex flex-col gap-2 p-4">
          <Skeleton class="h-10 w-full" />
        </div>
      {:else if enrollmentTokensQuery.isError}
        <div class="p-4">
          <RequestFailure
            title={m.workers_enrollment_tokens_load_failed()}
            message={localizeBackendErrorMessage(enrollmentTokensQuery.error)}
            retry={() => enrollmentTokensQuery.refetch()}
            retrying={enrollmentTokensQuery.isFetching} />
        </div>
      {:else if (enrollmentTokensQuery.data ?? []).length === 0}
        <div class="px-4 py-4 text-xs text-muted-foreground">{m.workers_enrollment_tokens_empty()}</div>
      {:else}
        {#each enrollmentTokensQuery.data ?? [] as token (token.id)}
          {@const statusMeta = enrollmentTokenStatusMeta(token.status)}
          <SettingRow
            title={token.id.slice(0, 12)}
            description={m.workers_token_timestamps({
              created: formatLogTime(token.created_at),
              expires: formatLogTime(token.expires_at),
            })}
            layout="inline">
            <div class="flex flex-wrap items-center gap-2.5">
              <StatusIndicator compact tone={statusMeta.tone} label={statusMeta.label} />
              {#if token.status === 'active'}
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  class="text-destructive hover:text-destructive"
                  disabled={revokingTokenId === token.id || workerSwitchPending(queryClient, worker.id)}
                  onclick={() => askRevokeToken(token)}>
                  {#if revokingTokenId === token.id}
                    <Spinner data-icon="inline-start" />
                  {:else}
                    <Trash2Icon data-icon="inline-start" />
                  {/if}
                  {m.workers_token_revoke()}
                </Button>
              {/if}
            </div>
          </SettingRow>
        {/each}
      {/if}
    </SettingsSection>

    <!-- 5-Minute Dual-Key Credential Rotation (Remote Workers Only) -->
    <SettingsSection id="worker-credentials" title={m.workers_credentials_section()}>
      {#snippet action()}
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={!isOnline || isRevoked || rotatingCredentials || workerSwitchPending(queryClient, worker.id)}
          onclick={() => (rotateConfirmOpen = true)}>
          {#if rotatingCredentials}
            <Spinner data-icon="inline-start" />
          {:else}
            <RefreshCwIcon data-icon="inline-start" />
          {/if}
          {m.workers_rotate_credentials()}
        </Button>
      {/snippet}

      {#if !isOnline || isRevoked}
        <div class="border-b border-border/60 px-4 py-2.5 text-xs text-muted-foreground">
          {isRevoked
            ? m.workers_credentials_rotate_disabled_revoked()
            : m.workers_credentials_rotate_disabled_offline()}
        </div>
      {/if}

      {#if worker.credentials.length === 0}
        <div class="px-4 py-4 text-xs text-muted-foreground">{m.workers_credentials_empty()}</div>
      {:else}
        {#each worker.credentials as cred (cred.key_id)}
          {@const graceRemaining = cred.status === 'retiring' ? formatGraceRemaining(cred.expires_at, nowMs) : null}
          <SettingRow title={cred.key_id} layout="inline">
            {#snippet note()}
              <div
                class="mt-0.5 flex flex-wrap items-center gap-x-3 gap-y-0.5 font-technical text-xs text-muted-foreground">
                <span>{m.workers_credential_created({ time: formatLogTime(cred.created_at) })}</span>
                {#if cred.last_used_at}
                  <span>{m.workers_credential_last_used({ time: formatLogTime(cred.last_used_at) })}</span>
                {/if}
                {#if graceRemaining}
                  <span class="text-warning tabular-nums">
                    {m.workers_credential_grace_remaining({ remaining: graceRemaining })}
                  </span>
                {/if}
              </div>
            {/snippet}
            <StatusIndicator
              compact
              tone={cred.status === 'active' ? 'healthy' : cred.status === 'retiring' ? 'warning' : 'neutral'}
              label={cred.status === 'active'
                ? m.workers_credential_status_active()
                : cred.status === 'retiring'
                  ? m.workers_credential_status_retiring()
                  : m.workers_credential_status_revoked()} />
          </SettingRow>
        {/each}
      {/if}
    </SettingsSection>
  {/if}

  <!-- Node Identity & Node Policy Settings Form -->
  <form class="flex min-w-0 flex-col gap-6" onsubmit={saveWorkerSettings}>
    <fieldset class="m-0 flex min-w-0 flex-col gap-8 border-0 p-0" disabled={savingSettings}>
      <SettingsSection id="worker-general-settings" title={m.workers_general_section()}>
        <SettingRow title={m.common_name()} labelFor="worker-edit-name" layout="stacked">
          <Input
            id="worker-edit-name"
            aria-invalid={validationIssue?.field === 'worker-edit-name'}
            aria-describedby={validationIssue?.field === 'worker-edit-name' ? 'worker-policy-issue' : undefined}
            bind:value={form.name}
            required
            autocomplete="off" />
        </SettingRow>
        <SettingRow
          title={m.workers_tags_label()}
          labelFor="worker-edit-tags"
          hint={m.workers_tags_hint()}
          layout="stacked">
          <Input
            id="worker-edit-tags"
            bind:value={form.tagsText}
            placeholder={m.workers_tags_placeholder()}
            autocomplete="off" />
        </SettingRow>
        <SettingRow title={m.workers_notes_label()} labelFor="worker-edit-notes" layout="stacked">
          <Textarea
            id="worker-edit-notes"
            rows={2}
            bind:value={form.notes}
            placeholder={m.workers_notes_placeholder()} />
        </SettingRow>
      </SettingsSection>

      <SettingsSection id="worker-node-policy" title={m.workers_node_policy_section()}>
        <SettingRow
          title={m.workers_policy_max_tasks()}
          labelFor="worker-policy-max-tasks"
          hint={m.workers_policy_max_tasks_hint()}
          controlSize="number">
          <Input
            id="worker-policy-max-tasks"
            aria-invalid={validationIssue?.field === 'worker-policy-max-tasks'}
            aria-describedby={validationIssue?.field === 'worker-policy-max-tasks' ? 'worker-policy-issue' : undefined}
            type="number"
            min="1"
            step="1"
            class="font-technical"
            placeholder={m.workers_default_placeholder()}
            bind:value={() => form.maxConcurrentTasks, (value) => (form.maxConcurrentTasks = String(value ?? ''))} />
        </SettingRow>

        <SettingRow
          title={m.workers_policy_max_sessions()}
          labelFor="worker-policy-max-sessions"
          hint={m.workers_policy_max_sessions_hint()}
          controlSize="number">
          <Input
            id="worker-policy-max-sessions"
            aria-invalid={validationIssue?.field === 'worker-policy-max-sessions'}
            aria-describedby={validationIssue?.field === 'worker-policy-max-sessions'
              ? 'worker-policy-issue'
              : undefined}
            type="number"
            min="1"
            step="1"
            class="font-technical"
            placeholder={m.workers_default_placeholder()}
            bind:value={
              () => form.maxConcurrentSessions, (value) => (form.maxConcurrentSessions = String(value ?? ''))
            } />
        </SettingRow>

        <SettingRow
          title={m.workers_policy_max_vram()}
          labelFor="worker-policy-max-vram"
          hint={m.workers_policy_max_vram_hint()}
          controlSize="number">
          <InputGroup.Root>
            <InputGroup.Input
              id="worker-policy-max-vram"
              aria-invalid={validationIssue?.field === 'worker-policy-max-vram'}
              aria-describedby={validationIssue?.field === 'worker-policy-max-vram' ? 'worker-policy-issue' : undefined}
              type="number"
              min="1"
              step="1"
              class="font-technical"
              placeholder={m.workers_default_placeholder()}
              bind:value={() => form.maxVramMb, (value) => (form.maxVramMb = String(value ?? ''))} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">MiB</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </SettingRow>

        <SettingRow
          title={m.workers_policy_idle_unload()}
          labelFor="worker-policy-idle-unload"
          hint={m.workers_policy_idle_unload_hint()}
          controlSize="number">
          <InputGroup.Root>
            <InputGroup.Input
              id="worker-policy-idle-unload"
              aria-invalid={validationIssue?.field === 'worker-policy-idle-unload'}
              aria-describedby={validationIssue?.field === 'worker-policy-idle-unload'
                ? 'worker-policy-issue'
                : undefined}
              type="number"
              min="0"
              step="1"
              class="font-technical"
              placeholder={m.workers_default_placeholder()}
              bind:value={() => form.idleUnloadSecs, (value) => (form.idleUnloadSecs = String(value ?? ''))} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">s</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </SettingRow>

        <SettingRow title={m.workers_policy_keep_warm()} hint={m.workers_policy_keep_warm_hint()} layout="inline">
          {#snippet children({ titleId })}
            <Switch id="worker-policy-keep-warm" aria-labelledby={titleId} bind:checked={form.keepWarm} />
          {/snippet}
        </SettingRow>

        <SettingRow
          title={m.workers_policy_download_rate_limit()}
          labelFor="worker-policy-download-rate"
          hint={m.workers_policy_download_rate_limit_hint()}
          controlSize="number">
          <InputGroup.Root>
            <InputGroup.Input
              id="worker-policy-download-rate"
              aria-invalid={validationIssue?.field === 'worker-policy-download-rate'}
              aria-describedby={validationIssue?.field === 'worker-policy-download-rate'
                ? 'worker-policy-issue'
                : undefined}
              type="number"
              min="0"
              step="any"
              class="font-technical"
              placeholder={m.workers_default_placeholder()}
              bind:value={() => form.maxDownloadMib, (value) => (form.maxDownloadMib = String(value ?? ''))} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">MiB/s</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
        </SettingRow>

        <SettingRow
          title={m.workers_policy_proxy_override()}
          hint={m.workers_policy_proxy_override_hint()}
          layout="auto">
          {#snippet children({ titleId })}
            <SegmentedControl
              options={proxyOptions}
              value={form.proxyMode}
              ariaLabelledby={titleId}
              onValueChange={(value: ProxyOverrideMode) => {
                form.proxyMode = value
              }} />
          {/snippet}
        </SettingRow>

        {#if form.proxyMode === 'explicit'}
          <SettingRow title={m.workers_policy_proxy_url()} labelFor="worker-policy-proxy-url" layout="stacked" nested>
            <SecretInput
              id="worker-policy-proxy-url"
              aria-invalid={validationIssue?.field === 'worker-policy-proxy-url'}
              aria-describedby={validationIssue?.field === 'worker-policy-proxy-url'
                ? 'worker-policy-issue'
                : undefined}
              class="font-technical"
              bind:value={form.proxyUrl}
              resetKey={worker.id}
              placeholder="http://proxy.internal:8080"
              autocomplete="off" />
          </SettingRow>
          <SettingRow
            title={m.workers_policy_proxy_no_proxy()}
            labelFor="worker-policy-proxy-no-proxy"
            hint={m.workers_policy_proxy_no_proxy_hint()}
            layout="stacked"
            nested>
            <Input
              id="worker-policy-proxy-no-proxy"
              class="font-technical"
              bind:value={form.proxyNoProxy}
              placeholder="localhost, 127.0.0.1"
              autocomplete="off" />
          </SettingRow>
        {/if}
      </SettingsSection>
    </fieldset>

    {#if validationIssue}
      <p id="worker-policy-issue" class="text-sm text-destructive" role="alert">{validationIssue.message}</p>
    {:else if settingsError}
      <p class="text-sm text-destructive" role="alert">{settingsError}</p>
    {/if}

    <EditorActions>
      <span class="me-auto min-w-0 text-xs wrap-anywhere text-muted-foreground empty:hidden" role="status">
        {#if baseline.dirty}{m.workers_unsaved_changes()}{/if}
      </span>
      <div class="flex min-w-0 flex-wrap items-center justify-end gap-2">
        <Button
          type="button"
          variant="outline"
          disabled={savingSettings || !baseline.dirty}
          onclick={() => guard.request(resetSettingsForm)}>
          {m.common_cancel()}
        </Button>
        <Button
          type="submit"
          disabled={savingSettings ||
            !baseline.dirty ||
            Boolean(validationIssue) ||
            workerSwitchPending(queryClient, worker.id)}>
          {#if savingSettings}<Spinner data-icon="inline-start" />{/if}
          {m.workers_save_settings()}
        </Button>
      </div>
    </EditorActions>
  </form>
</div>

<DraftDiscardDialog {guard} />

{#if isRemote}
  <!-- Issue Enrollment Token Dialog -->
  <Dialog.Root open={issueDialogOpen} onOpenChange={handleIssueDialogOpenChange}>
    <Dialog.Content class="max-w-[calc(100%-2rem)]! sm:max-w-[36rem]! shadow-lg" showCloseButton={!issuingToken}>
      <Dialog.Header>
        <Dialog.Title>{m.workers_issue_enrollment_token_title()}</Dialog.Title>
        {#if !issuedToken}
          <Dialog.Description>{m.workers_issue_enrollment_token_description()}</Dialog.Description>
        {/if}
      </Dialog.Header>

      {#if issuedToken}
        <div class="min-w-0 py-1">
          <WorkerEnrollmentCommand token={issuedToken} />
        </div>
        <Dialog.Footer>
          <Button type="button" onclick={() => handleIssueDialogOpenChange(false)}>{m.common_done()}</Button>
        </Dialog.Footer>
      {:else}
        <div class="flex flex-col gap-4 py-1">
          <label class="flex items-start gap-2.5 text-sm">
            <Checkbox bind:checked={revokeExistingTokens} disabled={issuingToken} class="mt-0.5" />
            <span class="leading-snug">{m.workers_issue_revoke_existing()}</span>
          </label>
          <WorkerSwitchVerification workerIds={[worker.id]} />
          {#if issueError}
            <p class="text-sm text-destructive" role="alert">{issueError}</p>
          {/if}
        </div>
        <Dialog.Footer class="flex-row! flex-wrap justify-end gap-2">
          <Button
            type="button"
            variant="outline"
            disabled={issuingToken}
            onclick={() => handleIssueDialogOpenChange(false)}>
            {m.common_cancel()}
          </Button>
          <Button
            type="button"
            disabled={issuingToken || workerSwitchPending(queryClient, worker.id)}
            onclick={() => void handleIssueToken()}>
            {#if issuingToken}
              <Spinner data-icon="inline-start" />
            {:else}
              <KeyRoundIcon data-icon="inline-start" />
            {/if}
            {m.workers_issue_enrollment_token()}
          </Button>
        </Dialog.Footer>
      {/if}
    </Dialog.Content>
  </Dialog.Root>

  <!-- Revoke Active Enrollment Token Confirmation -->
  <AlertDialog.Root
    open={revokeTokenConfirmOpen}
    pending={Boolean(revokingTokenId)}
    onOpenChange={(nextOpen: boolean) => {
      if (!revokingTokenId) {
        revokeTokenConfirmOpen = nextOpen
        if (!nextOpen) revokeTokenTarget = null
      }
    }}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_token_revoke_confirm_title()}</AlertDialog.Title>
        <AlertDialog.Description>
          {m.workers_token_revoke_confirm_description({ token: revokeTokenTarget?.id.slice(0, 12) ?? '' })}
        </AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel disabled={Boolean(revokingTokenId)}>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action
          variant="destructive"
          disabled={!revokeTokenTarget || workerSwitchPending(queryClient, worker.id)}
          onclick={() => void handleRevokeToken()}>
          {m.workers_token_revoke()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>

  <!-- 5-Minute Dual-Key Credential Rotation Confirmation -->
  <AlertDialog.Root bind:open={rotateConfirmOpen} pending={rotatingCredentials}>
    <AlertDialog.Content>
      <AlertDialog.Header>
        <AlertDialog.Title>{m.workers_rotate_confirm_title()}</AlertDialog.Title>
        <AlertDialog.Description>{m.workers_rotate_confirm_description()}</AlertDialog.Description>
      </AlertDialog.Header>
      <AlertDialog.Footer>
        <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
        <AlertDialog.Action onclick={() => void handleRotateCredentials()}>
          {m.workers_rotate_credentials()}
        </AlertDialog.Action>
      </AlertDialog.Footer>
    </AlertDialog.Content>
  </AlertDialog.Root>
{/if}
