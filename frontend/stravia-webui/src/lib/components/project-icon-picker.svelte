<script lang="ts" module>
import * as m from '#lib/paraglide/messages.js'
import type { BuiltinProjectIcon, ProjectIcon } from '#lib/types.js'

const labels = {
  orbit: m.projects_icon_orbit,
  folder: m.projects_icon_folder,
  box: m.projects_icon_box,
  code: m.projects_icon_code,
  rocket: m.projects_icon_rocket,
  globe: m.projects_icon_globe,
  layers: m.projects_icon_layers,
  'flask-conical': m.projects_icon_flask_conical,
} satisfies Record<BuiltinProjectIcon, () => string>
const options = Object.keys(labels) as BuiltinProjectIcon[]
const formats = ['image/png', 'image/jpeg', 'image/webp']
const edge = 64

async function thumbnail(file: File): Promise<ProjectIcon> {
  const image = await createImageBitmap(file)
  try {
    const canvas = document.createElement('canvas')
    canvas.width = canvas.height = edge
    const context = canvas.getContext('2d')
    if (!context) throw new Error('Canvas unavailable')
    const scale = edge / Math.max(image.width, image.height)
    const width = image.width * scale
    const height = image.height * scale
    context.imageSmoothingQuality = 'high'
    context.drawImage(image, (edge - width) / 2, (edge - height) / 2, width, height)
    const url = canvas.toDataURL('image/png')
    if (!url.startsWith('data:image/png;base64,')) throw new Error('PNG encoding failed')
    return url as ProjectIcon
  } finally {
    image.close()
  }
}
</script>

<script lang="ts">
import UploadIcon from '@lucide/svelte/icons/upload'
import { Button } from '#lib/components/ui/button/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import ProjectGlyph from './project-icon.svelte'
import * as Field from './ui/field/index.js'

let {
  value = $bindable(),
  reading = $bindable(false),
  disabled = false,
}: { value: ProjectIcon; reading?: boolean; disabled?: boolean } = $props()
const id = $props.id()
let fileInput: HTMLInputElement
let error = $state('')
const uploaded = $derived(value.startsWith('data:image/png;base64,'))

async function selectFile() {
  const file = fileInput.files?.[0]
  fileInput.value = ''
  if (!file || reading || disabled) return
  error = ''
  if (!formats.includes(file.type) || file.size > 5 * 1024 * 1024) {
    error = m.projects_icon_file_requirements()
    return
  }
  reading = true
  try {
    value = await thumbnail(file)
  } catch {
    error = m.projects_icon_file_invalid()
  } finally {
    reading = false
  }
}
</script>

<Field.Set disabled={disabled || reading} class="min-w-0 gap-2">
  <Field.Legend {id} variant="label">{m.projects_icon()}</Field.Legend>
  <div class="flex flex-wrap items-center gap-2">
    <div
      role="radiogroup"
      aria-labelledby={id}
      aria-disabled={disabled || reading}
      class="grid w-full max-w-71 grid-cols-8 gap-1">
      {#each options as icon (icon)}
        {@const label = labels[icon]()}
        <label title={label} class="relative">
          <input
            type="radio"
            name={id}
            value={icon}
            bind:group={value}
            onchange={() => (error = '')}
            aria-label={label}
            class="peer absolute inset-0 size-full cursor-pointer opacity-0 disabled:cursor-not-allowed" />
          <span
            class="grid h-8 place-items-center rounded-md border border-input text-muted-foreground transition-colors peer-[:enabled:not(:checked):hover]:bg-accent peer-[:enabled:not(:checked):hover]:text-accent-foreground peer-checked:border-primary peer-checked:bg-primary peer-checked:text-primary-foreground peer-focus-visible:ring-2 peer-focus-visible:ring-ring peer-focus-visible:ring-offset-2 peer-disabled:opacity-50">
            <ProjectGlyph {icon} class="size-4" />
          </span>
        </label>
      {/each}
    </div>
    <input
      bind:this={fileInput}
      type="file"
      accept={formats.join(',')}
      hidden
      aria-label={m.projects_icon_upload()}
      onchange={selectFile} />
    <Button
      type="button"
      variant="outline"
      class="px-2"
      onclick={() => fileInput.click()}
      disabled={disabled || reading}>
      {#if reading}<Spinner />{:else if uploaded}<ProjectGlyph
          icon={value}
          class="size-5 rounded-sm" />{:else}<UploadIcon data-icon="inline-start" />{/if}
      {uploaded ? m.projects_icon_replace() : m.projects_icon_upload()}
    </Button>
  </div>
  {#if error}<Field.FieldError role="alert">{error}</Field.FieldError>{/if}
</Field.Set>
