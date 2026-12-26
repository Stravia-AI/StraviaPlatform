<script lang="ts">
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { adminRequest, type HttpMethod } from '#lib/admin-client.js'
import { adminSdk } from '#lib/admin-sdk.js'
import { renewAuthentication } from '#lib/auth.js'
import {
  applyDeviceCodeEdit,
  buildCliLoginHref,
  classifyCliAuthorizeError,
  isDeviceAuthorizeSearch,
  type CliAuthorizePhase,
} from '#lib/cli-device-code.js'
import BrandMark from '#lib/components/brand-mark.svelte'
import CliStepUp from '#lib/components/cli-step-up.svelte'
import { cliInspectApproval } from '#lib/generated/admin/index.js'
import BrandWordmark from '#lib/components/brand-wordmark.svelte'
import LanguageSelector from '#lib/components/language-selector.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import * as Alert from '#lib/components/ui/alert/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as m from '#lib/paraglide/messages.js'
import ArrowLeftIcon from '@lucide/svelte/icons/arrow-left'
import CheckIcon from '@lucide/svelte/icons/check'
import CircleCheckIcon from '@lucide/svelte/icons/circle-check'
import CircleExclamationPointIcon from '@lucide/svelte/icons/circle-exclamation-point'
import CircleXIcon from '@lucide/svelte/icons/circle-x'
import XIcon from '@lucide/svelte/icons/x'
import ClockExclamationPointIcon from '@lucide/svelte/icons/clock-exclamation-point'
import FolderKanbanIcon from '@lucide/svelte/icons/folder-kanban'
import GlobeIcon from '@lucide/svelte/icons/globe'
import LogInIcon from '@lucide/svelte/icons/log-in'
import ShieldExclamationPointIcon from '@lucide/svelte/icons/shield-exclamation-point'
import TerminalIcon from '@lucide/svelte/icons/terminal'
import UserRoundIcon from '@lucide/svelte/icons/user-round'
import { createQuery } from '@tanstack/svelte-query'
import { tick } from 'svelte'

type Consent = { username: string | null; projects: { id: string; name: string }[] }
type DeviceConsent = Consent & { request_id: string; user_code: string }
type FailureState = 'unauthenticated' | 'expired' | 'failed'
type PendingAction = 'verify' | 'approve' | 'deny'

const iframeBlocked = typeof window !== 'undefined' && window.top !== window
const approval = $derived(page.url.searchParams.get('approval'))
const device = $derived(approval === null && isDeviceAuthorizeSearch(page.url.searchParams))
const loginHref = $derived(buildCliLoginHref(page.url.search))

let userCode = $state('')
let codeInput = $state<HTMLInputElement | null>(null)
let pageElement = $state<HTMLElement | null>(null)
let verified = $state.raw<DeviceConsent | null>(null)
let invalidCode = $state(false)
let decision = $state<boolean | null>(null)
let approvedProjectName = $state<string | null>(null)
let approvedUserCode = $state<string | null>(null)
let actionFailure = $state<FailureState | null>(null)

let projectId = $state('')
let pendingAction = $state<PendingAction | null>(null)

/**
 * Keeps 401 handling inside `/cli/authorize` so expired sessions can attempt a silent refresh
 * first and otherwise surface an in-place sign-in prompt that preserves `?cli=...`.
 */
async function withCliSession<T>(request: () => Promise<T>, signal?: AbortSignal): Promise<T> {
  try {
    return await request()
  } catch (error) {
    if ((error as { status?: number } | null)?.status !== 401 || signal?.aborted) throw error
    if (!(await renewAuthentication()) || signal?.aborted) throw error
    return request()
  }
}

function cliRequest<T>(method: HttpMethod, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
  return withCliSession(() => adminRequest<T>(method, path, body, false, signal), signal)
}

const consentQuery = createQuery(() => ({
  queryKey: ['cli-authorize-consent', page.url.search] as const,
  queryFn: ({ signal }) => cliRequest<Consent>('GET', `/cli/authorize${page.url.search}`, undefined, signal),
  enabled: !iframeBlocked && !device && approval === null,
  retry: false,
  staleTime: 0,
}))

