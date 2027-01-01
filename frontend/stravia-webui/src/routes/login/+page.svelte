<script lang="ts">
import AuthShell from '@dawnroof/ui/components/auth-shell'
import { goto } from '$app/navigation'
import { page } from '$app/state'
import { resolve } from '$app/paths'
import { useQueryClient } from '@tanstack/svelte-query'
import { adminIdentityQuery, capabilitiesQueryKey, isTauri } from '#lib/admin-client.js'
import { ensureBuildExtensionsRegistered } from '#lib/extensions/index.js'
import * as m from '#lib/paraglide/messages.js'
import SecretInput from '#lib/components/secret-input.svelte'

import { login } from '#lib/auth.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import BrandMark from '@dawnroof/ui/components/brand-mark'
import BrandWordmark from '@dawnroof/ui/components/brand-wordmark'
import LanguageSelector from '#lib/components/language-selector.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

const queryClient = useQueryClient()
const loginView = !isTauri && ensureBuildExtensionsRegistered().loginView?.()
const cliQuery = $derived(page.url.searchParams.get('cli'))

async function onSignedIn(): Promise<void> {
  if (loginView) {
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: adminIdentityQuery.queryKey }),
      queryClient.invalidateQueries({ queryKey: capabilitiesQueryKey }),
    ])
  }
  if (cliQuery?.startsWith('?')) {
    window.location.replace(`/cli/authorize${cliQuery}`)
    return
  }
  await personalSettings.refresh()
  await goto(resolve(page.state.projectReturn ?? '/'), { replace: true })
}
let username = $state('')
let password = $state('')
let submitting = $state(false)
let errorKind = $state<'invalid' | 'unavailable'>()
let usernameInput = $state<HTMLInputElement | null>(null)

const error = $derived(
  errorKind === 'invalid'
    ? m.login_invalid_credentials()
    : errorKind === 'unavailable'
      ? m.login_server_unavailable()
      : undefined,
)

async function submit(): Promise<void> {
  const submittedUsername = username.trim()
  if (submitting || !submittedUsername || !password) return

  submitting = true
  errorKind = undefined
  try {
    const session = await login(submittedUsername, password)
    queryClient.setQueryData(adminIdentityQuery.queryKey, { username: session.username })
    await onSignedIn()
  } catch (cause) {
    const status = (cause as { status?: number }).status
    errorKind = status === 400 || status === 401 ? 'invalid' : 'unavailable'
    usernameInput?.focus()
  } finally {
    submitting = false
  }
}
</script>

<svelte:head><title>{m.login_sign_stravia()}</title></svelte:head>

{#if loginView}
  {#await loginView then view}
    <view.default {cliQuery} projectReturn={page.state.projectReturn} {onSignedIn} />
  {:catch}
    <p role="alert">{m.error_reason_module_load()}</p>
  {/await}
{:else}
  <main class="auth-page">
    <AuthShell variant="slit" stage="signin">
      {#snippet brand()}
        <div class="flex min-w-0 items-center gap-2" role="img" aria-label={m.common_brand_aria_label()}>
          <div class="contents" aria-hidden="true">
            <BrandMark class="size-7 shrink-0" state={submitting ? 'running' : 'static'} />
            <p class="text-lg"><BrandWordmark /></p>
            <p class="text-xs tracking-[0.08em] text-muted-foreground">观策行</p>
          </div>
        </div>
      {/snippet}
      {#snippet headerMeta()}
        <LanguageSelector compact class="shrink-0" />
      {/snippet}
      <section aria-labelledby="login-title">
        <h1
          id="login-title"
          class="font-structural text-[1.375rem] leading-[1.2] font-semibold tracking-[-0.025em] sm:text-2xl sm:leading-[1.15]">
          {m.login_sign_stravia()}
        </h1>
        <form
          class="mt-6"
          onsubmit={(event) => {
            event.preventDefault()
            void submit()
          }}>
          <Field.FieldGroup>
            <Field.Field orientation="vertical" data-invalid={error ? true : undefined}>
              <Field.FieldLabel for="admin-username">{m.login_username()}</Field.FieldLabel>
              <Input
                id="admin-username"
                bind:ref={usernameInput}
                bind:value={username}
                autocomplete="username"
                readonly={submitting}
                aria-describedby={error ? 'login-password-error' : undefined}
                aria-invalid={error ? true : undefined}
                autofocus />
            </Field.Field>
            <Field.Field orientation="vertical" data-invalid={error ? true : undefined}>
              <Field.FieldLabel for="admin-password">{m.login_password()}</Field.FieldLabel>
              <SecretInput
                id="admin-password"
                bind:value={password}
                autocomplete="current-password"
                readonly={submitting}
                showLabel={m.login_show_password()}
                hideLabel={m.login_hide_password()}
                aria-describedby={error ? 'login-password-error' : undefined}
                aria-invalid={error ? true : undefined} />
              {#if error}<Field.FieldError id="login-password-error">{error}</Field.FieldError>{/if}
            </Field.Field>
            <Button class="w-full" type="submit" disabled={submitting || !username.trim() || !password}>
              {#if submitting}<Spinner data-icon="inline-start" />{m.login_signing_in()}{:else}{m.login_sign()}{/if}
            </Button>
          </Field.FieldGroup>
        </form>
      </section>
    </AuthShell>
  </main>
{/if}
