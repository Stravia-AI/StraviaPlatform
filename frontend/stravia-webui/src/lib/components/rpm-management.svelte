<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { toast } from 'svelte-sonner'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatNumber } from '#lib/format.js'
import RequestFailure from '#lib/components/request-failure.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import SettingsSection from '@dawnroof/ui/components/settings-section'
import FormSheet from '#lib/components/form-sheet.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import RpmNumberInput from './rpm-number-input.svelte'
import { Separator } from '#lib/components/ui/separator/index.js'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { createRpmWriter, createRpmQuery, type RpmConfig } from '#lib/rpm.js'

const query = createRpmQuery()
const write = createRpmWriter()

type Draft = Pick<RpmConfig, 'preferred_wait_ms' | 'total_wait_ms' | 'queue_capacity'>

let original: RpmConfig | undefined
let open = $state(false)
let draft = $state<Draft>({ preferred_wait_ms: 0, total_wait_ms: 0, queue_capacity: 0 })
let saving = $state(false)
let error = $state('')

const config = $derived(query.data)
const destinationCount = $derived(config?.destinations.filter((item) => item.rpm_limit != null).length ?? 0)

function openEditor(): void {
  if (!config) return
  original = config
  draft = {
    preferred_wait_ms: config.preferred_wait_ms,
    total_wait_ms: config.total_wait_ms,
    queue_capacity: config.queue_capacity,
  }
  error = ''
  open = true
}

async function save(): Promise<void> {
  if (saving || !original) return
  saving = true
  error = ''
  try {
    const queue = {
      preferred_wait_ms: Number(draft.preferred_wait_ms),
      total_wait_ms: Number(draft.total_wait_ms),
      queue_capacity: Number(draft.queue_capacity),
    }
    await write({ ...original, ...queue })
    open = false
    toast.success(m.rpm_saved())
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  } finally {
    saving = false
  }
}
</script>

<SettingsSection id="rpm" titleId="rpm-wait-title" title={m.rpm_wait_title()}>
  {#snippet action()}
    {#if config}
      <Button type="button" variant="outline" size="sm" onclick={openEditor}>{m.common_edit()}</Button>
    {/if}
  {/snippet}
  {#if query.error}
    <div class="p-4">
      <RequestFailure
        message={localizeBackendErrorMessage(query.error)}
        retry={() => void query.refetch()}
        retrying={query.isFetching} />
    </div>
  {:else if config}
    <SettingRow layout="inline" title={m.rpm_preferred_wait()} value={`${formatNumber(config.preferred_wait_ms)} ms`} />
    <SettingRow layout="inline" title={m.rpm_total_wait()} value={`${formatNumber(config.total_wait_ms)} ms`} />
    <SettingRow layout="inline" title={m.rpm_queue_capacity()} value={String(config.queue_capacity)} />
  {:else}
    <div class="p-4" aria-busy="true"><Skeleton class="h-9" /></div>
  {/if}
</SettingsSection>

<FormSheet
  bind:open
  title={m.rpm_wait_title()}
  description={m.rpm_instance_help()}
  draft={() => draft}
  submitLabel={m.common_save_settings()}
  {saving}
  {error}
  onsubmit={save}>
  <Field.FieldGroup>
    <Field.Field size="setting">
      <Field.FieldLabel for="rpm-preferred-wait" hint={m.rpm_default_value({ value: 5000 })}>
        {m.rpm_preferred_wait()}
      </Field.FieldLabel>
      <RpmNumberInput
        id="rpm-preferred-wait"
        unit="ms"
        required
        min="0"
        bind:value={draft.preferred_wait_ms}
        disabled={saving} />
    </Field.Field>
    <Field.Field size="setting">
      <Field.FieldLabel for="rpm-total-wait" hint={m.rpm_default_value({ value: 30000 })}>
        {m.rpm_total_wait()}
      </Field.FieldLabel>
      <RpmNumberInput
        id="rpm-total-wait"
        unit="ms"
        min={draft.preferred_wait_ms ?? 0}
        required
        bind:value={draft.total_wait_ms}
        disabled={saving} />
    </Field.Field>
    <Field.Field size="setting">
      <Field.FieldLabel for="rpm-queue-capacity" hint={m.rpm_default_value({ value: 128 })}>
        {m.rpm_queue_capacity()}
      </Field.FieldLabel>
      <RpmNumberInput
        id="rpm-queue-capacity"
        unit={m.rpm_queue_unit()}
        required
        min="1"
        bind:value={draft.queue_capacity}
        disabled={saving} />
    </Field.Field>
    <Separator />
    <Field.Description>
      {destinationCount ? m.rpm_destinations({ count: destinationCount }) : m.rpm_no_destinations()}
    </Field.Description>
  </Field.FieldGroup>
</FormSheet>
