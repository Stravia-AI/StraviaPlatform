<script lang="ts">
import { resolve } from '$app/paths'
import { createQuery, useQueryClient } from '@tanstack/svelte-query'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'
import { admin, currencyQueryOptions } from '#lib/admin-client.js'
import { adminPath } from '#lib/admin-workspace.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'
import { DraftBaseline, DraftGuard } from '#lib/draft-guard.svelte.js'
import { formatLogTime } from '#lib/format.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'
import type { Project } from '#lib/types.js'

const current = getProjectWorkspace()
const project = $derived(current())
const queryClient = useQueryClient()
const currency = createQuery(() => currencyQueryOptions())
const display = $derived(displayCurrency(currency.data ?? null))
const scope = $derived(
  project.allow_all_models
    ? m.common_all_models()
    : project.model_ids.length
      ? m.api_key_editor_allowed_model_count({ count: project.model_ids.length })
      : m.projects_no_models_allowed(),
)
let name = $state('')
let description = $state('')
let saving = $state(false)
const baseline = new DraftBaseline(() => [name, description])
const guard = new DraftGuard({ dirty: () => baseline.dirty, busy: () => saving })

function reset(value: Project) {
  name = value.name
  description = value.description
  baseline.reset()
}

$effect(() => {
  const latest = project
  if (untrack(() => !baseline.dirty)) reset(latest)
})

async function save(event: SubmitEvent) {
  event.preventDefault()
  if (saving || !baseline.dirty) return
  if (!name.trim()) {
    toast.error(m.projects_name_required())
    return
  }
  saving = true
  try {
    const updated = await admin.projects.update(project.id, { name: name.trim(), description: description.trim() })
    reset(updated)
    queryClient.setQueryData(['project', updated.id], updated)
    await queryClient.invalidateQueries({ queryKey: ['projects'] })
    toast.success(m.projects_saved())
  } catch (error) {
    toast.error(localizeBackendErrorMessage(error))
  } finally {
    saving = false
  }
}
</script>

<svelte:head><title>{m.projects_settings()} · {project.name} · Stravia</title></svelte:head>
<DraftDiscardDialog {guard} />
<div class="route-page route-page-column">
  <PageHeader title={m.projects_settings()} />
  <form class="space-y-6" onsubmit={save}>
    <Field.Group>
      <Field.Field>
        <Field.Label for="project-name">{m.projects_name()}</Field.Label>
        <Input id="project-name" bind:value={name} required disabled={saving} />
      </Field.Field>
      <Field.Field>
        <Field.Label for="project-description">{m.projects_description_label()}</Field.Label>
        <Textarea id="project-description" bind:value={description} rows={3} disabled={saving} />
      </Field.Field>
    </Field.Group>
    <div class="sticky bottom-0 z-20 flex justify-end gap-2 border-t bg-background py-2">
      <Button
        type="button"
        variant="outline"
        disabled={!baseline.dirty || guard.busy}
        onclick={() => guard.request(() => reset(project))}>
        {m.common_cancel()}
      </Button>
      <Button type="submit" disabled={!baseline.dirty || guard.busy}>
        {#if saving}<Spinner data-icon="inline-start" />{/if}{m.common_save()}
      </Button>
    </div>
  </form>
  <section class="route-section">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <h2 class="text-base font-semibold">{m.projects_quotas()}</h2>
      <Button variant="outline" size="sm" href={resolve(adminPath('projects/' + encodeURIComponent(project.id)))}>
        {m.projects_allocate()}
      </Button>
    </div>
    <SettingRow title={m.projects_allowed_models()} value={scope}>
      <Button variant="link" size="sm" href={resolve(projectPath(project.id, 'models'))}>
        {m.project_models_title()}
      </Button>
    </SettingRow>
    <SettingRow
      title={m.projects_rpm_limit()}
      value={project.rpm_limit == null ? m.api_key_editor_unlimited() : String(project.rpm_limit)}
      layout="inline" />
    <SettingRow
      title={m.projects_spend_limit()}
      value={project.spend_limit == null
        ? m.api_key_editor_unlimited()
        : formatAmount(project.spend_limit, display.symbol)}
      layout="inline" />
    <SettingRow
      title={m.projects_expires_at()}
      value={project.expires_at ? formatLogTime(project.expires_at) : m.api_keys_never()}
      layout="inline" />
  </section>
</div>
