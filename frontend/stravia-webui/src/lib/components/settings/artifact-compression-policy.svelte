<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { toast } from 'svelte-sonner'
import { DEFAULT_IMAGE_COMPRESSION_SETTINGS, type ImageCompressionSettings } from '#lib/admin-client.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import FormSection from '@dawnroof/ui/components/form-section'
import FormSheet from '#lib/components/form-sheet.svelte'
import SettingRow from '#lib/components/setting-row.svelte'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import * as InputGroup from '#lib/components/ui/input-group/index.js'
import { Switch } from '#lib/components/ui/switch/index.js'

interface Props {
  settings: ImageCompressionSettings
  disabled: boolean
  onsave: (policy: Partial<Omit<ImageCompressionSettings, 'enabled'>>) => Promise<void>
}

let { settings, disabled, onsave }: Props = $props()

const KIB = 1024
const MIB = 1024 * 1024
const MAX_MIN_SOURCE_KIB = 100 * 1024

interface ImageCompressionDraft {
  tool_results_static: boolean
  budget_watermark: boolean
  min_source_kib: number | string | null
  max_edge: number | string | null
  jpeg_quality: number | string | null
  trigger_total_mib: number | string | null
  target_total_mib: number | string | null
  keep_recent_turns: number | string | null
}

function bytesToKiB(bytes: number): number {
  return Math.round(bytes / KIB)
}

function bytesToMiB(bytes: number): number {
  return Math.round(bytes / MIB)
}

function parseInteger(value: number | string | null | undefined): number | null {
  if (typeof value === 'number') return Number.isInteger(value) ? value : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    const parsed = Number(trimmed)
    return Number.isInteger(parsed) ? parsed : null
  }
  return null
}

function toCompressionDraft(source: ImageCompressionSettings): ImageCompressionDraft {
  return {
    tool_results_static: source.tool_results_static,
    budget_watermark: source.budget_watermark,
    min_source_kib: bytesToKiB(source.min_source_bytes),
    max_edge: source.max_edge,
    jpeg_quality: source.jpeg_quality,
    trigger_total_mib: bytesToMiB(source.trigger_total_bytes),
    target_total_mib: bytesToMiB(source.target_total_bytes),
    keep_recent_turns: source.keep_recent_turns,
  }
}

function compressionStrategySummary(settings: ImageCompressionSettings): string {
  if (settings.tool_results_static && settings.budget_watermark) return m.artifact_image_compression_strategy_both()
  if (settings.tool_results_static) return m.artifact_image_compression_strategy_static()
  if (settings.budget_watermark) return m.artifact_image_compression_strategy_budget()
  return m.artifact_image_compression_strategy_none()
}

function compressionSpecSummary(settings: ImageCompressionSettings): string {
  if (settings.budget_watermark) {
    return m.artifact_image_compression_summary_budget({
      maxEdge: settings.max_edge,
      quality: settings.jpeg_quality,
      triggerMiB: bytesToMiB(settings.trigger_total_bytes),
      targetMiB: bytesToMiB(settings.target_total_bytes),
    })
  }
  return m.artifact_image_compression_summary_static({ maxEdge: settings.max_edge, quality: settings.jpeg_quality })
}

let compressionOpen = $state(false)
let compressionDraft = $state<ImageCompressionDraft>(toCompressionDraft(DEFAULT_IMAGE_COMPRESSION_SETTINGS))
let compressionSaving = $state(false)
let compressionError = $state('')