const approvalQuery = createQuery(() => ({
  queryKey: ['cli-step-up', approval] as const,
  queryFn: ({ signal, queryKey: [, id] }) => {
    if (!id || !/^[a-f0-9-]{36}$/.test(id)) throw new Error('invalid_request')
    return withCliSession(async () => (await cliInspectApproval({ ...adminSdk, path: { id }, signal })).data, signal)
  },
  enabled: !iframeBlocked && approval !== null,
  retry: false,
  refetchOnWindowFocus: false,
  gcTime: 0,
}))

const pending = $derived(pendingAction !== null)
const loadingConsent = $derived(
  !iframeBlocked && !device && (approval !== null ? approvalQuery.isPending : consentQuery.isPending),
)

const consentFailure = $derived.by<FailureState | null>(() => {
  const query = approval !== null ? approvalQuery : consentQuery
  if (iframeBlocked || device || !query.isError) return null
  const kind = classifyCliAuthorizeError(query.error, 'consent')
  return kind === 'invalid-code' ? 'failed' : kind
})

const failure = $derived<FailureState | null>(actionFailure ?? consentFailure)
const activeConsent = $derived<Consent | null>(device ? verified : (consentQuery.data ?? null))

const currentStep = $derived<1 | 2 | 3>(decision !== null ? 3 : verified ? 2 : 1)

const brandState = $derived<'static' | 'running' | 'complete'>(
  loadingConsent || pending ? 'running' : decision === true ? 'complete' : 'static',
)

const selectedProject = $derived(activeConsent?.projects.find((item) => item.id === projectId) ?? null)
const validProjectId = $derived(selectedProject?.id ?? '')
const selectedProjectName = $derived(selectedProject?.name ?? null)

const showDeviceStepper = $derived(device && !iframeBlocked && failure === null)

const deviceSteps = $derived([
  { id: 1 as const, label: m.cli_device_step_code() },
  { id: 2 as const, label: m.cli_device_step_confirm() },
  { id: 3 as const, label: m.cli_device_step_done() },
])

function applyFailure(error: unknown, phase: CliAuthorizePhase): ReturnType<typeof classifyCliAuthorizeError> {
  const kind = classifyCliAuthorizeError(error, phase)
  if (kind === 'invalid-code') {
    invalidCode = true
    return kind
  }
  actionFailure = kind
  return kind
}

function handleCodeInput(event: Event): void {
  const target = event.currentTarget as HTMLInputElement
  const inputType = 'inputType' in event && typeof event.inputType === 'string' ? event.inputType : null
  const edited = applyDeviceCodeEdit(userCode, target.value, { selectionStart: target.selectionStart, inputType })
  userCode = edited.value
  if (target.value !== edited.value) {
    target.value = edited.value
    if (typeof target.setSelectionRange === 'function') {
      target.setSelectionRange(edited.caret, edited.caret)
    }
  }
  if (invalidCode) invalidCode = false
}

function scrollCardToTop(): void {
  const viewport = pageElement?.closest<HTMLElement>('[data-scroll-area-viewport]')
  if (viewport) viewport.scrollTop = 0
}

function resetDeviceFlow(): void {
  verified = null
  invalidCode = false
  decision = null
  approvedProjectName = null
  approvedUserCode = null
  actionFailure = null
  projectId = ''
  userCode = ''
  scrollCardToTop()
  void tick().then(() => codeInput?.focus())
}

async function verify(event: SubmitEvent): Promise<void> {
  event.preventDefault()
  if (pending || iframeBlocked) return
  const submitted = userCode.trim()
  if (!submitted) return

  invalidCode = false
  actionFailure = null
  pendingAction = 'verify'
  let refocusCode = false
  try {
    verified = await cliRequest<DeviceConsent>('POST', '/cli/device/verify', { user_code: submitted })
    projectId = ''
    scrollCardToTop()
  } catch (error) {
    refocusCode = applyFailure(error, 'verify') === 'invalid-code'
  } finally {
    pendingAction = null
  }
  if (refocusCode) {
    await tick()
    codeInput?.focus()
  }
}

