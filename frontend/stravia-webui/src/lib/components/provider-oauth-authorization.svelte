<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery } from '@tanstack/svelte-query'
import CopyIcon from '@lucide/svelte/icons/copy'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import LinkIcon from '@lucide/svelte/icons/link'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import { onDestroy, untrack } from 'svelte'
import type { FocusEventHandler, MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'

import { admin, isTauri } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { copyText } from '#lib/clipboard.js'
import { localeState } from '#lib/localization.svelte.js'
import { openExternalUrl } from '#lib/open-external.js'
import { resolvePluginText } from '#lib/plugin-text.js'
import type {
  OAuthCallbackMode,
  OAuthCandidateConfiguration,
  OAuthSessionInitData,
  OAuthSessionReadyData,
} from '#lib/types.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as RadioGroup from '#lib/components/ui/radio-group/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import SecretInput from '#lib/components/secret-input.svelte'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Tabs from '#lib/components/ui/tabs/index.js'

interface Props {
  vendorId: string
  channel: string
  flow: 'authorization_code' | 'device_code' | 'manual'
  configuration: OAuthCandidateConfiguration
  proxyMode: string
  supportsRefreshToken?: boolean
  mode: 'connect' | 'reconnect'
  providerName?: string
  disabled?: boolean
  onStateChange?: (sessionId: string | undefined, ready: boolean) => void
  class?: string
}

type StartAction = 'sign-in' | 'get-link'

let {
  vendorId,
  channel,
  flow,
  configuration,
  proxyMode,
  mode,
  supportsRefreshToken = false,
  providerName = '',
  disabled = false,
  onStateChange,
  class: className = '',
}: Props = $props()
let authTab = $state<'oauth' | 'refresh_token'>('oauth')
let refreshToken = $state('')
let refreshTokenError = $state('')
let authorizingRefreshToken = $state(false)
let refreshTokenSession = $state<OAuthSessionReadyData>()
let oauthSession = $state<OAuthSessionInitData>()
let callbackUrl = $state('')
let manualValue = $state('')
let selectedValue = $state('')
let callbackError = $state('')
let starting = $state<StartAction>()
let showSignInLink = $state(false)
let completing = $state(false)
let previousVendorId: string | undefined
let previousChannel: string | undefined
let sessionGeneration = 0
let reportedSessionId: string | undefined
let reportedReady = false

const oauthStatusQuery = createQuery(() => ({
  queryKey: ['oauth-session', oauthSession?.session_id],
  queryFn: ({ signal }) => admin.oauth.status(oauthSession!.session_id, signal),
  enabled: Boolean(oauthSession),
  refetchInterval: (query) => {
    const status = query.state.data?.status
    return status === 'ready' || status === 'error' ? false : (oauthSession?.interval ?? 2) * 1000
  },
}))
const oauthStatus = $derived(oauthStatusQuery.data)
const choice = $derived(oauthStatus?.status === 'pending' ? oauthStatus.choice : undefined)
const choiceValue = $derived(choice?.options.length === 1 ? choice.options[0].value : selectedValue)
const sessionError = $derived.by(() => {
  if (oauthStatusQuery.isError) return localizeBackendErrorMessage(oauthStatusQuery.error)
  if (oauthStatus?.status === 'error') return localizeBackendErrorMessage(oauthStatus)
  if (oauthStatus?.status === 'ready') return ''
  if (callbackError) return callbackError
  if (!completing && oauthStatus?.status === 'pending' && oauthStatus.last_error) {
    return localizeBackendErrorMessage({ code: oauthStatus.error_code, message: oauthStatus.last_error })
  }
  return ''
})
const oauthInProgress = $derived(
  Boolean(oauthSession) &&
    !oauthStatusQuery.isError &&
    oauthStatus?.status !== 'ready' &&
    oauthStatus?.status !== 'error',
)
const userCode = $derived(
  oauthStatus?.status === 'pending' ? (oauthStatus.user_code ?? oauthSession?.user_code) : oauthSession?.user_code,
)
const currentAuthUrl = $derived(
  oauthStatus?.status === 'pending' ? (oauthStatus.auth_url ?? oauthSession?.auth_url) : oauthSession?.auth_url,
)
const fallbackReason = $derived(
  oauthStatus?.status === 'pending'
    ? (oauthStatus.fallback_reason ?? oauthSession?.fallback_reason)
    : oauthSession?.fallback_reason,
)
const manualInput = $derived(
  oauthStatus?.status === 'pending'
    ? (oauthStatus.manual_input ?? oauthSession?.manual_input)
    : oauthSession?.manual_input,
)
const supportsManualCallback = $derived(
  flow === 'authorization_code' && oauthSession?.callback_mode === 'manual' && !manualInput,
)
const supportsManualInput = $derived(Boolean(manualInput) && oauthInProgress)
const showAuthTabs = $derived(supportsRefreshToken && flow !== 'manual')
const activeSessionId = $derived(refreshTokenSession?.session_id ?? oauthSession?.session_id)
const activeReady = $derived(Boolean(refreshTokenSession || (oauthSession && oauthStatus?.status === 'ready')))
const signInLinkInputId = $props.id()
const refreshTokenInputId = `${signInLinkInputId}-refresh-token`
const refreshTokenErrorId = `${refreshTokenInputId}-error`
const callbackInputId = $derived(mode === 'connect' ? 'oauth-callback-url' : 'provider-oauth-callback-url')
const manualInputId = $derived(mode === 'connect' ? 'oauth-manual-value' : 'provider-oauth-manual-value')

$effect.pre(() => {
  const targetChanged = vendorId !== previousVendorId || channel !== previousChannel
  previousVendorId = vendorId
  previousChannel = channel
  if (showAuthTabs && !targetChanged) return
  untrack(() => {
    if (targetChanged || authTab === 'refresh_token') void cancel()
    authTab = 'oauth'
    refreshToken = ''
    refreshTokenError = ''
  })
})

$effect(() => {
  const sessionId = activeSessionId
  const ready = activeReady
  if (sessionId === reportedSessionId && ready === reportedReady) return
  reportedSessionId = sessionId
  reportedReady = ready
  onStateChange?.(sessionId, ready)
})

function changeAuthTab(value: string): void {
  if ((value !== 'oauth' && value !== 'refresh_token') || value === authTab) return
  authTab = value
  void cancel()
}

function callbackMode(): OAuthCallbackMode {
  if (isTauri) return 'auto'
  const hostname = window.location.hostname
  return hostname === 'localhost' ||
    hostname === '::1' ||
    hostname === '[::1]' ||
    /^127(?:\.\d{1,3}){3}$/.test(hostname)
    ? 'auto'
    : 'manual'
}

function resetLocalSession(): string | undefined {
  const sessionId = activeSessionId
  oauthSession = undefined
  refreshTokenSession = undefined
  refreshTokenError = ''
  authorizingRefreshToken = false
  starting = undefined
  callbackUrl = ''
  manualValue = ''
  selectedValue = ''
  callbackError = ''
  showSignInLink = false
  completing = false
  return sessionId
}

function isCurrentSession(generation: number, sessionId: string): boolean {
  return sessionGeneration === generation && oauthSession?.session_id === sessionId
}

async function cancelSession(sessionId: string, generation?: number): Promise<void> {
  try {
    await admin.oauth.cancel(sessionId)
  } catch (error) {
    if (generation === undefined || generation === sessionGeneration) toast.error(localizeBackendErrorMessage(error))
  }
}

export async function cancel(): Promise<void> {
  sessionGeneration += 1
  const sessionId = resetLocalSession()
  if (sessionId) await cancelSession(sessionId)
}

async function authorizeWithRefreshToken(): Promise<void> {
  const trimmed = refreshToken.trim()
  if (disabled || authorizingRefreshToken || !trimmed) return
  const generation = ++sessionGeneration
  const previousSessionId = resetLocalSession()
  authorizingRefreshToken = true
  try {
    if (previousSessionId) await cancelSession(previousSessionId, generation)
    if (generation !== sessionGeneration) return
    const ready = await admin.oauth.authenticateRefreshToken(vendorId, channel, configuration, proxyMode, trimmed)
    if (generation !== sessionGeneration) {
      void cancelSession(ready.session_id)
      return
    }
    refreshToken = ''
    refreshTokenSession = ready
  } catch (error) {
    if (generation === sessionGeneration) refreshTokenError = localizeBackendErrorMessage(error)
  } finally {
    if (generation === sessionGeneration) authorizingRefreshToken = false
  }
}

export function begin(): Promise<void> {
  return startSession('sign-in')
}

async function startSession(action: StartAction): Promise<void> {
  if (disabled || starting) return
  if (!vendorId || !channel) {
    toast.error(m.provider_oauth_authorization_unavailable())
    return
  }
  const popup =
    action === 'sign-in' && flow !== 'manual' && typeof window !== 'undefined' && !isTauri
      ? window.open('about:blank', '_blank')
      : null
  const generation = ++sessionGeneration
  const previousSessionId = resetLocalSession()
  starting = action
  if (previousSessionId) await cancelSession(previousSessionId, generation)
  if (generation !== sessionGeneration) {
    popup?.close()
    return
  }
  try {
    const session = await admin.oauth.init(
      vendorId,
      channel,
      configuration,
      proxyMode,
      callbackMode(),
      localeState.current,
    )
    if (generation !== sessionGeneration) {
      popup?.close()
      void cancelSession(session.session_id)
      return
    }
    oauthSession = session
    if (action === 'sign-in' && session.auth_url) {
      await openSignInPage(session.auth_url, popup)
    } else {
      popup?.close()
    }
  } catch (error) {
    popup?.close()
    if (generation === sessionGeneration) toast.error(localizeBackendErrorMessage(error))
  } finally {
    if (generation === sessionGeneration) starting = undefined
  }
}

async function openSignInPage(url: string, popup?: Window | null): Promise<void> {
  const generation = sessionGeneration
  try {
    if (popup) popup.location.replace(url)
    else await openExternalUrl(url)
  } catch {
    popup?.close()
    if (generation === sessionGeneration && oauthInProgress) {
      toast.error(m.provider_oauth_authorization_open_sign_in_page_failed())
    }
  }
}

function openCurrentSignInPage(): void {
  if (disabled || !oauthInProgress || !currentAuthUrl) return
  void openSignInPage(currentAuthUrl)
}

const handleCopySignInLink: MouseEventHandler<HTMLElement> = ({ currentTarget }) => void copySignInLink(currentTarget)
const selectSignInLink: FocusEventHandler<HTMLInputElement> = ({ currentTarget }) => currentTarget.select()

async function copySignInLink(trigger: HTMLElement): Promise<void> {
  const sessionId = oauthSession?.session_id
  const url = currentAuthUrl
  if (disabled || !oauthInProgress || !sessionId || !url) return
  const generation = sessionGeneration
  let copied = false
  try {
    await copyText(url, trigger)
    copied = true
  } catch {
    // The waiting session can offer the link for manual selection instead.
  }
  if (disabled || !isCurrentSession(generation, sessionId) || !oauthInProgress || currentAuthUrl !== url) return
  showSignInLink = !copied
  if (copied) toast.success(m.common_copied_clipboard())
  else toast.error(m.common_not_copy_clipboard())
}

async function completeManual(): Promise<void> {
  if (disabled || completing) return
  const sessionId = oauthSession?.session_id
  const value = callbackUrl.trim()
  if (!sessionId || !value) return
  const generation = sessionGeneration
  completing = true
  callbackError = ''
  try {
    await admin.oauth.complete(sessionId, 'callback_url', value)
    if (!isCurrentSession(generation, sessionId)) return
    await oauthStatusQuery.refetch()
  } catch (error) {
    if (!isCurrentSession(generation, sessionId)) return
    callbackError = localizeBackendErrorMessage(error)
    await oauthStatusQuery.refetch()
  } finally {
    if (isCurrentSession(generation, sessionId)) completing = false
  }
}

async function completeManualInput(): Promise<void> {
  if (disabled || completing) return
  const sessionId = oauthSession?.session_id
  const inputType = manualInput?.type
  const value = choice ? choiceValue : manualValue.trim()
  if (!sessionId || !inputType || !value) return
  const generation = sessionGeneration
  completing = true
  callbackError = ''
  try {
    await admin.oauth.complete(sessionId, inputType === 'callback_url' ? 'callback_url' : 'manual', value)
    if (!isCurrentSession(generation, sessionId)) return
    manualValue = ''
    selectedValue = ''
    await oauthStatusQuery.refetch()
  } catch (error) {
    if (!isCurrentSession(generation, sessionId)) return
    callbackError = localizeBackendErrorMessage(error)
    await oauthStatusQuery.refetch()
  } finally {
    if (isCurrentSession(generation, sessionId)) completing = false
  }
}

export async function updateProxy(nextProxyMode: string): Promise<void> {
  if (disabled) return
  // 初始化或验证令牌使用的是旧代理；只有进行中的交互授权可以改用新代理。
  if ((starting && !oauthSession) || authorizingRefreshToken || refreshTokenSession) {
    await cancel()
    return
  }
  const sessionId = oauthSession?.session_id
  if (!sessionId) return
  if (oauthStatus?.status === 'ready' || oauthStatus?.status === 'error') {
    await cancel()
    return
  }
  const generation = sessionGeneration
  try {
    await admin.oauth.updateProxy(sessionId, nextProxyMode)
  } catch (error) {
    if (!isCurrentSession(generation, sessionId)) return
    toast.error(localizeBackendErrorMessage(error))
    await cancel()
  }
}

export function consume(): void {
  sessionGeneration += 1
  refreshToken = ''
  resetLocalSession()
}

onDestroy(() => void cancel())
</script>

{#snippet oauthPanel()}
  {#if !oauthSession}
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div>
        <p class="font-medium">
          {mode === 'connect' ? `${providerName} OAuth` : m.common_oauth_account()}
        </p>
        <p class="mt-1 text-sm text-muted-foreground">
          {flow === 'manual'
            ? m.provider_oauth_authorization_manual_help()
            : mode === 'connect'
              ? m.provider_oauth_authorization_sign_service_browser()
              : m.provider_oauth_authorization_reconnect_warning()}
        </p>
      </div>
      <div class="flex max-w-full flex-wrap gap-2">
        <Button
          type="button"
          onclick={() => void begin()}
          disabled={disabled || Boolean(starting)}
          aria-busy={starting === 'sign-in'}>
          {#if starting === 'sign-in'}<Spinner data-icon="inline-start" />{:else if flow !== 'manual'}<ExternalLinkIcon
              data-icon="inline-start" />{/if}
          {flow === 'manual'
            ? m.provider_oauth_authorization_begin_manual()
            : mode === 'connect'
              ? m.provider_oauth_authorization_sign_oauth()
              : m.provider_oauth_authorization_sign_again()}
        </Button>
        {#if flow !== 'manual'}
          <Button
            type="button"
            variant="outline"
            onclick={() => void startSession('get-link')}
            disabled={disabled || Boolean(starting)}
            aria-busy={starting === 'get-link'}>
            {#if starting === 'get-link'}<Spinner data-icon="inline-start" />{:else}<LinkIcon
                data-icon="inline-start" />{/if}
            {m.provider_oauth_authorization_get_sign_in_link()}
          </Button>
        {/if}
      </div>
    </div>
  {:else}
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div>
        <p class="font-medium">
          {oauthStatus?.status === 'ready'
            ? m.provider_oauth_authorization_authorization_complete()
            : oauthStatus?.status === 'error' || oauthStatusQuery.isError
              ? m.provider_oauth_authorization_authorization_failed()
              : m.provider_oauth_authorization_waiting_authorization()}
        </p>
        {#if sessionError}
          <p role="alert" class="mt-1 text-sm text-destructive">{sessionError}</p>
        {:else if oauthInProgress && !choice}
          <p class="mt-1 text-sm text-muted-foreground">
            {flow === 'manual'
              ? m.provider_oauth_authorization_manual_waiting_help()
              : m.provider_oauth_authorization_browser_help()}
          </p>
          {#if fallbackReason}
            <p class="mt-1 text-sm text-muted-foreground">
              {m.provider_oauth_authorization_fallback_reason({ reason: fallbackReason })}
            </p>
          {/if}
        {/if}
      </div>
      <div class="flex max-w-full flex-wrap justify-end gap-2">
        {#if oauthStatus?.status === 'error' && ['AUTH_LICENSE_SERVICE_DISABLED', 'AUTH_LICENSE_DENIED', 'AUTH_NO_LICENSE'].includes(oauthStatus.code)}
          <Button type="button" variant="outline" {disabled} onclick={() => void cancel()}>
            {m.provider_oauth_authorization_cancel_sign()}
          </Button>
        {:else if oauthStatus?.status === 'error' || oauthStatusQuery.isError}
          <Button type="button" variant="outline" {disabled} onclick={() => void begin()}>
            <RefreshCwIcon data-icon="inline-start" />{m.common_try_again()}
          </Button>
        {:else if oauthStatus?.status === 'ready'}
          <Button type="button" variant="outline" {disabled} onclick={() => void begin()}>
            {m.provider_oauth_authorization_use_another_account()}
          </Button>
        {:else}
          {#if currentAuthUrl && !choice}
            <Button type="button" variant="outline" {disabled} onclick={openCurrentSignInPage}>
              <ExternalLinkIcon data-icon="inline-start" />{m.provider_oauth_authorization_open_sign_in_page()}
            </Button>
            <Button type="button" variant="outline" {disabled} onclick={handleCopySignInLink}>
              <CopyIcon data-icon="inline-start" />{m.provider_oauth_authorization_copy_sign_in_link()}
            </Button>
          {/if}
          <Button type="button" variant="ghost" {disabled} onclick={() => void cancel()}>
            {m.provider_oauth_authorization_cancel_sign()}
          </Button>
        {/if}
      </div>
    </div>

    {#if showSignInLink && !disabled && oauthInProgress && currentAuthUrl && !choice}
      <Field.Field class="mt-4">
        <Field.Label for={signInLinkInputId}>{m.provider_oauth_authorization_sign_in_link()}</Field.Label>
        <Input
          id={signInLinkInputId}
          class="font-technical"
          readonly
          spellcheck={false}
          value={currentAuthUrl}
          onfocus={selectSignInLink} />
      </Field.Field>
    {/if}

    {#if userCode && oauthInProgress && !choice}
      <div class="mt-4 rounded-lg border bg-background px-4 py-3">
        <p class="text-xs font-medium text-muted-foreground">
          {m.provider_oauth_authorization_device_code()}
        </p>
        <code class="mt-1 block font-technical text-lg font-semibold tracking-widest">{userCode}</code>
        <p class="mt-1 text-xs text-muted-foreground">
          {m.provider_oauth_authorization_device_code_help()}
        </p>
      </div>
    {/if}

    {#if choice && supportsManualInput}
      <Field.Set class="mt-4">
        <Field.Legend>{resolvePluginText(choice.label, localeState.current)}</Field.Legend>
        <Field.Description>{resolvePluginText(choice.description, localeState.current)}</Field.Description>
        <RadioGroup.Root
          value={choiceValue}
          onValueChange={(value: string) => (selectedValue = value)}
          disabled={disabled || completing}>
          {#each choice.options as option, index (option.value)}
            <Field.Field orientation="horizontal">
              <RadioGroup.Item id={`${manualInputId}-${index}`} value={option.value} />
              <Field.Label for={`${manualInputId}-${index}`} class="min-w-0 wrap-anywhere">
                {resolvePluginText(option.label, localeState.current)}
              </Field.Label>
            </Field.Field>
          {/each}
        </RadioGroup.Root>
        <Button
          type="button"
          class="self-start"
          onclick={() => void completeManualInput()}
          disabled={disabled || completing || !choiceValue}>
          {#if completing}<Spinner data-icon="inline-start" />{/if}
          {m.provider_oauth_authorization_confirm_choice()}
        </Button>
      </Field.Set>
    {:else if supportsManualInput && manualInput}
      <Field.Field class="mt-4">
        <Field.Label
          for={manualInputId}
          hint={manualInput.description ? resolvePluginText(manualInput.description, localeState.current) : undefined}>
          {resolvePluginText(manualInput.label, localeState.current)}
        </Field.Label>
        <div class="flex gap-2">
          <div class="min-w-0 flex-1">
            {#if manualInput.secret}
              <SecretInput
                id={manualInputId}
                class="font-technical"
                bind:value={manualValue}
                {disabled}
                resetKey={oauthSession.session_id}
                autocomplete="off"
                oninput={() => (callbackError = '')} />
            {:else}
              <Input
                id={manualInputId}
                class="font-technical"
                bind:value={manualValue}
                {disabled}
                autocomplete="off"
                oninput={() => (callbackError = '')} />
            {/if}
          </div>
          <Button
            type="button"
            variant="outline"
            onclick={() => void completeManualInput()}
            disabled={disabled || completing || !manualValue.trim()}>
            {#if completing}<Spinner data-icon="inline-start" />{/if}
            {m.provider_oauth_authorization_complete()}
          </Button>
        </div>
      </Field.Field>
    {/if}

    {#if supportsManualCallback && oauthInProgress}
      <Field.Field class="mt-4">
        <Field.Label for={callbackInputId}>{m.provider_oauth_authorization_callback_url()}</Field.Label>
        <Field.Description>{m.provider_oauth_authorization_manual_callback_help()}</Field.Description>
        <div class="flex gap-2">
          <Input
            id={callbackInputId}
            class="font-technical"
            bind:value={callbackUrl}
            {disabled}
            oninput={() => (callbackError = '')}
            placeholder="http://localhost:1457/auth/callback?code=…&state=…" />
          <Button
            type="button"
            variant="outline"
            onclick={() => void completeManual()}
            disabled={disabled || completing || !callbackUrl.trim()}>
            {#if completing}<Spinner data-icon="inline-start" />{/if}
            {m.provider_oauth_authorization_complete()}
          </Button>
        </div>
      </Field.Field>
    {/if}
  {/if}
{/snippet}

<Field.Set class={className}>
  <Field.Legend>{m.provider_oauth_authorization_account_authorization()}</Field.Legend>
  <div class="rounded-xl border bg-muted/20 p-4">
    {#if showAuthTabs}
      <Tabs.Root value={authTab} onValueChange={changeAuthTab} class="gap-4">
        <Tabs.List aria-label={m.provider_oauth_authorization_method_label()}>
          <Tabs.Trigger value="oauth" disabled={disabled || authorizingRefreshToken || completing}>
            {m.provider_oauth_authorization_tab_oauth()}
          </Tabs.Trigger>
          <Tabs.Trigger value="refresh_token" disabled={disabled || authorizingRefreshToken || completing}>
            {m.provider_oauth_authorization_tab_refresh_token()}
          </Tabs.Trigger>
        </Tabs.List>
        <Tabs.Content value="oauth">{@render oauthPanel()}</Tabs.Content>
        <Tabs.Content value="refresh_token">
          {#if refreshTokenSession}
            <div class="flex flex-wrap items-center justify-between gap-3">
              <div role="status">
                <p class="font-medium">{m.provider_oauth_authorization_authorization_complete()}</p>
                <p class="mt-1 text-sm text-muted-foreground">
                  {m.provider_oauth_authorization_refresh_token_complete_help()}
                </p>
              </div>
              <Button type="button" variant="outline" {disabled} onclick={() => void cancel()}>
                {m.provider_oauth_authorization_use_another_token()}
              </Button>
            </div>
          {:else}
            <Field.Field data-invalid={Boolean(refreshTokenError)}>
              <Field.Label for={refreshTokenInputId} hint={m.provider_oauth_authorization_refresh_token_hint()}>
                {m.provider_oauth_authorization_refresh_token_label()}
              </Field.Label>
              <Field.Description>{m.provider_oauth_authorization_refresh_token_description()}</Field.Description>
              <div class="flex flex-wrap gap-2 sm:flex-nowrap">
                <div class="min-w-0 flex-1 basis-48">
                  <SecretInput
                    id={refreshTokenInputId}
                    class="font-technical"
                    bind:value={refreshToken}
                    disabled={disabled || authorizingRefreshToken}
                    resetKey={authTab}
                    autocomplete="off"
                    aria-invalid={Boolean(refreshTokenError)}
                    aria-describedby={refreshTokenError ? refreshTokenErrorId : undefined}
                    oninput={() => (refreshTokenError = '')}
                    onkeydown={(event: KeyboardEvent) => {
                      if (event.key === 'Enter') {
                        // Verify this token without submitting the surrounding provider form.
                        event.preventDefault()
                        void authorizeWithRefreshToken()
                      }
                    }} />
                </div>
                <Button
                  type="button"
                  onclick={() => void authorizeWithRefreshToken()}
                  disabled={disabled || authorizingRefreshToken || !refreshToken.trim()}
                  aria-busy={authorizingRefreshToken}>
                  {#if authorizingRefreshToken}<Spinner data-icon="inline-start" />{/if}
                  {m.provider_oauth_authorization_refresh_token_submit()}
                </Button>
              </div>
              {#if refreshTokenError}<Field.Error id={refreshTokenErrorId}>{refreshTokenError}</Field.Error>{/if}
            </Field.Field>
          {/if}
        </Tabs.Content>
      </Tabs.Root>
    {:else}
      {@render oauthPanel()}
    {/if}
  </div>
</Field.Set>