const compressionValidation = $derived.by(() => {
  const maxEdge = parseInteger(compressionDraft.max_edge)
  const jpegQuality = parseInteger(compressionDraft.jpeg_quality)
  const minSourceKiB = parseInteger(compressionDraft.min_source_kib)
  const triggerMiB = parseInteger(compressionDraft.trigger_total_mib)
  const targetMiB = parseInteger(compressionDraft.target_total_mib)
  const keepRecentTurns = parseInteger(compressionDraft.keep_recent_turns)

  const maxEdgeError =
    maxEdge === null || maxEdge < 512 || maxEdge > 4096 ? m.artifact_image_compression_error_max_edge() : ''
  const jpegQualityError =
    jpegQuality === null || jpegQuality < 50 || jpegQuality > 95
      ? m.artifact_image_compression_error_jpeg_quality()
      : ''
  const minSourceError =
    minSourceKiB === null || minSourceKiB < 0 || minSourceKiB > MAX_MIN_SOURCE_KIB
      ? m.artifact_image_compression_error_min_source()
      : ''

  const validTriggerMiB = triggerMiB !== null && triggerMiB >= 1 && triggerMiB <= 128 ? triggerMiB : null
  const triggerError =
    compressionDraft.budget_watermark && validTriggerMiB === null
      ? m.artifact_image_compression_error_trigger_budget()
      : ''
  const targetError =
    compressionDraft.budget_watermark &&
    (targetMiB === null ||
      targetMiB < 1 ||
      targetMiB > 128 ||
      (validTriggerMiB !== null && targetMiB > validTriggerMiB))
      ? m.artifact_image_compression_error_target_budget()
      : ''
  const keepRecentTurnsError =
    compressionDraft.budget_watermark && (keepRecentTurns === null || keepRecentTurns < 0 || keepRecentTurns > 10)
      ? m.artifact_image_compression_error_keep_recent_turns()
      : ''

  return {
    maxEdge,
    jpegQuality,
    minSourceKiB,
    triggerMiB,
    targetMiB,
    keepRecentTurns,
    maxEdgeError,
    jpegQualityError,
    minSourceError,
    triggerError,
    targetError,
    keepRecentTurnsError,
    valid:
      !maxEdgeError && !jpegQualityError && !minSourceError && !triggerError && !targetError && !keepRecentTurnsError,
  }
})

function compressionDraftSnapshot(): readonly (boolean | string)[] {
  return [
    compressionDraft.tool_results_static,
    compressionDraft.budget_watermark,
    String(compressionDraft.min_source_kib ?? ''),
    String(compressionDraft.max_edge ?? ''),
    String(compressionDraft.jpeg_quality ?? ''),
    String(compressionDraft.trigger_total_mib ?? ''),
    String(compressionDraft.target_total_mib ?? ''),
    String(compressionDraft.keep_recent_turns ?? ''),
  ]
}

function openImageCompressionEditor(): void {
  compressionDraft = toCompressionDraft(settings)
  compressionError = ''
  compressionOpen = true
}

async function saveImageCompression(): Promise<void> {
  if (compressionSaving || !compressionValidation.valid) return
  const { maxEdge, jpegQuality, minSourceKiB, triggerMiB, targetMiB, keepRecentTurns } = compressionValidation
  if (maxEdge === null || jpegQuality === null || minSourceKiB === null) return
  const budgetActive = compressionDraft.budget_watermark

  compressionSaving = true
  compressionError = ''
  try {
    await onsave({
      tool_results_static: compressionDraft.tool_results_static,
      budget_watermark: budgetActive,
      min_source_bytes: minSourceKiB * KIB,
      max_edge: maxEdge,
      jpeg_quality: jpegQuality,
      ...(budgetActive && triggerMiB !== null && targetMiB !== null && keepRecentTurns !== null
        ? {
            trigger_total_bytes: triggerMiB * MIB,
            target_total_bytes: targetMiB * MIB,
            keep_recent_turns: keepRecentTurns,
          }
        : {}),
    })
    compressionOpen = false
    toast.success(m.artifact_saved())
  } catch (cause) {
    compressionError = localizeBackendErrorMessage(cause)
  } finally {
    compressionSaving = false
  }
}
</script>

