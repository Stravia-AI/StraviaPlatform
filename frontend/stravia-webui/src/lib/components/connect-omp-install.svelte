<script lang="ts">
import DownloadIcon from '@lucide/svelte/icons/download'
import * as m from '#lib/paraglide/messages.js'
import { isTauri } from '#lib/admin-client.js'
import type { ConnectClientApplyPlan } from '#lib/connect-client-apply.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

interface Props {
  plan: ConnectClientApplyPlan
  upgradeOnly: boolean
  applying: boolean
  onApply: () => Promise<void>
}

let { plan, upgradeOnly, applying, onApply }: Props = $props()
const description = $derived(upgradeOnly ? m.connect_omp_upgrade_description() : m.connect_omp_desktop())
let confirming = $state(false)

function download(filename: string, content: string): void {
  const href = URL.createObjectURL(new Blob([content], { type: 'application/octet-stream' }))
  const anchor = document.createElement('a')
  anchor.href = href
  anchor.download = filename
  anchor.click()
  URL.revokeObjectURL(href)
}
</script>

<div class="mb-3 flex min-w-0 flex-col gap-3 text-sm text-pretty">
  {#if isTauri}
    <p>{description}</p>
    <ul class="font-technical break-all">
      {#each plan.paths as path (path)}<li>{path}</li>{/each}
    </ul>
    <Button class="self-start" disabled={applying} onclick={() => (confirming = true)}>
      {#if applying}<Spinner data-icon="inline-start" />{/if}
      {applying ? m.connect_applying() : upgradeOnly ? m.connect_omp_upgrade() : m.connect_apply()}
    </Button>
    <AlertDialog.Root bind:open={confirming}>
      <AlertDialog.Content>
        <AlertDialog.Header>
          <AlertDialog.Title>
            {upgradeOnly ? m.connect_omp_upgrade_confirm() : m.connect_omp_confirm()}
          </AlertDialog.Title>
          <AlertDialog.Description>{description}</AlertDialog.Description>
        </AlertDialog.Header>
        <AlertDialog.Footer>
          <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
          <AlertDialog.Action onclick={() => void onApply()}>
            {upgradeOnly ? m.connect_omp_upgrade() : m.connect_omp_apply()}
          </AlertDialog.Action>
        </AlertDialog.Footer>
      </AlertDialog.Content>
    </AlertDialog.Root>
  {:else}
    <p>{m.connect_omp_secret()}</p>
    <ol class="flex list-decimal flex-col gap-1 ps-5 wrap-anywhere">
      <li>{m.connect_omp_backup()}</li>
      <li>{m.connect_omp_migrate()}</li>
      <li>{m.connect_omp_install()}</li>
    </ol>
    {#each plan.downloads ?? [] as file (file.path)}
      {@const name = file.path.slice(file.path.lastIndexOf('/') + 1)}
      <div class="flex flex-wrap items-center gap-2">
        <Button variant="outline" onclick={() => download(name, file.content)}>
          <DownloadIcon data-icon="inline-start" />{m.connect_omp_download({ name })}
        </Button>
        <code class="font-technical break-all">{file.path}</code>
      </div>
    {/each}
  {/if}
</div>
