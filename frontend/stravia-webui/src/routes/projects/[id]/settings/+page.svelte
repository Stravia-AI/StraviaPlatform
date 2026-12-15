<script lang="ts">
import { resolve } from '$app/paths'
import { createQuery } from '@tanstack/svelte-query'
import { currencyQueryOptions } from '#lib/admin-client.js'
import { adminPath } from '#lib/admin-workspace.js'
import ProjectIcon from '#lib/components/project-icon.svelte'
import PageHeader from '#lib/components/page-header.svelte'
import RoutePage from '#lib/components/route-page.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { formatLogTime } from '#lib/format.js'
import { displayCurrency, formatAmount } from '#lib/money.js'
import * as m from '#lib/paraglide/messages.js'
import { getProjectWorkspace, projectPath } from '#lib/project-workspace.js'

const current = getProjectWorkspace()
const project = $derived(current())
const currency = createQuery(() => currencyQueryOptions())
const display = $derived(displayCurrency(currency.data ?? null))
const scope = $derived(
  project.allow_all_models
    ? m.common_all_models()
    : project.model_ids.length
      ? m.api_key_editor_allowed_model_count({ count: project.model_ids.length })
      : m.projects_no_models_allowed(),
)
</script>

<svelte:head><title>{m.projects_settings()} · {project.name} · Stravia</title></svelte:head>
<RoutePage variant="settings">
  <PageHeader title={m.projects_settings()}>
    {#snippet actions()}
      <Button variant="outline" size="sm" href={resolve(adminPath('projects/' + encodeURIComponent(project.id)))}>
        {m.projects_edit()}
      </Button>
    {/snippet}
  </PageHeader>
  <section class="flex min-w-0 items-start gap-3" aria-label={m.projects_basics()}>
    <span class="grid size-10 shrink-0 place-items-center rounded-lg bg-muted text-foreground">
      <ProjectIcon icon={project.icon} class="size-5" />
    </span>
    <div class="min-w-0 space-y-1 [overflow-wrap:anywhere]">
      <h2 class="route-section-title">{project.name}</h2>
      {#if project.description}<p class="text-sm whitespace-pre-wrap text-muted-foreground">
          {project.description}
        </p>{/if}
    </div>
  </section>
  <section class="route-section">
    <h2 class="route-section-title">{m.projects_resources()}</h2>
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
</RoutePage>