async function decide(approved: boolean): Promise<void> {
  if (pending || iframeBlocked) return
  if (approved && !validProjectId) return

  const submittedProjectId = approved ? validProjectId : ''
  pendingAction = approved ? 'approve' : 'deny'
  actionFailure = null
  try {
    if (device && verified) {
      await cliRequest<void>('POST', '/cli/device/authorize', {
        user_code: verified.user_code,
        request_id: verified.request_id,
        approved,
        project_id: submittedProjectId,
      })
      approvedProjectName = approved ? selectedProjectName : null
      approvedUserCode = verified.user_code
      decision = approved
      pendingAction = null
      scrollCardToTop()
      return
    }
    const result = await cliRequest<{ redirect_uri: string }>('POST', '/cli/authorize', {
      ...Object.fromEntries(page.url.searchParams),
      approved,
      project_id: submittedProjectId,
    })
    window.location.replace(result.redirect_uri)
  } catch (error) {
    applyFailure(error, device ? 'device-authorize' : 'authorize')
    pendingAction = null
  }
}

function goToLogin(): void {
  window.location.assign(loginHref)
}

function switchToDeviceFlow(): void {
  window.location.assign(`${resolve('/cli/authorize')}?device`)
}
</script>

<svelte:head>
  <title>{approval !== null ? `${m.cli_step_title()} · Stravia` : m.cli_authorize_title()}</title>
  <meta name="referrer" content="no-referrer" />
</svelte:head>

