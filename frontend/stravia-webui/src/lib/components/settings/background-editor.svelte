<script lang="ts">
import ImagePlusIcon from '@lucide/svelte/icons/image-plus'
import { onDestroy } from 'svelte'

import { CUSTOM_BACKGROUND_FORMATS, validateCustomBackgroundFile } from '#lib/appearance.js'
import { personalSettings } from '#lib/personal-settings.svelte.js'
import { encodeCustomBackground, type CustomBackground } from '#lib/custom-background-store.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { SegmentedControl } from '#lib/components/ui/segmented-control/index.js'
import { Slider } from '#lib/components/ui/slider/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as m from '#lib/paraglide/messages.js'

let { item, onclose }: { item: CustomBackground & { url: string }; onclose: () => void } = $props()

const initialName = $derived(item.name || m.settings_background_custom())
let name = $derived(initialName)
let position = $derived(item.position)
let highlight = $derived(item.highlight)
let replacement = $state.raw<{ blob: Blob; url: string } | null>(null)
let fileInput: HTMLInputElement
let busy = $state(false)
let error = $state('')
let destroyed = false
const guard = new DraftGuard({
  busy: () => busy,
  dirty: () =>
    replacement !== null || name !== initialName || position !== item.position || highlight !== item.highlight,
})
const positions = $derived([
  { value: '-100', label: m.settings_background_left() },
  { value: '0', label: m.settings_background_center() },
  { value: '100', label: m.settings_background_right() },
])

onDestroy(() => {
  destroyed = true
  if (replacement) URL.revokeObjectURL(replacement.url)
})

async function replaceImage(): Promise<void> {
  const file = fileInput.files?.[0]
  fileInput.value = ''
  if (!file || busy) return
  if (validateCustomBackgroundFile(file)) {
    error = m.settings_background_file_requirements()
    return
  }
  busy = true
  error = ''
  try {
    const blob = await encodeCustomBackground(file)
    if (destroyed) return
    const url = URL.createObjectURL(blob)
    if (replacement) URL.revokeObjectURL(replacement.url)
    replacement = { blob, url }
  } catch {
    error = m.settings_background_file_invalid()
  } finally {
    busy = false
  }
}

async function save(): Promise<void> {
  if (busy || !name.trim()) return
  busy = true
  error = ''
  try {
    await personalSettings.updateCustomBackground({
      ...item,
      // 旧图未命名时保留空值，避免保存构图时把本地化的默认名称写死。
      name: name === initialName ? item.name : name.trim(),
      blob: replacement?.blob ?? item.blob,
      position,
      highlight,
    })
    onclose()
  } catch {
    error = m.settings_background_storage_failed()
  } finally {
    busy = false
  }
}
</script>

