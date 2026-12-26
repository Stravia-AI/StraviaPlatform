<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import CheckIcon from '@lucide/svelte/icons/check'
import type { Provider, ThinkingLevel, WorkerSummaryView } from '#lib/types.js'
import * as Field from '#lib/components/ui/field/index.js'
import * as Select from '#lib/components/ui/select/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import { routeSupportedThinkingLevels, THINKING_LEVELS, type RouteTargetForm } from '../route-targets-form.js'
import { thinkingLevelBlockers, UNSPECIFIED_THINKING_LEVEL } from './target-display.js'

interface Props {
  defaultThinkingLevel: string
  targets: RouteTargetForm[]
  providerById: ReadonlyMap<string, Provider>
  workers: readonly WorkerSummaryView[]
}

let { defaultThinkingLevel = $bindable(), targets, providerById, workers }: Props = $props()

const supportedThinkingLevels = $derived(routeSupportedThinkingLevels(targets))
const defaultThinkingLevelUnsupported = $derived(
  defaultThinkingLevel !== UNSPECIFIED_THINKING_LEVEL &&
    !supportedThinkingLevels.includes(defaultThinkingLevel as ThinkingLevel),
)

function defaultThinkingLevelLabel(): string {
  return defaultThinkingLevel === UNSPECIFIED_THINKING_LEVEL
    ? m.model_editor_thinking_level_provider_default()
    : defaultThinkingLevel
}
</script>

<section class="route-section border-t pt-5" aria-labelledby="route-thinking-title">
  <div class="route-section-header">
    <h2 id="route-thinking-title" class="route-section-title">{m.model_editor_thinking_section()}</h2>
  </div>
  <Field.Group class="@2xl/route-page:grid @2xl/route-page:grid-cols-[minmax(0,1fr)_18rem]">
    <Field.Field>
      <div class="flex w-fit min-w-0 items-center gap-2">
        <Field.Title>{m.model_editor_thinking_levels()}</Field.Title>
        <Field.Help hint={m.model_editor_thinking_levels_help()} />
      </div>
      <div role="group" aria-label={m.model_editor_thinking_levels()} class="flex flex-wrap gap-1.5">
        {#each THINKING_LEVELS as level (level)}
          {@const blockers = thinkingLevelBlockers(targets, level, providerById, workers)}
          {#if !supportedThinkingLevels.includes(level)}
            <Tooltip.Root>
              <Tooltip.Trigger
                type="button"
                data-slot="route-thinking-level"
                data-level={level}
                data-supported="false"
                class="inline-flex cursor-help items-center rounded-md border border-dashed px-2 py-0.5 font-technical text-xs text-muted-foreground outline-none transition-colors hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50">
                {level}
              </Tooltip.Trigger>
              <Tooltip.Content side="top" sideOffset={8} class="max-w-96 flex-col items-start gap-1.5">
                <p class="font-medium">{m.model_editor_thinking_blocked_by()}</p>
                <ul class="flex w-full list-disc flex-col gap-0.5 pl-4 text-left">
                  {#each blockers as blocker (blocker)}
                    <li>{blocker}</li>
                  {/each}
                </ul>
              </Tooltip.Content>
            </Tooltip.Root>
          {:else}
            <span
              data-slot="route-thinking-level"
              data-level={level}
              data-supported="true"
              class="inline-flex items-center gap-1 rounded-md border border-border bg-muted/50 px-2 py-0.5 font-technical text-xs text-foreground">
              <CheckIcon class="size-3 text-success" aria-hidden="true" />{level}
            </span>
          {/if}
        {/each}
      </div>
    </Field.Field>
    <Field.Field size="setting">
      <Field.Label for="route-default-thinking-level" hint={m.model_editor_default_thinking_level_help()}>
        {m.model_editor_default_thinking_level()}
      </Field.Label>
      <Select.Root type="single" bind:value={defaultThinkingLevel}>
        <Select.Trigger
          id="route-default-thinking-level"
          class="w-full"
          aria-label={m.model_editor_default_thinking_level()}>
          {defaultThinkingLevelLabel()}
        </Select.Trigger>
        <Select.Content>
          <Select.Group>
            <Select.Item value={UNSPECIFIED_THINKING_LEVEL}>
              {m.model_editor_thinking_level_provider_default()}
            </Select.Item>
            {#each supportedThinkingLevels as level (level)}
              <Select.Item value={level}>{level}</Select.Item>
            {/each}
            {#if defaultThinkingLevelUnsupported}
              <Select.Item value={defaultThinkingLevel}>{defaultThinkingLevel}</Select.Item>
            {/if}
          </Select.Group>
        </Select.Content>
      </Select.Root>
    </Field.Field>
  </Field.Group>
  {#if defaultThinkingLevelUnsupported}
    <p data-slot="default-thinking-level-warning" class="mt-2 text-sm text-destructive">
      {m.model_editor_default_thinking_level_unavailable({ level: defaultThinkingLevel })}
    </p>
  {/if}
</section>
