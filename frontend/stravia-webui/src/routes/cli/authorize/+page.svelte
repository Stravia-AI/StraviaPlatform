<script lang="ts">
import { page } from '$app/state'
import { adminRequest } from '#lib/admin-client.js'
import RoutePage from '#lib/components/route-page.svelte'
import LanguageSelector from '#lib/components/language-selector.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as m from '#lib/paraglide/messages.js'

type Consent = { username: string | null; projects: { id: string; name: string }[] }
type DeviceConsent = Consent & { request_id: string; user_code: string }

const device = $derived(page.url.search === '?device')
let userCode = $state('')
let verified = $state.raw<DeviceConsent | null>(null)
let invalidCode = $state(false)
let decision = $state<boolean | null>(null)

let projectId = $state('')
let pending = $state(false)
let failed = $state(false)
const consent = $derived(
  device ? verified : window.top === window ? adminRequest<Consent>('GET', `/cli/authorize${page.url.search}`) : null,
)

async function verify(event: SubmitEvent) {
  event.preventDefault()
  if (pending) return
  invalidCode = false
  pending = true
  try {
    verified = await adminRequest<DeviceConsent>('POST', '/cli/device/verify', { user_code: userCode })
  } catch (error) {
    if ((error as { status?: number } | null)?.status === 400) invalidCode = true
    else failed = true
  } finally {
    pending = false
  }
}

async function decide(approved: boolean) {
  if (pending) return
  pending = true
  try {
    if (device && verified) {
      await adminRequest<void>('POST', '/cli/device/authorize', {
        user_code: verified.user_code,
        request_id: verified.request_id,
        approved,
        project_id: projectId,
      })
      decision = approved
      return
    }
    const result = await adminRequest<{ redirect_uri: string }>('POST', '/cli/authorize', {
      ...Object.fromEntries(page.url.searchParams),
      approved,
      project_id: projectId,
    })
    window.location.replace(result.redirect_uri)
  } catch {
    failed = true
  }
}
</script>

<svelte:head>
  <title>{m.cli_authorize_title()} · Stravia</title>
  <meta name="referrer" content="no-referrer" />
</svelte:head>

<RoutePage variant="standalone">
  <section class="flex w-full max-w-md min-w-0 flex-col gap-5" aria-labelledby="cli-title">
    <header class="flex flex-wrap items-center justify-between gap-2 border-b pb-4">
      <h1 id="cli-title" class="font-structural text-xl font-semibold">{m.cli_authorize_title()}</h1>
      <LanguageSelector compact />
    </header>
    <p class="text-sm wrap-anywhere text-muted-foreground">{page.url.origin}</p>
    {#if window.top !== window || failed}
      <Field.FieldError>{m.cli_authorize_failed()}</Field.FieldError>
    {:else if decision !== null}
      <p role="status">{decision ? m.cli_device_approved() : m.cli_device_denied()}</p>
    {:else if device && !verified}
      <form onsubmit={verify}>
        <Field.FieldGroup>
          <Field.Field data-invalid={invalidCode || undefined}>
            <Field.FieldLabel for="cli-device-code">{m.cli_device_code()}</Field.FieldLabel>
            <Input
              id="cli-device-code"
              bind:value={userCode}
              required
              autocomplete="off"
              autocapitalize="characters"
              spellcheck={false}
              disabled={pending}
              aria-invalid={invalidCode}
              aria-describedby="cli-code-description" />
            <Field.FieldDescription id="cli-code-description">{m.cli_device_instruction()}</Field.FieldDescription>
            {#if invalidCode}
              <Field.FieldError>{m.cli_device_invalid()}</Field.FieldError>
            {/if}
          </Field.Field>
          <Button type="submit" disabled={pending || !userCode.trim()}>{m.cli_device_continue()}</Button>
        </Field.FieldGroup>
      </form>
    {:else if consent}
      {#await consent}
        <p role="status">{m.common_loading()}</p>
      {:then info}
        <p class="wrap-anywhere">{m.cli_authorize_user({ username: info.username ?? '' })}</p>
        {#if device && verified}
          <strong class="font-mono text-xl tracking-widest">{verified.user_code}</strong>
          <p class="text-sm text-muted-foreground">{m.cli_device_warning()}</p>
        {:else}
          <p class="text-sm text-muted-foreground">{m.cli_authorize_warning()}</p>
        {/if}
        <Field.FieldGroup>
          {#if info.projects.length}
            <Field.Field>
              <Field.FieldLabel for="cli-project">{m.cli_authorize_project()}</Field.FieldLabel>
              <Select.Root type="single" bind:value={projectId} disabled={pending}>
                <Select.Trigger id="cli-project" class="w-full">
                  <span class="truncate">
                    {info.projects.find((item) => item.id === projectId)?.name ?? m.cli_authorize_select()}
                  </span>
                </Select.Trigger>
                <Select.Content>
                  <Select.Group>
                    {#each info.projects as project (project.id)}
                      <Select.Item value={project.id} label={project.name}>{project.name}</Select.Item>
                    {/each}
                  </Select.Group>
                </Select.Content>
              </Select.Root>
            </Field.Field>
          {:else}
            <Field.FieldError>{m.cli_authorize_no_projects()}</Field.FieldError>
          {/if}
          <Field.Field orientation="horizontal">
            <Button variant="outline" disabled={pending} onclick={() => void decide(false)}>
              {device ? m.cli_device_deny() : m.common_cancel()}
            </Button>
            <Button disabled={pending || !projectId} onclick={() => void decide(true)}>
              {m.cli_authorize_confirm()}
            </Button>
          </Field.Field>
        </Field.FieldGroup>
      {:catch}
        <Field.FieldError>{m.cli_authorize_failed()}</Field.FieldError>
      {/await}
    {/if}
  </section>
</RoutePage>