{#snippet connectionSummary(username?: string | null, projectName?: string | null, code?: string | null)}
  <dl class="divide-y divide-border/65 rounded-xl border border-border/75 bg-muted/45 text-sm dark:bg-muted/35">
    <div
      class="flex flex-col gap-0.5 px-3.5 py-2.5 min-[380px]:flex-row min-[380px]:items-start min-[380px]:justify-between min-[380px]:gap-3">
      <dt class="flex shrink-0 items-center gap-2 text-xs font-medium text-muted-foreground">
        <TerminalIcon class="size-3.5 shrink-0" aria-hidden="true" />
        {m.cli_authorize_client_label()}
      </dt>
      <dd class="min-w-0 font-medium text-foreground min-[380px]:text-right">Stravia CLI</dd>
    </div>
    <div
      class="flex flex-col gap-0.5 px-3.5 py-2.5 min-[380px]:flex-row min-[380px]:items-start min-[380px]:justify-between min-[380px]:gap-3">
      <dt class="flex shrink-0 items-center gap-2 text-xs font-medium text-muted-foreground">
        <GlobeIcon class="size-3.5 shrink-0" aria-hidden="true" />
        {m.cli_authorize_instance_label()}
      </dt>
      <dd class="min-w-0 font-mono text-xs wrap-anywhere text-foreground min-[380px]:text-right">{page.url.origin}</dd>
    </div>
    {#if username !== undefined}
      <div
        class="flex flex-col gap-0.5 px-3.5 py-2.5 min-[380px]:flex-row min-[380px]:items-start min-[380px]:justify-between min-[380px]:gap-3">
        <dt class="flex shrink-0 items-center gap-2 text-xs font-medium text-muted-foreground">
          <UserRoundIcon class="size-3.5 shrink-0" aria-hidden="true" />
          {m.cli_authorize_account_label()}
        </dt>
        <dd class="min-w-0 text-xs font-medium wrap-anywhere text-foreground min-[380px]:text-right">
          {m.cli_authorize_user({ username: username ?? '' })}
        </dd>
      </div>
    {/if}
    {#if code}
      <div
        class="flex flex-col gap-0.5 px-3.5 py-2.5 min-[380px]:flex-row min-[380px]:items-start min-[380px]:justify-between min-[380px]:gap-3">
        <dt class="flex shrink-0 items-center gap-2 text-xs font-medium text-muted-foreground">
          <TerminalIcon class="size-3.5 shrink-0" aria-hidden="true" />
          {m.cli_device_code()}
        </dt>
        <dd
          class="min-w-0 font-mono text-xs font-semibold tracking-wider text-foreground tabular-nums min-[380px]:text-right">
          {code}
        </dd>
      </div>
    {/if}
    {#if projectName}
      <div
        class="flex flex-col gap-0.5 px-3.5 py-2.5 min-[380px]:flex-row min-[380px]:items-start min-[380px]:justify-between min-[380px]:gap-3">
        <dt class="flex shrink-0 items-center gap-2 text-xs font-medium text-muted-foreground">
          <FolderKanbanIcon class="size-3.5 shrink-0" aria-hidden="true" />
          {m.cli_authorize_project_label()}
        </dt>
        <dd class="min-w-0 text-xs font-medium wrap-anywhere text-foreground min-[380px]:text-right">{projectName}</dd>
      </div>
    {/if}
  </dl>
{/snippet}

<RoutePage bind:ref={pageElement} variant="standalone" data-page="cli-authorize" class="cli-authorize-page">
  <div class="cli-authorize-shell mx-auto my-auto flex w-full max-w-[29rem] min-w-0 flex-col">
    <section
      class="cli-authorize-card flex w-full min-w-0 flex-col gap-5 rounded-2xl border border-border/80 bg-card/92 p-4 text-card-foreground shadow-md backdrop-blur-md min-[380px]:p-5 sm:p-7 dark:bg-card/88"
      aria-labelledby="cli-title">
      <header class="flex items-center justify-between gap-3 border-b border-border/70 pb-4">
        <div class="flex min-w-0 items-center gap-2" aria-label="Stravia 观策行">
          <BrandMark class="size-7 shrink-0" state={brandState} />
          <p class="text-lg"><BrandWordmark /></p>
          <p class="hidden text-xs tracking-[0.08em] text-muted-foreground min-[380px]:block">观策行</p>
        </div>
        <LanguageSelector compact class="shrink-0" />
      </header>

      <div class="flex flex-col gap-1.5">
        <h1
          id="cli-title"
          class="font-structural text-[1.375rem] leading-[1.2] font-semibold tracking-[-0.025em] text-balance sm:text-2xl sm:leading-[1.15]">
          {approval !== null ? m.cli_step_title() : m.cli_authorize_title()}
        </h1>
        {#if approval === null && !iframeBlocked && failure === null && decision === null}
          <p class="text-sm text-muted-foreground text-pretty">
            {device ? m.cli_device_subtitle() : m.cli_authorize_subtitle()}
          </p>
        {/if}
      </div>

      {#if showDeviceStepper}
        <ol class="flex items-start gap-1.5 min-[380px]:items-center sm:gap-2" aria-label={m.cli_authorize_title()}>
          {#each deviceSteps as stepItem, index (stepItem.id)}
            {@const deniedFinal = stepItem.id === 3 && decision === false}
            {@const completed = currentStep > stepItem.id || (stepItem.id === 3 && decision === true)}
            {@const active = currentStep === stepItem.id && decision === null}
            <li
              class="flex min-w-0 flex-col items-center gap-1 text-center min-[380px]:flex-row min-[380px]:gap-1.5 min-[380px]:text-left"
              aria-current={active ? 'step' : undefined}>
              <span
                class={[
                  'inline-flex size-5 shrink-0 items-center justify-center rounded-full border text-[0.6875rem] font-semibold tabular-nums transition-colors duration-[140ms]',
                  deniedFinal
                    ? 'border-destructive/35 bg-destructive/12 text-destructive'
                    : completed
                      ? 'border-success/35 bg-success/12 text-success'
                      : active
                        ? 'border-primary bg-primary text-primary-foreground'
                        : 'border-border bg-muted/70 text-muted-foreground',
                ]}>
                {#if deniedFinal}
                  <XIcon class="size-3" aria-hidden="true" />
                {:else if completed}
                  <CheckIcon class="size-3" aria-hidden="true" />
                {:else}
                  {stepItem.id}
                {/if}
              </span>
              <span
                class={[
                  'text-[0.6875rem] leading-tight font-medium whitespace-nowrap min-[380px]:text-xs',
                  active || completed || deniedFinal ? 'text-foreground' : 'text-muted-foreground',
                ]}>
                {stepItem.label}
              </span>
            </li>
            {#if index < deviceSteps.length - 1}
              <li aria-hidden="true" class="mt-2.5 h-px min-w-2 flex-1 bg-border/80 min-[380px]:mt-0"></li>
            {/if}
          {/each}
        </ol>
      {/if}

      {#if iframeBlocked}
        {@render connectionSummary()}
        <div class="flex flex-col items-center gap-3 py-2 text-center">
          <div
            class="flex size-11 items-center justify-center rounded-full border border-destructive/30 bg-destructive/10 text-destructive">
            <CircleExclamationPointIcon class="size-5" aria-hidden="true" />
          </div>
          <div class="flex flex-col gap-1">
            <h2 class="font-structural text-base font-semibold">{m.cli_authorize_failed_title()}</h2>
            <p class="text-sm text-muted-foreground text-pretty">{m.cli_authorize_iframe_blocked()}</p>
          </div>
          <Field.FieldError class="text-center">{m.cli_authorize_failed()}</Field.FieldError>
        </div>
      {:else if failure === 'unauthenticated'}
        {@render connectionSummary()}
        <div class="flex flex-col items-center gap-4 py-2 text-center">
          <div
            class="flex size-11 items-center justify-center rounded-full border border-primary/25 bg-primary/10 text-primary">
            <LogInIcon class="size-5" aria-hidden="true" />
          </div>
          <div class="flex flex-col gap-1">
            <h2 class="font-structural text-base font-semibold">{m.cli_authorize_signin_title()}</h2>
            <p class="text-sm text-muted-foreground text-pretty">{m.cli_authorize_signin_description()}</p>
          </div>
          <Button class="w-full" size="lg" onclick={goToLogin}>
            <LogInIcon data-icon="inline-start" aria-hidden="true" />
            {m.cli_authorize_signin_action()}
          </Button>
        </div>
      {:else if approval !== null}
        {#if loadingConsent}
          <p role="status">{m.cli_authorize_loading()}</p>
        {:else if approvalQuery.data && approvalQuery.data.id === approval}
          {#key approval}<CliStepUp prompt={approvalQuery.data} onsignin={goToLogin} />{/key}
        {:else}
          <p role="alert">{m.cli_step_unavailable()}</p>
        {/if}
      {:else if failure === 'expired'}
        {@render connectionSummary()}
        <div class="flex flex-col items-center gap-4 py-2 text-center">
          <div
            class="flex size-11 items-center justify-center rounded-full border border-warning/35 bg-warning/12 text-warning">
            <ClockExclamationPointIcon class="size-5" aria-hidden="true" />
          </div>
          <div class="flex flex-col gap-1">
            <h2 class="font-structural text-base font-semibold">{m.cli_authorize_expired_title()}</h2>
            <p class="text-sm text-muted-foreground text-pretty">{m.cli_authorize_expired_description()}</p>
          </div>
          <div class="flex w-full flex-col gap-2">
            {#if device}
              <Button class="w-full" size="lg" onclick={resetDeviceFlow}>{m.cli_device_change_code()}</Button>
            {/if}
            <Button class="w-full" variant={device ? 'outline' : 'default'} href={resolve('/')}>
              {m.common_go_overview()}
            </Button>
          </div>
        </div>
      {:else if failure === 'failed'}
        {@render connectionSummary()}
        <div class="flex flex-col items-center gap-4 py-2 text-center">
          <div
            class="flex size-11 items-center justify-center rounded-full border border-destructive/30 bg-destructive/10 text-destructive">
            <CircleExclamationPointIcon class="size-5" aria-hidden="true" />
          </div>
          <div class="flex flex-col gap-1">
            <h2 class="font-structural text-base font-semibold">{m.cli_authorize_failed_title()}</h2>
            <Field.FieldError class="text-center">{m.cli_authorize_failed()}</Field.FieldError>
          </div>
          <div class="flex w-full flex-col gap-2">
            {#if device}
              <Button class="w-full" size="lg" onclick={resetDeviceFlow}>{m.cli_device_change_code()}</Button>
            {:else}
              <Button class="w-full" size="lg" variant="outline" onclick={switchToDeviceFlow}>
                {m.cli_authorize_switch_device()}
              </Button>
            {/if}
            <Button class="w-full" variant="ghost" href={resolve('/')}>{m.common_go_overview()}</Button>
          </div>
        </div>
      {:else if decision !== null}
        <div class="flex flex-col items-center gap-3 pt-1 text-center">
          <div
            class={[
              'flex size-12 items-center justify-center rounded-full border',
              decision
                ? 'border-success/35 bg-success/12 text-success'
                : 'border-destructive/30 bg-destructive/10 text-destructive',
            ]}>
            {#if decision}
              <CircleCheckIcon class="size-6" aria-hidden="true" />
            {:else}
              <CircleXIcon class="size-6" aria-hidden="true" />
            {/if}
          </div>
          <div class="flex flex-col gap-1.5">
            <h2 class="font-structural text-lg font-semibold">
              {decision ? m.cli_device_approved_title() : m.cli_device_denied_title()}
            </h2>
            <p role="status" class="text-sm font-medium text-foreground text-pretty">
              {decision ? m.cli_device_approved() : m.cli_device_denied()}
            </p>
            <p class="text-xs leading-relaxed text-muted-foreground text-pretty">
              {decision ? m.cli_device_approved_next() : m.cli_device_denied_next()}
            </p>
          </div>
        </div>

        {@render connectionSummary(verified?.username, approvedProjectName, approvedUserCode)}

        <div class="flex flex-col gap-2">
          {#if !decision}
            <Button class="w-full" variant="outline" onclick={resetDeviceFlow}>
              {m.cli_device_authorize_another()}
            </Button>
          {/if}
          <Button class="w-full" variant={decision ? 'outline' : 'ghost'} href={resolve('/')}>
            {m.common_go_overview()}
          </Button>
        </div>
      {:else if device && !verified}
        {@render connectionSummary()}
        <form class="flex flex-col gap-5" onsubmit={verify}>
          <Field.FieldGroup>
            <Field.Field data-invalid={invalidCode || undefined}>
              <Field.FieldLabel for="cli-device-code">{m.cli_device_code()}</Field.FieldLabel>
              <Input
                id="cli-device-code"
                bind:ref={codeInput}
                value={userCode}
                oninput={handleCodeInput}
                required
                autofocus
                maxlength={24}
                placeholder="XXXXX-XXXXX"
                autocomplete="off"
                autocapitalize="characters"
                spellcheck={false}
                disabled={pending}
                aria-invalid={invalidCode}
                aria-describedby={invalidCode ? 'cli-code-description cli-code-error' : 'cli-code-description'}
                class="h-12 text-center font-mono text-lg font-semibold tracking-[0.2em] uppercase tabular-nums placeholder:font-normal placeholder:tracking-[0.2em] placeholder:text-muted-foreground sm:text-xl" />
              <Field.FieldDescription id="cli-code-description">{m.cli_device_instruction()}</Field.FieldDescription>
              {#if invalidCode}
                <Field.FieldError id="cli-code-error">{m.cli_device_invalid()}</Field.FieldError>
              {/if}
            </Field.Field>
            <Button class="w-full" size="lg" type="submit" disabled={pending || !userCode.trim()}>
              {#if pendingAction === 'verify'}
                <Spinner data-icon="inline-start" />
                {m.cli_device_verifying()}
              {:else}
                {m.cli_device_continue()}
              {/if}
            </Button>
          </Field.FieldGroup>
        </form>
      {:else if loadingConsent}
        {@render connectionSummary()}
        <div class="flex flex-col gap-4 py-2" role="status" aria-live="polite">
          <div class="flex items-center justify-center gap-2.5 text-sm text-muted-foreground">
            <Spinner />
            <span>{m.cli_authorize_loading()}</span>
          </div>
          <div class="flex flex-col gap-2.5" aria-hidden="true">
            <Skeleton class="h-14 w-full rounded-xl" />
            <Skeleton class="h-9 w-full rounded-lg" />
            <div class="grid grid-cols-2 gap-2.5">
              <Skeleton class="h-9 w-full rounded-lg" />
              <Skeleton class="h-9 w-full rounded-lg" />
            </div>
          </div>
        </div>
      {:else if activeConsent}
        {#if device && verified}
          <div
            class="flex flex-col items-center gap-1 rounded-xl border border-primary/25 bg-primary/[0.06] px-4 py-3.5 text-center dark:bg-primary/[0.12]">
            <span class="text-xs font-medium text-muted-foreground">{m.cli_device_confirm_code_label()}</span>
            <strong class="font-mono text-2xl font-semibold tracking-[0.2em] text-foreground tabular-nums">
              {verified.user_code}
            </strong>
          </div>
        {/if}

        {@render connectionSummary(activeConsent.username)}

        <Alert.Root variant="warning">
          <ShieldExclamationPointIcon aria-hidden="true" />
          <Alert.Description class="text-xs leading-relaxed">
            {device && verified ? m.cli_device_warning() : m.cli_authorize_warning()}
          </Alert.Description>
        </Alert.Root>

        <Field.FieldGroup>
          {#if activeConsent.projects.length}
            <Field.Field>
              <Field.FieldLabel for="cli-project">{m.cli_authorize_project()}</Field.FieldLabel>
              <Select.Root
                type="single"
                value={validProjectId}
                onValueChange={(next: string) => {
                  projectId = next
                }}
                disabled={pending}>
                <Select.Trigger id="cli-project" class="h-9 w-full">
                  <span class="truncate">
                    {selectedProjectName ?? m.cli_authorize_select()}
                  </span>
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    {#each activeConsent.projects as project (project.id)}
                      <Select.Item value={project.id} label={project.name}>{project.name}</Select.Item>
                    {/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {:else}
            <Field.FieldError>{m.cli_authorize_no_projects()}</Field.FieldError>
          {/if}

          <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <Button variant="outline" size="lg" class="w-full" disabled={pending} onclick={() => void decide(false)}>
              {#if pendingAction === 'deny'}
                <Spinner data-icon="inline-start" />
                {m.cli_authorize_denying()}
              {:else}
                {device ? m.cli_device_deny() : m.common_cancel()}
              {/if}
            </Button>
            <Button size="lg" class="w-full" disabled={pending || !validProjectId} onclick={() => void decide(true)}>
              {#if pendingAction === 'approve'}
                <Spinner data-icon="inline-start" />
                {m.cli_authorize_approving()}
              {:else}
                {m.cli_authorize_confirm()}
              {/if}
            </Button>
          </div>

          {#if device && verified}
            <Button
              variant="ghost"
              size="sm"
              class="self-center text-muted-foreground"
              disabled={pending}
              onclick={resetDeviceFlow}>
              <ArrowLeftIcon data-icon="inline-start" aria-hidden="true" />
              {m.cli_device_change_code()}
            </Button>
          {/if}
        </Field.FieldGroup>
      {/if}
    </section>
  </div>
</RoutePage>

<style>
/* 授权页需要严格视口居中，不受宽屏冬日或自定义壁纸的侧栏留白偏移影响。 */
:global(.shell-standalone:has(.cli-authorize-page)) {
  padding-inline: 0;
}

:global(.shell-standalone:has(.cli-authorize-page) > [data-scroll-area-content]) {
  display: flex;
  flex-direction: column;
  width: 100%;
  min-height: 100%;
}

:global(.cli-authorize-page) {
  flex: 1 0 auto;
  width: 100%;
  align-items: center;
}

@supports not ((backdrop-filter: blur(1px)) or (-webkit-backdrop-filter: blur(1px))) {
  .cli-authorize-card {
    background-color: var(--card);
  }
}
</style>
