<script lang="ts">
import RoutePage from '#lib/components/route-page.svelte'
import * as m from '#lib/paraglide/messages.js'
import { rememberProject } from '#lib/project-selection.js'
import CheckIcon from '@lucide/svelte/icons/check'

import { claimSetup, completeSetup, getAuthState, testDatabase, type DatabaseConfig } from '#lib/auth.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import BrandMark from '#lib/components/brand-mark.svelte'
import BrandWordmark from '#lib/components/brand-wordmark.svelte'
import LanguageSelector from '#lib/components/language-selector.svelte'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Collapsible from '#lib/components/ui/collapsible/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { onMount } from 'svelte'

let loading = $state(true)
let authorized = $state(false)
let token = $state('')
let backend = $state<'sqlite' | 'postgres'>('sqlite')
let postgresUrl = $state('')
let maxConnections = $state('')
let minConnections = $state('')
let idleTimeoutSeconds = $state('')
let clientBaseUrl = $state('')
let username = $state('')
let password = $state('')
let confirmingPassword = $state('')
let claiming = $state(false)
let testing = $state(false)
let completing = $state(false)
let databaseTested = $state(false)
let databaseRevision = 0
let error = $state('')
let testError = $state('')
let advancedOpen = $state(false)

const passwordsMatch = $derived(password === confirmingPassword)
function invalidPoolValue(value: string): boolean {
  return !!value.trim() && (!/^\d+$/.test(value) || !Number.isSafeInteger(Number(value)) || Number(value) <= 0)
}
const maxInvalid = $derived(invalidPoolValue(maxConnections))
const minInvalid = $derived(invalidPoolValue(minConnections))
const idleInvalid = $derived(invalidPoolValue(idleTimeoutSeconds))
const poolInvalid = $derived(backend === 'postgres' && (maxInvalid || minInvalid || idleInvalid))
const databaseReady = $derived(backend === 'sqlite' || (postgresUrl.trim().length > 0 && !poolInvalid))

onMount(() => {
  clientBaseUrl = `${window.location.origin}${window.location.pathname.replace(/\/setup\/?$/, '').replace(/\/$/, '')}`
  void getAuthState()
    .then((state) => {
      if (state.mode !== 'setup') {
        window.location.replace(state.mode === 'server' ? '/login' : '/')
        return
      }
      authorized = state.setup_authorized
    })
    .catch((cause) => (error = errorMessage(cause)))
    .finally(() => (loading = false))
})

function errorMessage(cause: unknown): string {
  return localizeBackendErrorMessage(cause)
}

function optionalPositiveInteger(value: string): number | undefined {
  if (!value.trim()) return undefined
  const parsed = Number.parseInt(value, 10)
  return Number.isInteger(parsed) && parsed > 0 ? parsed : undefined
}

function databaseConfig(): DatabaseConfig {
  if (backend === 'sqlite') return { backend }
  return {
    backend,
    url: postgresUrl.trim(),
    ...(optionalPositiveInteger(maxConnections) ? { max_connections: optionalPositiveInteger(maxConnections) } : {}),
    ...(optionalPositiveInteger(minConnections) ? { min_connections: optionalPositiveInteger(minConnections) } : {}),
    ...(optionalPositiveInteger(idleTimeoutSeconds)
      ? { idle_timeout_seconds: optionalPositiveInteger(idleTimeoutSeconds) }
      : {}),
  }
}

// 数据库类型、URL 或连接池任一变化，都必须重新通过真实连接测试。
function invalidateDatabaseTest(): void {
  databaseRevision++
  databaseTested = false
  testError = ''
}

async function claim(): Promise<void> {
  if (claiming || !token.trim()) return
  claiming = true
  error = ''
  try {
    await claimSetup(token.trim())
    authorized = true
    token = ''
  } catch (cause) {
    error = errorMessage(cause)
  } finally {
    claiming = false
  }
}

async function testConnection(): Promise<void> {
  if (testing || completing || !databaseReady) return
  testing = true
  invalidateDatabaseTest()
  const revision = databaseRevision
  try {
    await testDatabase(databaseConfig())
    if (revision === databaseRevision) databaseTested = true
  } catch (cause) {
    if (revision === databaseRevision) testError = errorMessage(cause)
  } finally {
    testing = false
  }
}

async function complete(): Promise<void> {
  if (completing || !databaseReady || !databaseTested || !passwordsMatch) return
  completing = true
  error = ''
  try {
    await completeSetup(databaseConfig(), username.trim(), password, clientBaseUrl)
    rememberProject(null)
    window.location.replace('/login')
  } catch (cause) {
    error = errorMessage(cause)
  } finally {
    completing = false
  }
}
</script>

<svelte:head><title>{m.setup_title()} · Stravia</title></svelte:head>

