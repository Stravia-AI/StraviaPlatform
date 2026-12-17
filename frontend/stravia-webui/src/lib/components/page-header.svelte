<script lang="ts">
import type { Snippet } from 'svelte'

interface Props {
  title: string
  /** Only for essential risk or data-flow notes the title cannot carry; omitted by default. */
  description?: string
  actions?: Snippet
  /** 资源标识与次行技术信息；状态仍与标题同行。 */
  mark?: Snippet
  details?: Snippet
  /** Resource or live status shown on the title row, after the title. */
  meta?: Snippet
}

let { title, description, actions, mark, meta, details }: Props = $props()
</script>

<header class="route-page-header">
  <div class="min-w-0" class:route-identity={mark !== undefined}>
    {#if mark}<div class="route-identity-mark">{@render mark()}</div>{/if}
    <div class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
      <h1 class="min-w-0 font-structural font-semibold tracking-[-0.025em] text-balance [overflow-wrap:anywhere]">
        {title}
      </h1>
      {#if meta}{@render meta()}{/if}
    </div>
    {#if details}<div class="route-identity-details">{@render details()}</div>{/if}
    {#if description}
      <p class="mt-2 max-w-3xl text-sm leading-[1.5] text-pretty text-muted-foreground">{description}</p>
    {/if}
  </div>
  {#if actions}
    <div class="flex min-w-0 max-w-full flex-wrap items-center gap-2">{@render actions()}</div>
  {/if}
</header>

<style>
@layer components {
  .route-page-header {
    display: flex;
    align-items: flex-end;
    justify-content: space-between;
    gap: 1.5rem;
  }

  /* 区段之间 32px；页头到首个内容 24px，由页头收回 8px。 */
  :global(.route-page) > .route-page-header {
    margin-block-end: -0.5rem;
  }

  :global(.route-page:is([data-resource], [data-variant='canvas'])) .route-page-header {
    flex-wrap: wrap;
    padding-top: 0.5rem;
  }

  :global(.route-page.route-tabbed) > .route-page-header {
    width: 100%;
    max-width: var(--page-heading-max-width);
    margin-inline: auto;
    margin-block-end: -0.875rem;
    padding-top: 0.5rem;
    align-items: center;
  }

  .route-identity {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    align-items: center;
    column-gap: 0.875rem;
  }

  .route-identity-mark {
    grid-row: span 2;
    display: grid;
    place-items: center;
    width: 2.875rem;
    height: 2.875rem;
  }

  .route-identity-details {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0 0.75rem;
    overflow-wrap: anywhere;
  }

  h1 {
    font-size: 1.25rem;
    line-height: 1.2;
  }

  @container route-page (width >= 36rem) {
    h1 {
      font-size: 1.5rem;
      line-height: 1.15;
    }
  }

  @container route-page (width >= 48rem) {
    :global(.route-page:is([data-resource], [data-variant='canvas'])) .route-page-header h1 {
      font-size: 1.375rem;
    }
  }

  :global(.route-page[data-resource]) .route-page-header > * {
    max-width: 100%;
  }

  @container route-page (width < 36rem) {
    .route-page-header {
      align-items: flex-start;
      flex-direction: column;
      gap: 0.75rem;
    }

    .route-page-header > :last-child:not(:first-child) {
      width: 100%;
      min-width: 0;
      max-width: 100%;
    }

    :global(.route-page[data-resource]) .route-page-header {
      padding-top: 0.25rem;
    }

    :global(.route-page.route-tabbed) > .route-page-header {
      align-items: flex-start;
      padding-top: 0;
    }

    :global(.provider-detail) > .route-page-header {
      flex-direction: row;
      gap: 0.25rem;
    }

    :global(.provider-detail) > .route-page-header > :last-child:not(:first-child) {
      width: auto;
      flex: none;
    }

    .route-identity h1 {
      font-size: 1.125rem;
    }

    .route-identity {
      column-gap: 0.5rem;
      row-gap: 0.375rem;
    }

    .route-identity-mark {
      width: 2rem;
      height: 2rem;
      grid-row: auto;
    }

    .route-identity-details {
      grid-column: 1 / -1;
      column-gap: 0.375rem;
    }
  }
}

@layer utilities {
  .route-identity-details :global([data-slot='button']) {
    width: 1.5rem;
    height: 1.5rem;
  }

  .route-identity-details :global(svg) {
    width: 0.85rem;
    height: 0.85rem;
  }
}
</style>
