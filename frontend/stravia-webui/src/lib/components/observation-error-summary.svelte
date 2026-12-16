<script lang="ts">
let {
  message,
  code,
  status,
  source,
}: { message?: string | null; code?: string | null; status?: number | null; source?: string } = $props()

const summary = $derived(message || code || '—')
const details = $derived(
  [status == null ? null : `HTTP ${status}`, code === summary ? null : code, source].filter(Boolean).join(' · '),
)
</script>

<span class="block truncate" title={summary}>{summary}</span>
{#if details}
  <span class="block truncate font-technical text-xs text-muted-foreground" title={details}>{details}</span>
{/if}
