<script lang="ts">
import { diagnosticMode, type DiagnosticMode } from '#lib/observation-diagnostic-mode.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import * as m from '#lib/paraglide/messages.js'
</script>

<SegmentedControl
  ariaLabel={m.observation_diagnostics()}
  value={$diagnosticMode}
  onValueChange={(value: DiagnosticMode) => diagnosticMode.set(value)}
  options={[
    { value: 'simple', label: m.observation_diag_simple() },
    { value: 'professional', label: m.observation_diag_pro() },
  ]} />