<RoutePage variant="standalone">
  <div class="mx-auto flex w-full max-w-3xl flex-col gap-6">
    <header class="flex flex-col gap-4 border-b pb-5">
      <div class="flex items-center justify-between gap-4">
        <div class="flex min-w-0 items-center gap-2">
          <BrandMark
            class="size-7 shrink-0"
            state={loading || claiming || testing || completing ? 'running' : databaseTested ? 'complete' : 'static'} />
          <p class="text-lg"><BrandWordmark /></p>
        </div>
        <LanguageSelector compact class="shrink-0" />
      </div>
      <h1
        class="font-structural text-[1.375rem] leading-[1.2] font-semibold tracking-[-0.025em] text-balance sm:text-2xl sm:leading-[1.15]">
        {m.setup_title()}
      </h1>
    </header>

    {#if loading}
      <div class="flex min-h-64 items-center justify-center" role="status">
        <Spinner /> <span class="sr-only">{m.setup_loading()}</span>
      </div>
    {:else if !authorized}
      <section class="flex flex-col gap-4" aria-labelledby="setup-claim-title">
        <div class="flex flex-col gap-1">
          <h2 id="setup-claim-title" class="font-structural text-base font-semibold">{m.setup_claim_title()}</h2>
          <p class="text-sm text-muted-foreground">{m.setup_claim_description()}</p>
        </div>
        <form
          onsubmit={(event) => {
            event.preventDefault()
            void claim()
          }}>
          <Field.FieldGroup>
            <Field.Field orientation="vertical" data-invalid={error ? true : undefined}>
              <Field.FieldLabel for="setup-token">{m.setup_token()}</Field.FieldLabel>
              <Input
                id="setup-token"
                class="font-technical"
                type="password"
                bind:value={token}
                readonly={claiming}
                aria-describedby={error ? 'token-help token-error' : 'token-help'}
                autocomplete="off"
                aria-invalid={error ? true : undefined}
                autofocus />
              <Field.FieldDescription id="token-help">{m.setup_token_help()}</Field.FieldDescription>
              {#if error}<Field.FieldError id="token-error">{error}</Field.FieldError>{/if}
            </Field.Field>
            <Button class="self-start" type="submit" disabled={claiming || !token.trim()}>
              {#if claiming}<Spinner data-icon="inline-start" />{/if}{m.setup_continue()}
            </Button>
          </Field.FieldGroup>
        </form>
      </section>
    {:else}
      <!-- 数据库类型、连接池与管理员凭据是同一份资源草稿：不即时保存，只由「完成设置」整体提交。 -->
      <form
        class="flex flex-col gap-8"
        onsubmit={(event) => {
          event.preventDefault()
          void complete()
        }}>
        <section class="flex flex-col gap-3" aria-labelledby="setup-database-title">
          <div class="flex items-center gap-2">
            <h2 id="setup-database-title" class="font-structural text-base font-semibold">
              {m.setup_database_title()}
            </h2>
            <Field.FieldHelp hint={m.setup_database_description()} />
          </div>
          <Field.FieldGroup>
            <Field.Field orientation="vertical" size="setting">
              <Field.FieldLabel for="database-backend">{m.setup_database_type()}</Field.FieldLabel>
              <Select.Root
                type="single"
                value={backend}
                disabled={completing}
                onValueChange={(value: string) => {
                  if (value === 'sqlite' || value === 'postgres') {
                    backend = value
                    invalidateDatabaseTest()
                  }
                }}>
                <Select.Trigger id="database-backend" class="w-full">
                  {backend === 'sqlite' ? 'SQLite' : 'PostgreSQL'}
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    <Select.Item value="sqlite" label="SQLite">SQLite</Select.Item>
                    <Select.Item value="postgres" label="PostgreSQL">PostgreSQL</Select.Item>
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
            {#if backend === 'postgres'}
              <Field.Field orientation="vertical" data-invalid={!postgresUrl.trim() || undefined}>
                <Field.FieldLabel for="postgres-url">{m.setup_postgres_url()}</Field.FieldLabel>
                <Input
                  id="postgres-url"
                  class="font-technical"
                  type="password"
                  bind:value={postgresUrl}
                  oninput={invalidateDatabaseTest}
                  autocomplete="off"
                  readonly={completing}
                  aria-invalid={!postgresUrl.trim()}
                  placeholder="postgresql://user:password@host/database" />
              </Field.Field>
              <Collapsible.Root bind:open={advancedOpen} class="flex flex-col gap-3">
                <Collapsible.Trigger
                  aria-describedby={poolInvalid ? 'pool-error' : undefined}
                  class={buttonVariants({ variant: 'outline', class: 'self-start' })}>
                  {m.common_advanced()}
                </Collapsible.Trigger>
                <Collapsible.Content>
                  <div class="grid gap-4 sm:grid-cols-3">
                    <Field.Field orientation="vertical" size="number" data-invalid={maxInvalid || undefined}>
                      <Field.FieldLabel for="max-connections">{m.setup_max_connections()}</Field.FieldLabel>
                      <Input
                        id="max-connections"
                        type="text"
                        inputmode="numeric"
                        bind:value={maxConnections}
                        readonly={completing}
                        aria-invalid={maxInvalid}
                        aria-describedby={maxInvalid ? 'pool-error' : undefined}
                        oninput={invalidateDatabaseTest} />
                    </Field.Field>
                    <Field.Field orientation="vertical" size="number" data-invalid={minInvalid || undefined}>
                      <Field.FieldLabel for="min-connections">{m.setup_min_connections()}</Field.FieldLabel>
                      <Input
                        id="min-connections"
                        type="text"
                        inputmode="numeric"
                        bind:value={minConnections}
                        readonly={completing}
                        aria-invalid={minInvalid}
                        aria-describedby={minInvalid ? 'pool-error' : undefined}
                        oninput={invalidateDatabaseTest} />
                    </Field.Field>
                    <Field.Field orientation="vertical" size="number" data-invalid={idleInvalid || undefined}>
                      <Field.FieldLabel for="idle-timeout">{m.setup_idle_timeout()}</Field.FieldLabel>
                      <Input
                        id="idle-timeout"
                        type="text"
                        inputmode="numeric"
                        bind:value={idleTimeoutSeconds}
                        readonly={completing}
                        aria-invalid={idleInvalid}
                        aria-describedby={idleInvalid ? 'pool-error' : undefined}
                        oninput={invalidateDatabaseTest} />
                    </Field.Field>
                  </div>
                </Collapsible.Content>
              </Collapsible.Root>
              {#if poolInvalid}<Field.FieldError id="pool-error">{m.setup_pool_invalid()}</Field.FieldError>{/if}
            {/if}
            <div class="flex flex-col items-start gap-2">
              <Button
                type="button"
                variant="outline"
                disabled={testing || completing || !databaseReady}
                onclick={() => void testConnection()}>
                {#if testing}<Spinner data-icon="inline-start" />{:else if databaseTested}<CheckIcon
                    data-icon="inline-start" />{/if}
                {testing ? m.setup_testing_connection() : m.setup_test_connection()}
              </Button>
              {#if databaseTested}
                <p class="text-sm text-muted-foreground" role="status">{m.setup_connection_succeeded()}</p>
              {:else if testError}
                <Field.FieldError>{testError}</Field.FieldError>
              {/if}
            </div>
          </Field.FieldGroup>
        </section>

        <section class="flex flex-col gap-3" aria-labelledby="setup-admin-title">
          <h2 id="setup-admin-title" class="font-structural text-base font-semibold">{m.setup_admin_title()}</h2>
          <Field.FieldGroup>
            <Field.Field orientation="vertical">
              <Field.FieldLabel for="setup-client-base-url">{m.artifact_client_base_url()}</Field.FieldLabel>
              <Field.FieldDescription id="client-url-help">{m.artifact_client_base_help()}</Field.FieldDescription>
              <Input
                id="setup-client-base-url"
                type="url"
                aria-describedby="client-url-help"
                readonly={completing}
                required
                bind:value={clientBaseUrl} />
            </Field.Field>
            <Field.Field orientation="vertical">
              <Field.FieldLabel for="setup-username">{m.login_username()}</Field.FieldLabel>
              <Input id="setup-username" bind:value={username} readonly={completing} autocomplete="username" />
            </Field.Field>
            <Field.Field orientation="vertical">
              <Field.FieldLabel for="setup-password">{m.login_password()}</Field.FieldLabel>
              <Input
                id="setup-password"
                type="password"
                bind:value={password}
                readonly={completing}
                autocomplete="new-password" />
            </Field.Field>
            <Field.Field
              orientation="vertical"
              data-invalid={confirmingPassword.length > 0 && !passwordsMatch ? true : undefined}>
              <Field.FieldLabel for="setup-confirm-password">{m.setup_confirm_password()}</Field.FieldLabel>
              <Input
                id="setup-confirm-password"
                type="password"
                bind:value={confirmingPassword}
                readonly={completing}
                aria-describedby={confirmingPassword.length > 0 && !passwordsMatch ? 'password-match-error' : undefined}
                autocomplete="new-password"
                aria-invalid={confirmingPassword.length > 0 && !passwordsMatch} />
              {#if confirmingPassword.length > 0 && !passwordsMatch}
                <Field.FieldError id="password-match-error">{m.setup_passwords_must_match()}</Field.FieldError>
              {/if}
            </Field.Field>
          </Field.FieldGroup>
        </section>

        <div class="flex flex-col items-start gap-3">
          {#if error}<Field.FieldError>{error}</Field.FieldError>{/if}
          {#if !databaseTested}<p class="text-sm text-muted-foreground">{m.setup_test_required()}</p>{/if}
          <Button type="submit" disabled={completing || !databaseReady || !databaseTested || !passwordsMatch}>
            {#if completing}<Spinner data-icon="inline-start" />{/if}{m.setup_complete()}
          </Button>
        </div>
      </form>
    {/if}
  </div>
</RoutePage>
