<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import type { WorkerDetailView } from '#lib/types/worker.js'
import { AUDIO_ENGINE, supportsTextRetrieval, TEXT_ENGINE } from '#lib/worker-text.js'
import * as Field from '#lib/components/ui/field/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'

let {
  worker,
  value,
  onValueChange,
  disabled = false,
}: { worker: WorkerDetailView; value: string; onValueChange: (engineId: string) => void; disabled?: boolean } = $props()
const textSupported = $derived(supportsTextRetrieval(worker))
</script>

<Field.Field>
  <Field.Label>{m.workers_import_engine_label()}</Field.Label>
  <SegmentedControl
    options={[
      { value: AUDIO_ENGINE, label: AUDIO_ENGINE },
      { value: TEXT_ENGINE, label: TEXT_ENGINE, disabled: !textSupported },
    ]}
    {value}
    {onValueChange}
    {disabled}
    ariaLabel={m.workers_import_engine_label()} />
  {#if !textSupported}
    <Field.Description>{m.workers_text_unsupported()}</Field.Description>
  {/if}
</Field.Field>