<Dialog.Root
  bind:open={
    () => true,
    guard.openChange((open) => {
      if (!open) onclose()
    })
  }>
  <Dialog.Content
    class="sm:max-w-[34rem]"
    showCloseButton={!busy}
    onOpenAutoFocus={(event: Event) => {
      event.preventDefault()
      document.getElementById('background-name')?.focus()
    }}
    onEscapeKeydown={(event: KeyboardEvent) => busy && event.preventDefault()}
    onInteractOutside={(event: Event) => busy && event.preventDefault()}>
    <Dialog.Header class="gap-1">
      <Dialog.Title>{m.settings_background_edit()}</Dialog.Title>
      <Dialog.Description>{m.settings_background_edit_hint()}</Dialog.Description>
    </Dialog.Header>
    <div class="relative [container-type:inline-size]">
      <div
        aria-hidden="true"
        class="custom-background-preview grid aspect-[2.3] min-h-32 w-full place-items-center overflow-hidden rounded-xl bg-background ring-1 ring-border"
        style:--custom-scene={`url("${replacement?.url ?? item.url}")`}
        style:--custom-position={position / 100}
        style:--custom-highlight="{highlight}%">
        <div
          class="flex w-[72%] flex-col gap-[2cqi] rounded-lg border border-card/80 bg-card/60 p-[3cqi] shadow-sm backdrop-blur-sm">
          <div class="flex items-center gap-[1.5cqi]">
            <span class="size-[3cqi] rounded-[1cqi] bg-primary/80"></span>
            <span class="h-[1.5cqi] w-1/3 rounded-full bg-foreground/45"></span>
            <span class="ml-auto h-[2.5cqi] w-1/6 rounded-full bg-primary/20"></span>
          </div>
          <div class="flex flex-col gap-[2cqi] border-t pt-[2cqi]">
            <span class="h-[1.2cqi] w-4/5 rounded-full bg-foreground/20"></span>
            <span class="h-[1.2cqi] w-3/5 rounded-full bg-foreground/20"></span>
            <span class="h-[1.2cqi] w-2/3 rounded-full bg-foreground/20"></span>
          </div>
        </div>
      </div>
      <input
        bind:this={fileInput}
        type="file"
        accept={CUSTOM_BACKGROUND_FORMATS.join(',')}
        hidden
        aria-label={m.settings_background_replace()}
        onchange={replaceImage} />
      <Button
        type="button"
        variant="secondary"
        size="sm"
        class="absolute right-2 bottom-2"
        disabled={busy}
        onclick={() => fileInput.click()}>
        <ImagePlusIcon data-icon="inline-start" />
        {m.settings_background_replace()}
      </Button>
    </div>
    <form
      id="background-settings"
      onsubmit={(event) => {
        event.preventDefault()
        void save()
      }}>
      <Field.Group class="gap-4">
        <Field.Field data-invalid={!name.trim() || undefined}>
          <Field.Label for="background-name">{m.settings_background_name()}</Field.Label>
          <Input
            id="background-name"
            maxlength={255}
            bind:value={name}
            disabled={busy}
            dir="auto"
            autocomplete="off"
            aria-invalid={!name.trim()}
            aria-describedby={!name.trim() ? 'background-name-error' : undefined} />
          {#if !name.trim()}<Field.Error id="background-name-error">
              {m.settings_background_name_required()}
            </Field.Error>{/if}
        </Field.Field>
        <Field.Field>
          <div class="flex flex-wrap items-center justify-between gap-2">
            <Field.Title>{m.settings_background_position()}</Field.Title>
            <SegmentedControl
              options={positions}
              value={String(position)}
              ariaLabel={m.settings_background_position()}
              disabled={busy}
              onValueChange={(value) => (position = Number(value))} />
          </div>
          <div class="flex items-center gap-3">
            <Slider
              aria-label={m.settings_background_position()}
              min={-100}
              max={100}
              step={5}
              bind:value={position}
              disabled={busy}
              class="h-5" />
            <span class="min-w-12 text-right text-xs text-muted-foreground tabular-nums">
              {position > 0 ? '+' : ''}{position}%
            </span>
          </div>
        </Field.Field>
        <Field.Field data-disabled={position === 0 || undefined}>
          <Field.Title>{m.settings_background_highlight()}</Field.Title>
          <div class="flex items-center gap-3">
            <Slider
              aria-label={m.settings_background_highlight()}
              aria-valuetext="{highlight}%"
              step={5}
              bind:value={highlight}
              disabled={busy || position === 0}
              class="h-5" />
            <span class="min-w-12 text-right text-xs text-muted-foreground tabular-nums">{highlight}%</span>
          </div>
        </Field.Field>
      </Field.Group>
    </form>
    {#if error}<Field.Error role="alert">{error}</Field.Error>{/if}
    <Dialog.Footer class="flex-row justify-end">
      <Button type="button" variant="outline" disabled={busy} onclick={() => guard.request(onclose)}>
        {m.common_cancel()}
      </Button>
      <Button type="submit" form="background-settings" disabled={busy || !name.trim()}>
        {#if busy}<Spinner data-icon="inline-start" />{/if}
        {m.common_save()}
      </Button>
    </Dialog.Footer>
  </Dialog.Content>
</Dialog.Root>
<DraftDiscardDialog {guard} />
