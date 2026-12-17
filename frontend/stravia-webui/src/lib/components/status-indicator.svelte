<script lang="ts" module>
type Tone = 'healthy' | 'warning' | 'error' | 'neutral'

interface Props {
  label: string
  tone?: Tone
  compact?: boolean
  /** Keep the accessible label when only the mark fits. */
  markOnly?: boolean
  align?: 'center' | 'start'
  title?: string
  class?: string
}

const tones = {
  neutral: 'text-muted-foreground',
  healthy: 'text-success',
  warning: 'text-warning',
  error: 'text-destructive',
} satisfies Record<Tone, string>

const marks = {
  neutral: 'size-2 rounded-full border border-current',
  healthy: 'size-2 rounded-full bg-success',
  warning: 'h-[0.2rem] w-[0.65rem] rounded-[1px] bg-warning',
  error: 'size-2 rotate-45 rounded-[1px] bg-destructive',
} satisfies Record<Tone, string>
</script>

<script lang="ts">
import { cn } from '#lib/utils.js'

let {
  label,
  tone = 'neutral',
  compact = false,
  markOnly = false,
  align = 'center',
  title,
  class: className,
}: Props = $props()
</script>

<span
  data-slot="status-indicator"
  data-tone={tone}
  role="status"
  {title}
  class={cn(
    'inline-flex min-w-0 max-w-full gap-1.5 text-xs font-medium text-pretty wrap-anywhere whitespace-normal',
    compact ? 'min-h-5' : 'min-h-6',
    align === 'start' ? 'items-start' : 'items-center',
    tones[tone],
    className,
  )}>
  <span class={cn('inline-grid shrink-0 place-items-center', align === 'start' && 'h-4')} aria-hidden="true">
    <span class={marks[tone]}></span>
  </span>
  <span class={markOnly ? 'sr-only' : undefined}>{label}</span>
</span>
