<script lang="ts">
import { tick } from 'svelte'
import { useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'
import * as m from '#lib/paraglide/messages.js'

import { adminIdentityQuery } from '#lib/admin-client.js'
import { changeCredentials } from '#lib/auth.js'
import { extractBackendErrorCode, localizeBackendErrorMessage } from '#lib/backend-error.js'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'

let { username }: { username: string } = $props()

const queryClient = useQueryClient()

let usernameOpen = $state(false)
let nextUsername = $state('')
let usernameCurrentPassword = $state('')
let savingUsername = $state(false)
let usernameError = $state('')

let passwordOpen = $state(false)
let passwordCurrentPassword = $state('')
let newPassword = $state('')
let confirmPassword = $state('')
let savingPassword = $state(false)
let passwordError = $state('')

const trimmedUsername = $derived(nextUsername.trim())
const usernameIncomplete = $derived(!usernameCurrentPassword || !trimmedUsername || trimmedUsername === username)
const passwordMismatch = $derived(confirmPassword.length > 0 && newPassword !== confirmPassword)
const passwordIncomplete = $derived(!passwordCurrentPassword || !newPassword || newPassword !== confirmPassword)

function formatCredentialError(cause: unknown): string {
  if (extractBackendErrorCode(cause) === 'invalid_credentials') {
    return m.account_current_password_incorrect()
  }
  return localizeBackendErrorMessage(cause)
}

function resetUsername(): void {
  nextUsername = username
  usernameCurrentPassword = ''
  usernameError = ''
}

function openUsernameEditor(): void {
  resetUsername()
  usernameOpen = true
}

async function saveUsername(): Promise<void> {
  if (savingUsername || usernameIncomplete) return
  savingUsername = true
  usernameError = ''
  try {
    const result = await changeCredentials({ currentPassword: usernameCurrentPassword, username: trimmedUsername })
    if (result.sessions_revoked) {
      usernameOpen = false
      savingUsername = false
      resetUsername()
      await tick()
      window.location.replace('/login')
      return
    }
    const updatedUsername = result.username?.trim() || trimmedUsername
    await queryClient.cancelQueries({ queryKey: adminIdentityQuery.queryKey, exact: true })
    queryClient.setQueryData(adminIdentityQuery.queryKey, { username: updatedUsername })
    usernameOpen = false
    nextUsername = updatedUsername
    usernameCurrentPassword = ''
    toast.success(m.account_username_updated())
  } catch (cause) {
    usernameError = formatCredentialError(cause)
  } finally {
    savingUsername = false
  }
}

function resetPassword(): void {
  passwordCurrentPassword = ''
  newPassword = ''
  confirmPassword = ''
  passwordError = ''
}

function openPasswordEditor(): void {
  resetPassword()
  passwordOpen = true
}

async function savePassword(): Promise<void> {
  if (savingPassword || passwordIncomplete) return
  savingPassword = true
  passwordError = ''
  try {
    await changeCredentials({ currentPassword: passwordCurrentPassword, password: newPassword })
    passwordOpen = false
    savingPassword = false
    resetPassword()
    await tick()
    window.location.replace('/login')
  } catch (cause) {
    passwordError = formatCredentialError(cause)
  } finally {
    savingPassword = false
  }
}
</script>

<SettingsSection id="credentials" title={m.account_sign_in_section()}>
  <SettingRow title={m.login_username()} value={username} onedit={openUsernameEditor} />
  <SettingRow title={m.login_password()} layout="inline" onedit={openPasswordEditor} />
</SettingsSection>

<FormSheet
  bind:open={usernameOpen}
  title={m.account_change_username()}
  draft={() => [nextUsername, usernameCurrentPassword]}
  submitLabel={m.account_save_username()}
  saving={savingUsername}
  submitDisabled={usernameIncomplete}
  error={usernameError}
  onclose={resetUsername}
  onsubmit={saveUsername}>
  <Field.FieldGroup>
    <Field.Field>
      <Field.FieldLabel for="account-username">{m.login_username()}</Field.FieldLabel>
      <Input id="account-username" bind:value={nextUsername} disabled={savingUsername} autocomplete="username" />
    </Field.Field>
    <Field.Field data-invalid={usernameError ? true : undefined}>
      <Field.FieldLabel for="username-current-password">{m.settings_current_password()}</Field.FieldLabel>
      <Input
        id="username-current-password"
        type="password"
        bind:value={usernameCurrentPassword}
        disabled={savingUsername}
        autocomplete="current-password"
        aria-invalid={usernameError ? true : undefined} />
    </Field.Field>
  </Field.FieldGroup>
</FormSheet>

<FormSheet
  bind:open={passwordOpen}
  title={m.account_change_password()}
  draft={() => [passwordCurrentPassword, newPassword, confirmPassword]}
  submitLabel={m.account_save_password()}
  footerNote={m.settings_credentials_sign_out()}
  saving={savingPassword}
  submitDisabled={passwordIncomplete}
  error={passwordError}
  onclose={resetPassword}
  onsubmit={savePassword}>
  <Field.FieldGroup>
    <Field.Field data-invalid={passwordError ? true : undefined}>
      <Field.FieldLabel for="password-current-password">{m.settings_current_password()}</Field.FieldLabel>
      <Input
        id="password-current-password"
        type="password"
        bind:value={passwordCurrentPassword}
        disabled={savingPassword}
        autocomplete="current-password"
        aria-invalid={passwordError ? true : undefined} />
    </Field.Field>
    <Field.Field>
      <Field.FieldLabel for="new-password">{m.settings_new_password()}</Field.FieldLabel>
      <Input
        id="new-password"
        type="password"
        bind:value={newPassword}
        disabled={savingPassword}
        autocomplete="new-password" />
    </Field.Field>
    <Field.Field data-invalid={passwordMismatch ? true : undefined}>
      <Field.FieldLabel for="confirm-password">{m.setup_confirm_password()}</Field.FieldLabel>
      <Input
        id="confirm-password"
        type="password"
        bind:value={confirmPassword}
        disabled={savingPassword}
        autocomplete="new-password"
        aria-invalid={passwordMismatch}
        aria-describedby={passwordMismatch ? 'confirm-password-error' : undefined} />
      {#if passwordMismatch}<Field.FieldError id="confirm-password-error">
          {m.setup_passwords_must_match()}
        </Field.FieldError>{/if}
    </Field.Field>
  </Field.FieldGroup>
</FormSheet>
