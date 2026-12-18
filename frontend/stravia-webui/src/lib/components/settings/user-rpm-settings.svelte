<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { toast } from 'svelte-sonner'

import { admin } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '#lib/components/settings/settings-section.svelte'
import FormSheet from '#lib/components/form-sheet.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'

const queryClient = useQueryClient()
const queryKey = ['user-quota', 'rpm'] as const
const quota = createQuery(() => ({ queryKey, queryFn: admin.userRpm.get }))
let open = $state(false)
let draft = $state('')
let saving = $state(false)
let error = $state('')
const limit = $derived(draft === '' ? null : Number(draft))
const invalid = $derived(limit !== null && (!/^\d+$/.test(draft) || limit < 1 || limit > 2147483647))

function edit(): void {
  draft = String(quota.data?.rpm_limit ?? '')
  error = ''
  open = true
}

async function save(): Promise<void> {
  if (invalid || limit === quota.data?.rpm_limit) return
  saving = true
  error = ''
  try {
    queryClient.setQueryData(queryKey, await admin.userRpm.save(limit))
    open = false
    toast.success(m.rpm_saved())
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  } finally {
    saving = false
  }
}
</script>

<SettingsSection id="user-rpm" title={m.user_rpm_title()}>
  {#if quota.error}
    <div class="p-4">
      <RequestFailure
        title={m.user_rpm_load_failed()}
        message={localizeBackendErrorMessage(quota.error)}
        retry={() => void quota.refetch()}
        retrying={quota.isFetching} />
    </div>
  {:else if quota.isPending}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {:else}
    <SettingRow
      title={m.user_rpm_limit()}
      description={m.user_rpm_scope()}
      value={quota.data.rpm_limit === null
        ? m.api_key_editor_unlimited()
        : m.rpm_value({ limit: quota.data.rpm_limit })}
      onedit={edit} />
  {/if}
</SettingsSection>

<FormSheet
  bind:open
  title={m.user_rpm_limit()}
  draft={() => draft}
  submitLabel={m.rpm_save_limit()}
  submitDisabled={invalid || limit === quota.data?.rpm_limit}
  {saving}
  {error}
  onsubmit={save}>
  <Field.Field data-invalid={invalid || undefined}>
    <Field.FieldLabel for="user-rpm-limit">{m.rpm_requests_per_minute()}</Field.FieldLabel>
    <Input
      id="user-rpm-limit"
      inputmode="numeric"
      bind:value={draft}
      aria-invalid={invalid}
      disabled={saving}
      placeholder={m.api_key_editor_unlimited()} />
    <Field.FieldDescription>{m.api_key_editor_rpm_limit_help()}</Field.FieldDescription>
    {#if invalid}<Field.FieldError>{m.user_rpm_invalid()}</Field.FieldError>{/if}
  </Field.Field>
</FormSheet>