{#if settings.enabled}
  <SettingRow
    nested
    title={m.artifact_image_compression_policy()}
    description={compressionStrategySummary(settings)}
    value={compressionSpecSummary(settings)}
    onedit={disabled ? undefined : openImageCompressionEditor} />
{/if}

<FormSheet
  bind:open={compressionOpen}
  title={m.artifact_image_compression()}
  draft={compressionDraftSnapshot}
  submitLabel={m.artifact_save()}
  saving={compressionSaving}
  submitDisabled={!compressionValidation.valid}
  error={compressionError}
  onsubmit={saveImageCompression}
  onclose={() => (compressionError = '')}>
  <div class="flex flex-col gap-6">
    <FormSection title={m.artifact_image_compression_rules()}>
      <div class="flex flex-col">
        <SettingRow
          layout="inline"
          title={m.artifact_image_compression_tool_results()}
          labelFor="artifact-image-compression-tool-results"
          hint={m.artifact_image_compression_tool_results_help()}>
          <Switch
            id="artifact-image-compression-tool-results"
            bind:checked={compressionDraft.tool_results_static}
            disabled={compressionSaving} />
        </SettingRow>
        <SettingRow
          layout="inline"
          title={m.artifact_image_compression_budget_watermark()}
          labelFor="artifact-image-compression-budget-watermark"
          hint={m.artifact_image_compression_budget_watermark_help()}>
          <Switch
            id="artifact-image-compression-budget-watermark"
            bind:checked={compressionDraft.budget_watermark}
            disabled={compressionSaving} />
        </SettingRow>
      </div>
      {#if !compressionDraft.tool_results_static && !compressionDraft.budget_watermark}
        <p class="text-xs text-muted-foreground">{m.artifact_image_compression_no_rules_warning()}</p>
      {/if}
    </FormSection>

    <FormSection title={m.artifact_image_compression_output()}>
      <Field.FieldGroup>
        <Field.Field size="number" data-invalid={compressionValidation.maxEdgeError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-max-edge"
            hint={m.artifact_image_compression_max_edge_help()}>
            {m.artifact_image_compression_max_edge()}
          </Field.FieldLabel>
          <InputGroup.Root>
            <InputGroup.Input
              id="artifact-image-compression-max-edge"
              type="number"
              min={512}
              max={4096}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.max_edge}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.maxEdgeError ? true : undefined}
              aria-describedby={compressionValidation.maxEdgeError
                ? 'artifact-image-compression-max-edge-error'
                : undefined} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">{m.artifact_image_compression_unit_px()}</InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
          {#if compressionValidation.maxEdgeError}
            <Field.FieldError id="artifact-image-compression-max-edge-error">
              {compressionValidation.maxEdgeError}
            </Field.FieldError>
          {/if}
        </Field.Field>

        <Field.Field size="number" data-invalid={compressionValidation.jpegQualityError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-jpeg-quality"
            hint={m.artifact_image_compression_jpeg_quality_help()}>
            {m.artifact_image_compression_jpeg_quality()}
          </Field.FieldLabel>
          <Input
            id="artifact-image-compression-jpeg-quality"
            type="number"
            min={50}
            max={95}
            step={1}
            inputmode="numeric"
            class="font-technical"
            bind:value={compressionDraft.jpeg_quality}
            disabled={compressionSaving}
            aria-invalid={compressionValidation.jpegQualityError ? true : undefined}
            aria-describedby={compressionValidation.jpegQualityError
              ? 'artifact-image-compression-jpeg-quality-error'
              : undefined} />
          {#if compressionValidation.jpegQualityError}
            <Field.FieldError id="artifact-image-compression-jpeg-quality-error">
              {compressionValidation.jpegQualityError}
            </Field.FieldError>
          {/if}
        </Field.Field>

        <Field.Field size="number" data-invalid={compressionValidation.minSourceError ? true : undefined}>
          <Field.FieldLabel
            for="artifact-image-compression-min-source"
            hint={m.artifact_image_compression_min_source_help()}>
            {m.artifact_image_compression_min_source()}
          </Field.FieldLabel>
          <InputGroup.Root>
            <InputGroup.Input
              id="artifact-image-compression-min-source"
              type="number"
              min={0}
              max={MAX_MIN_SOURCE_KIB}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.min_source_kib}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.minSourceError ? true : undefined}
              aria-describedby={compressionValidation.minSourceError
                ? 'artifact-image-compression-min-source-error'
                : undefined} />
            <InputGroup.Addon align="inline-end">
              <InputGroup.Text class="font-technical text-xs">
                {m.artifact_image_compression_unit_kib()}
              </InputGroup.Text>
            </InputGroup.Addon>
          </InputGroup.Root>
          {#if compressionValidation.minSourceError}
            <Field.FieldError id="artifact-image-compression-min-source-error">
              {compressionValidation.minSourceError}
            </Field.FieldError>
          {/if}
        </Field.Field>
      </Field.FieldGroup>
    </FormSection>

    {#if compressionDraft.budget_watermark}
      <FormSection title={m.artifact_image_compression_budget_section()}>
        <Field.FieldGroup>
          <Field.Field size="number" data-invalid={compressionValidation.triggerError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-trigger-budget"
              hint={m.artifact_image_compression_trigger_budget_help()}>
              {m.artifact_image_compression_trigger_budget()}
            </Field.FieldLabel>
            <InputGroup.Root>
              <InputGroup.Input
                id="artifact-image-compression-trigger-budget"
                type="number"
                min={1}
                max={128}
                step={1}
                inputmode="numeric"
                class="font-technical"
                bind:value={compressionDraft.trigger_total_mib}
                disabled={compressionSaving}
                aria-invalid={compressionValidation.triggerError ? true : undefined}
                aria-describedby={compressionValidation.triggerError
                  ? 'artifact-image-compression-trigger-budget-error'
                  : undefined} />
              <InputGroup.Addon align="inline-end">
                <InputGroup.Text class="font-technical text-xs">
                  {m.artifact_image_compression_unit_mib()}
                </InputGroup.Text>
              </InputGroup.Addon>
            </InputGroup.Root>
            {#if compressionValidation.triggerError}
              <Field.FieldError id="artifact-image-compression-trigger-budget-error">
                {compressionValidation.triggerError}
              </Field.FieldError>
            {/if}
          </Field.Field>

          <Field.Field size="number" data-invalid={compressionValidation.targetError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-target-budget"
              hint={m.artifact_image_compression_target_budget_help()}>
              {m.artifact_image_compression_target_budget()}
            </Field.FieldLabel>
            <InputGroup.Root>
              <InputGroup.Input
                id="artifact-image-compression-target-budget"
                type="number"
                min={1}
                max={128}
                step={1}
                inputmode="numeric"
                class="font-technical"
                bind:value={compressionDraft.target_total_mib}
                disabled={compressionSaving}
                aria-invalid={compressionValidation.targetError ? true : undefined}
                aria-describedby={compressionValidation.targetError
                  ? 'artifact-image-compression-target-budget-error'
                  : undefined} />
              <InputGroup.Addon align="inline-end">
                <InputGroup.Text class="font-technical text-xs">
                  {m.artifact_image_compression_unit_mib()}
                </InputGroup.Text>
              </InputGroup.Addon>
            </InputGroup.Root>
            {#if compressionValidation.targetError}
              <Field.FieldError id="artifact-image-compression-target-budget-error">
                {compressionValidation.targetError}
              </Field.FieldError>
            {/if}
          </Field.Field>

          <Field.Field size="number" data-invalid={compressionValidation.keepRecentTurnsError ? true : undefined}>
            <Field.FieldLabel
              for="artifact-image-compression-keep-recent-turns"
              hint={m.artifact_image_compression_keep_recent_turns_help()}>
              {m.artifact_image_compression_keep_recent_turns()}
            </Field.FieldLabel>
            <Input
              id="artifact-image-compression-keep-recent-turns"
              type="number"
              min={0}
              max={10}
              step={1}
              inputmode="numeric"
              class="font-technical"
              bind:value={compressionDraft.keep_recent_turns}
              disabled={compressionSaving}
              aria-invalid={compressionValidation.keepRecentTurnsError ? true : undefined}
              aria-describedby={compressionValidation.keepRecentTurnsError
                ? 'artifact-image-compression-keep-recent-turns-error'
                : undefined} />
            {#if compressionValidation.keepRecentTurnsError}
              <Field.FieldError id="artifact-image-compression-keep-recent-turns-error">
                {compressionValidation.keepRecentTurnsError}
              </Field.FieldError>
            {/if}
          </Field.Field>
        </Field.FieldGroup>
      </FormSection>
    {/if}
  </div>
</FormSheet>
