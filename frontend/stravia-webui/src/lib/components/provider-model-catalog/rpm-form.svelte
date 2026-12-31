<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import { untrack } from 'svelte'
import { toast } from 'svelte-sonner'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { createRpmWriter, indexRpmLimits, setRpmLimit, type createRpmQuery } from '#lib/rpm.js'
import { parseRpmLimit } from '#lib/rpm-limit.js'
import RpmLimitField from '#lib/components/rpm-limit-field.svelte'
import { cn } from '#lib/utils.js'
import { Button } from '#lib/components/ui/button/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'

let {
  providerId,
  emptyLimit,
  modelId,
  query,
  onSubmitDetail,
  onSavingChange,
  onSaved,
  onCancel,
  onDirtyChange,
}: {
  providerId: string
  emptyLimit: string
  modelId: string
  // 嵌入模型详情时由页面底部的「保存模型」统一提交，不再渲染自己的按钮、内边距和分隔线。
  query: ReturnType<typeof createRpmQuery>
  onSubmitDetail?: () => void
  onSavingChange?: (saving: boolean) => void
  onSaved?: () => void
  onCancel?: () => void
  onDirtyChange?: (dirty: boolean) => void
} = $props()

const write = createRpmWriter()
let original: typeof query.data
const embedded = $derived(Boolean(onSubmitDetail))
let form: HTMLFormElement
let draft = $state<{
  providerId: string
  modelId: string
  limit: string | null
  baseline: string
  initialized: boolean
}>({ providerId: '', modelId: '', limit: '', baseline: '', initialized: false })
let saving = $state(false)
let error = $state('')
const ready = $derived(draft.initialized && draft.providerId === providerId && draft.modelId === modelId)

$effect(() => {
  const provider = providerId
  const model = modelId
  const data = query.data
  untrack(() => {
    if (draft.providerId !== provider || draft.modelId !== model) {
      draft = { providerId: provider, modelId: model, limit: '', baseline: '', initialized: false }
      error = ''
      onDirtyChange?.(false)
    }
    // 缓存刷新只同步未编辑表单，不能覆盖用户正在输入的草稿。
    if (data && draft.limit === draft.baseline) {
      const limit = indexRpmLimits(data.destinations, { provider_id: provider }).get(model)
      original = data
      draft.limit = String(limit ?? '')
      draft.baseline = draft.limit
      draft.initialized = true
    }
  })
})

/** Save only this destination, retaining the editable value and field error on failure. */
export async function save(): Promise<void> {
  if (saving || !ready || !original || query.error || !form.reportValidity()) return
  const provider = providerId
  const model = modelId
  const submitted = draft
  const rpmLimit = parseRpmLimit(submitted.limit)
  if (rpmLimit === undefined) return
  saving = true
  onSavingChange?.(true)
  error = ''
  try {
    const destinations = setRpmLimit(original.destinations, { provider_id: provider, model }, rpmLimit)
    const saved = await write({ ...original, destinations })
    if (draft === submitted) {
      original = saved
      draft.baseline = draft.limit ?? ''
      onDirtyChange?.(false)
    }
    toast.success(m.rpm_saved())
    if (providerId === provider && modelId === model) onSaved?.()
  } catch (cause) {
    if (providerId === provider && modelId === model) error = localizeBackendErrorMessage(cause)
  } finally {
    saving = false
    onSavingChange?.(false)
  }
}
</script>

<form
  bind:this={form}
  class={cn('flex flex-col', embedded && 'gap-3')}
  onsubmit={(event) => {
    event.preventDefault()
    if (onSubmitDetail) onSubmitDetail()
    else void save()
  }}>
  <fieldset disabled={saving || !ready} class={cn('flex min-w-0 flex-col gap-4', !embedded && 'p-4')}>
    <Field.Group>
      <RpmLimitField
        model
        disabled={saving || !ready}
        help={m.rpm_limit_help()}
        placeholder={query.error ? m.common_unavailable() : ready ? emptyLimit : ''}
        value={ready ? draft.limit : ''}
        {error}
        onChange={(value: string | null) => {
          draft.limit = value
          error = ''
          onDirtyChange?.(draft.limit !== draft.baseline)
        }} />
    </Field.Group>
  </fieldset>
  {#if query.error}
    <div class={cn('flex flex-col items-start gap-2', !embedded && 'px-4 pb-4')}>
      <p role="alert" class="text-sm text-destructive">{localizeBackendErrorMessage(query.error)}</p>
      <Button type="button" variant="outline" disabled={query.isFetching} onclick={() => void query.refetch()}>
        {#if query.isFetching}<Spinner data-icon="inline-start" />{/if}{m.common_retry()}
      </Button>
    </div>
  {:else if !ready}
    <p role="status" class={cn('flex items-center gap-2 text-sm text-muted-foreground', !embedded && 'px-4 pb-4')}>
      <Spinner />{m.common_settings_loading()}
    </p>
  {/if}
  {#if !embedded}
    <div class="flex justify-end gap-2 border-t border-border/60 px-4 py-3">
      {#if onCancel}<Button type="button" variant="outline" disabled={saving} onclick={onCancel}>
          {m.common_cancel()}
        </Button>{/if}
      <Button type="submit" disabled={saving || !ready || !!query.error} aria-busy={saving}>
        {#if saving}<Spinner data-icon="inline-start" />{/if}{m.rpm_save_limit()}
      </Button>
    </div>
  {/if}
</form>
