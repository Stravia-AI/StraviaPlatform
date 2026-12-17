<script lang="ts">
import * as m from '#lib/paraglide/messages.js'
import ExternalLinkIcon from '@lucide/svelte/icons/external-link'
import ShieldAlertIcon from '@lucide/svelte/icons/shield-alert'

import { parseSafeMarkdown, type SafeInlineToken } from '#lib/safe-markdown.js'
import { Badge } from '#lib/components/ui/badge/index.js'

interface Props {
  markdown: string
  /** Optional server-reported count of external images stripped before transfer. */
  blockedExternalImages?: number
  class?: string
}

let { markdown, blockedExternalImages = 0, class: className }: Props = $props()

const parsed = $derived(parseSafeMarkdown(markdown))
const totalBlockedImages = $derived(Math.max(0, blockedExternalImages) + parsed.blockedExternalImages)
</script>

{#snippet renderTokens(tokens: SafeInlineToken[])}
  {#each tokens as token, idx (idx)}
    {#if token.type === 'text'}
      {token.text}
    {:else if token.type === 'code'}
      <code class="rounded-sm bg-muted px-1 py-0.5 font-technical text-[11.5px] text-foreground">
        {token.code}
      </code>
    {:else if token.type === 'strong'}
      <strong class="font-semibold text-foreground">{@render renderTokens(token.children)}</strong>
    {:else if token.type === 'em'}
      <em class="italic">{@render renderTokens(token.children)}</em>
    {:else if token.type === 'link'}
      <!-- Strictly https:// or http:// links verified by parseSafeMarkdown -->
      <a
        href={token.href}
        target="_blank"
        rel="external noopener noreferrer"
        referrerpolicy="no-referrer"
        class="inline-flex items-baseline gap-0.5 text-primary underline decoration-primary/40 underline-offset-2 hover:decoration-primary">
        <span>{@render renderTokens(token.children)}</span>
        <ExternalLinkIcon class="inline size-3 shrink-0 self-center opacity-70" aria-hidden="true" />
      </a>
    {/if}
  {/each}
{/snippet}

<div
  class={['safe-markdown flex min-w-0 flex-col gap-3 text-[13px] leading-relaxed text-foreground', className]}
  data-slot="safe-markdown">
  {#if totalBlockedImages > 0}
    <div class="flex items-center gap-2">
      <Badge size="compact" variant="secondary" class="gap-1.5 font-normal text-muted-foreground">
        <ShieldAlertIcon class="size-3 shrink-0" aria-hidden="true" />
        {m.workers_card_blocked_images({ count: totalBlockedImages })}
      </Badge>
    </div>
  {/if}

  {#if parsed.blocks.length === 0}
    <p class="text-xs text-muted-foreground">{m.workers_card_readme_empty()}</p>
  {:else}
    {#each parsed.blocks as block, bIdx (bIdx)}
      {#if block.type === 'heading'}
        {#if block.level === 1}
          <h3 class="font-structural mt-2 text-base font-semibold tracking-tight text-foreground first:mt-0">
            {@render renderTokens(block.tokens)}
          </h3>
        {:else if block.level === 2}
          <h4 class="font-structural mt-2 text-sm font-semibold text-foreground first:mt-0">
            {@render renderTokens(block.tokens)}
          </h4>
        {:else if block.level === 3}
          <h5 class="mt-1.5 text-[13px] font-semibold text-foreground first:mt-0">
            {@render renderTokens(block.tokens)}
          </h5>
        {:else}
          <h6 class="mt-1 text-xs font-semibold text-muted-foreground first:mt-0">
            {@render renderTokens(block.tokens)}
          </h6>
        {/if}
      {:else if block.type === 'paragraph'}
        <p class="text-pretty wrap-anywhere text-foreground/95">
          {@render renderTokens(block.tokens)}
        </p>
      {:else if block.type === 'list'}
        {#if block.ordered}
          <ol class="list-decimal space-y-1 pl-5 text-foreground/95">
            {#each block.items as item, iIdx (iIdx)}
              <li class="wrap-anywhere">{@render renderTokens(item)}</li>
            {/each}
          </ol>
        {:else}
          <ul class="list-disc space-y-1 pl-5 text-foreground/95">
            {#each block.items as item, iIdx (iIdx)}
              <li class="wrap-anywhere">{@render renderTokens(item)}</li>
            {/each}
          </ul>
        {/if}
      {:else if block.type === 'blockquote'}
        <blockquote class="space-y-2 border-l-2 border-border pl-3 text-muted-foreground">
          {#each block.paragraphs as para, pIdx (pIdx)}
            <p class="wrap-anywhere">{@render renderTokens(para)}</p>
          {/each}
        </blockquote>
      {:else if block.type === 'code'}
        <div class="overflow-x-auto rounded-lg border border-border bg-muted/45">
          {#if block.language}
            <div class="border-b border-border/70 px-3 py-1 font-technical text-[11px] text-muted-foreground">
              {block.language}
            </div>
          {/if}
          <pre class="overflow-x-auto p-3 font-technical text-xs leading-5 text-foreground"><code
              >{block.code}</code></pre>
        </div>
      {:else if block.type === 'hr'}
        <hr class="my-1 border-border" />
      {/if}
    {/each}
  {/if}
</div>
