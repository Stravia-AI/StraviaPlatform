<script lang="ts">
import { goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { onDestroy, onMount, tick, untrack } from 'svelte'
import type { MouseEventHandler } from 'svelte/elements'
import { toast } from 'svelte-sonner'
import { projectPath } from '#lib/project-workspace.js'
import { isTauri } from '#lib/admin-client.js'
import { copyText } from '#lib/clipboard.js'
import { getConsoleChat } from '#lib/console-chat.svelte.js'
import { consoleAssistantBlocks, consoleAssistantContent, consoleVisibleText } from '#lib/console-chat.js'
import type {
  ConsoleChatSnapshot,
  ConsoleConversation,
  ConsoleImageAttachment,
  ConsoleMessage,
} from '#lib/console-chat-types.js'

import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { formatLogTime, formatNumber } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import ConsoleChatActions from '#lib/components/console-chat-actions.svelte'
import ConsoleChatComposer from '#lib/components/console-chat-composer.svelte'
import ConsoleResponseProgress from '#lib/components/console-response-progress.svelte'
import ConversationMessage from '#lib/components/conversation-message.svelte'
import ConsolePlatformActivity from '#lib/components/console-platform-activity.svelte'
import ObservationActivity from '#lib/components/observation-activity.svelte'
import DesktopPortNotice from '#lib/components/desktop-port-notice.svelte'
import MarkdownContent from '#lib/components/markdown-content.svelte'
import StreamingMarkdown from '#lib/components/streaming-markdown.svelte'
import VirtualList from '#lib/components/virtual-list.svelte'
import { Button, buttonVariants } from '#lib/components/ui/button/index.js'
import * as Tooltip from '#lib/components/ui/tooltip/index.js'
import BrandMark from '#lib/components/brand-mark.svelte'
import ArrowDownIcon from '@lucide/svelte/icons/arrow-down'
import CopyIcon from '@lucide/svelte/icons/copy'
import PencilIcon from '@lucide/svelte/icons/pencil'
import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw'
import SquarePenIcon from '@lucide/svelte/icons/square-pen'
import { Skeleton } from '#lib/components/ui/skeleton/index.js'
import { Textarea } from '#lib/components/ui/textarea/index.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as Empty from '#lib/components/ui/empty/index.js'

const chat = getConsoleChat()
const snapshot: ConsoleChatSnapshot = $derived(chat.snapshot)
const conversation: ConsoleConversation | null = $derived(snapshot.currentConversation)
const generation = $derived(conversation ? snapshot.generations[conversation.id] : undefined)
const lastMessage = $derived(conversation?.messages.at(-1))
const title = $derived(conversation?.title ?? m.console_chat_new())
const heading = $derived(snapshot.missingConversation ? m.console_chat_missing() : title)
let text = $state('')
let images = $state<ConsoleImageAttachment[]>([])
let composer = $state<HTMLTextAreaElement | null>(null)
let surface = $state<HTMLElement | null>(null)
let follow = $state(true)
let editingId = $state<string | null>(null)
let editText = $state('')
let editor = $state<HTMLTextAreaElement | null>(null)
let scroller = $state<HTMLElement | null>(null)
let messageList = $state<{ scrollToEnd(): void }>()
let previousConversation: string | null = null
let previousAddress: string | null | undefined
let preservedNavigation: string | null | undefined

const guide = $derived.by(() => {
  if (!chat.projectId) return null
  switch (snapshot.blocker) {
    case 'no-models':
    case 'disabled-models':
      return {
        title: m.console_chat_review_models_title(),
        description: m.console_chat_review_models_description(),
        label: m.project_models_title(),
        href: projectPath(chat.projectId, 'models'),
      }
    case 'no-keys':
      return {
        title: m.console_chat_create_api_key_title(),
        description: m.console_chat_create_api_key_description(),
        label: m.common_create_api_key(),
        href: projectPath(chat.projectId, 'api-keys'),
      }
    case 'unavailable-keys':
      return {
        title: m.console_chat_review_api_keys_title(),
        description: m.console_chat_review_api_keys_description(),
        label: m.console_chat_review_api_keys(),
        href: projectPath(chat.projectId, 'api-keys'),
      }
    default:
      return null
  }
})
const readOnlyText = $derived(
  snapshot.readOnlyReason === 'legacy'
    ? m.console_chat_unassigned()
    : snapshot.readOnlyReason === 'deleted'
      ? m.console_chat_key_deleted()
      : snapshot.readOnlyReason === 'disabled'
        ? m.console_chat_key_disabled()
        : m.console_chat_key_expired(),
)
function saveDraft() {
  if (
    !chat.projectId ||
    previousAddress === undefined ||
    (previousAddress && !chat.snapshot.conversations.some((item) => item.id === previousAddress))
  )
    return
  if (text || images.length) chat.drafts.set(previousAddress, { text, images })
  else chat.drafts.delete(previousAddress)
}
onDestroy(saveDraft)
$effect(() => {
  const id = page.url.searchParams.get('conversation')
  if (id !== previousAddress) {
    if (id !== preservedNavigation) {
      untrack(saveDraft)
      const draft = chat.drafts.get(id)
      text = draft?.text ?? ''
      images = draft?.images ?? []
    }
    previousAddress = id
    preservedNavigation = undefined
  }
  untrack(() => chat.openConversation(id))
})
$effect(() => {
  const id = snapshot.currentConversationId
  if (id !== previousConversation) {
    previousConversation = id
    editingId = null
    followLatest()
  }
})
onMount(() => {
  scroller = surface?.closest('main') ?? null
  const onScroll = () => {
    if (scroller) follow = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop < 80
  }
  scroller?.addEventListener('scroll', onScroll, { passive: true })
  const resize = new ResizeObserver(() => {
    if (surface && scroller) surface.style.setProperty('--chat-workspace-height', `${scroller.clientHeight - 32}px`)
    // 输入框增高会推高页面底部，正文列表看不到这类变化。
    if (follow) messageList?.scrollToEnd()
  })
  if (surface) resize.observe(surface)
  if (scroller) resize.observe(scroller)
  return () => {
    scroller?.removeEventListener('scroll', onScroll)
    resize.disconnect()
  }
})
// 尚未测量的消息按文字量估高；挂载后以实测高度为准。
const estimatedHeights = new WeakMap<ConsoleMessage, number>()
function estimateMessageHeight(message: ConsoleMessage): number {
  let height = estimatedHeights.get(message)
  if (height === undefined) {
    const text = message.role === 'user' ? message.text : consoleAssistantContent(message).text
    const images = message.role === 'user' && message.images?.length ? 300 : 0
    height = 96 + images + Math.ceil(text.length / 80) * 24
    estimatedHeights.set(message, height)
  }
  return height
}
// 列表在尾部追加时只会跟随已贴底的读者，发送与切换对话要显式回到最新。
function followLatest() {
  follow = true
  void tick().then(() => messageList?.scrollToEnd())
}
async function command(action: () => Promise<unknown>) {
  try {
    await action()
  } catch (cause) {
    toast.error(localizeBackendErrorMessage(cause))
  }
}
async function send() {
  if (!text.trim() || generation || !snapshot.selectedKeyId || !snapshot.selectedModelId) return
  const draft = text
  const attachments = images
  // 发送即清空，生成期间可以撰写下一条；发送键在本轮结束后才恢复。
  chat.drafts.delete(previousAddress ?? null)
  text = ''
  images = []
  followLatest()
  let id: string | null = null
  let sent = false
  let rolledBack = false
  try {
    const pending = chat.send(draft, attachments)
    id = chat.snapshot.currentConversationId
    // 首次发送建立对话身份不是用户切换对话，不能清掉生成期间写下的下一条。
    if (id && page.url.searchParams.get('conversation') !== id) {
      preservedNavigation = id
      await goto(resolve(`${chat.path}?conversation=${encodeURIComponent(id)}`), { reset: false })
    }
    sent = await pending
    if (
      !sent &&
      id &&
      !chat.snapshot.conversations.some((item) => item.id === id) &&
      page.url.searchParams.get('conversation') === id
    ) {
      preservedNavigation = null
      rolledBack = true
      await goto(resolve(chat.path), { reset: false })
    }
  } catch (cause) {
    toast.error(localizeBackendErrorMessage(cause))
  }
  // 未成功时把草稿还给仍停留在原处的用户；生成期间已写下的下一条优先，不覆盖。
  const here = page.url.searchParams.get('conversation')
  if (!sent && !text && !images.length && (rolledBack ? here === null : here === id)) {
    text = draft
    images = attachments
  }
  composer?.focus()
}
async function newConversation() {
  chat.newConversation()
  await goto(resolve(chat.path))
  composer?.focus()
}
async function copy(value: string, trigger: HTMLElement) {
  await command(async () => {
    await copyText(consoleVisibleText(value), trigger)
    toast.success(m.common_copied_clipboard())
  })
}
async function startEdit(id: string, value: string) {
  editingId = id
  editText = value
  await tick()
  editor?.focus()
}
async function submitEdit(id: string) {
  if (!editText.trim() || generation || snapshot.readOnlyReason) return
  followLatest()
  try {
    await chat.edit(id, editText)
  } catch (cause) {
    toast.error(localizeBackendErrorMessage(cause))
  }
  // 编辑生效后原消息被替换；本地保存失败时历史与草稿都恢复，编辑框继续保留。
  if (editingId === id && !chat.snapshot.currentConversation?.messages.some((message) => message.id === id))
    editingId = null
}
</script>

{#snippet iconAction(
  label: string,
  Icon: typeof CopyIcon,
  onclick: MouseEventHandler<HTMLElement>,
  disabled = false,
  compact = false,
)}
  <Tooltip.Root>
    <Tooltip.Trigger
      aria-label={label}
      {disabled}
      {onclick}
      class={buttonVariants({
        variant: 'ghost',
        size: 'icon',
        class: compact
          ? 'size-7 rounded-md text-muted-foreground hover:text-foreground'
          : 'text-muted-foreground hover:text-foreground',
      })}>
      <Icon class={compact ? 'size-3.5' : undefined} />
    </Tooltip.Trigger>
    <Tooltip.Content>{label}</Tooltip.Content>
  </Tooltip.Root>
{/snippet}

{#snippet messageRow(message: ConsoleMessage)}
  <div class="message-row">
    {#if message.role === 'user'}
      {@const editing = editingId === message.id && !snapshot.readOnlyReason}
      {@const userText = message.text}
      <ConversationMessage user label={m.console_chat_user_message()}>
        {#if editing}<form
            class="flex w-[40rem] max-w-full flex-col gap-2"
            onsubmit={(event) => {
              event.preventDefault()
              void submitEdit(message.id)
            }}>
            <label for="chat-edit-message" class="sr-only">{m.console_chat_edit_message()}</label>
            <Textarea
              bind:ref={editor}
              id="chat-edit-message"
              bind:value={editText}
              rows={3}
              class="max-h-72 min-h-20 resize-none bg-background dark:bg-background"
              onkeydown={(event: KeyboardEvent) => {
                if (event.isComposing) return
                if (event.key === 'Escape') {
                  event.preventDefault()
                  editingId = null
                } else if (event.key === 'Enter') {
                  event.preventDefault()
                  if (event.ctrlKey || event.metaKey || event.shiftKey) {
                    const input = event.currentTarget as HTMLTextAreaElement
                    input.setRangeText('\n', input.selectionStart, input.selectionEnd, 'end')
                    input.dispatchEvent(new Event('input', { bubbles: true }))
                  } else if (!event.repeat) {
                    void submitEdit(message.id)
                  }
                }
              }} />

            <div class="flex justify-end gap-2">
              <Button type="button" variant="ghost" onclick={() => (editingId = null)}>{m.common_cancel()}</Button>

              <Button
                type="submit"
                disabled={!editText.trim() ||
                  Boolean(generation) ||
                  !snapshot.selectedModelId ||
                  Boolean(guide) ||
                  Boolean(snapshot.catalogError)}>
                {m.console_chat_resend()}
              </Button>
            </div>
          </form>
        {:else}<p class="whitespace-pre-wrap">{consoleVisibleText(message.text)}</p>{/if}
        {#if message.images?.length}<div class="flex flex-wrap gap-2">
            {#each message.images as image (image.id)}<img
                src={image.dataUrl}
                alt={image.name}
                class="max-h-72 max-w-full rounded-lg border object-contain" />{/each}
          </div>{/if}
        {#snippet meta()}
          <div class="flex items-center gap-1">
            <time datetime={message.createdAt} class="px-1 font-technical">{formatLogTime(message.createdAt)}</time>
            {@render iconAction(
              m.console_chat_copy_message(),
              CopyIcon,
              (event) => void copy(userText, event.currentTarget),
              false,
              true,
            )}
            {#if !snapshot.readOnlyReason && !editing}
              {@render iconAction(
                m.console_chat_edit_message(),
                PencilIcon,
                () => void startEdit(message.id, consoleVisibleText(userText)),
                Boolean(generation),
                true,
              )}
            {/if}
          </div>
        {/snippet}
      </ConversationMessage>
    {:else}
      {@const content = consoleAssistantContent(message)}
      {@const usage = message.usage}
      {@const live = generation && message === lastMessage}
      {@const blocks = live ? (generation.blocks ?? []) : consoleAssistantBlocks(message)}
      <ConversationMessage label={m.console_chat_assistant_response()}>
        {#if live || message.elapsedMs !== undefined}
          <ConsoleResponseProgress {message} active={Boolean(live)} />
        {/if}
        {#each blocks as block (block.id)}
          {#if block.kind === 'platform-activity'}
            <ConsolePlatformActivity {block} />
          {:else if block.kind === 'thinking'}
            <ObservationActivity
              activity={block}
              expansionPolicy="chat"
              followed={live && generation.followedThinkingIds.includes(block.id)}
              minimumHeadingLevel={2} />
          {:else if consoleVisibleText(block.text).trim()}
            {#if live}<StreamingMarkdown
                text={consoleVisibleText(block.text)}
                active
                allowImages
                minimumHeadingLevel={2}
                variant="document" />
            {:else}<MarkdownContent
                text={consoleVisibleText(block.text)}
                allowImages
                minimumHeadingLevel={2}
                variant="document" />
            {/if}
          {/if}
        {/each}

        {#if message.status === 'failed' && !live}
          <div role="alert" class="text-destructive">
            {localizeBackendErrorMessage(
              message.error ?? m.console_chat_request_failed(),
            )}{#if message === lastMessage && !snapshot.retryModelAvailable}
              <p class="mt-1 text-sm">{m.console_chat_model_recovery()}</p>
            {/if}
          </div>
        {/if}

        {#if live}
          <span role="status" class="sr-only">{m.console_chat_generating()}</span>
        {:else}
          <div class="flex items-center gap-1">
            {@render iconAction(
              m.console_chat_copy(),
              CopyIcon,
              (event) => void copy(content.text, event.currentTarget),
              false,
              true,
            )}
            {#if message === lastMessage && !generation && !snapshot.readOnlyReason}
              {#if message.status === 'failed'}<Button
                  variant="outline"
                  disabled={!snapshot.retryModelAvailable || Boolean(guide) || Boolean(snapshot.catalogError)}
                  onclick={() => void command(() => chat.retry())}>
                  {m.console_chat_retry()}
                </Button>
              {/if}

              {@render iconAction(
                m.console_chat_regenerate(),
                RefreshCwIcon,
                () => void command(() => chat.regenerate()),
                !snapshot.selectedModelId ||
                  Boolean(guide) ||
                  Boolean(snapshot.catalogError) ||
                  (snapshot.historyHasImages && !snapshot.modelSupportsImages),
                true,
              )}
            {/if}

            <div
              class="flex min-w-0 flex-1 flex-wrap items-center gap-x-2 gap-y-0.5 px-1 text-xs text-muted-foreground tabular-nums">
              <span class="font-technical break-all">{message.routeId}</span><span>
                {m.console_chat_effort()}: {message.thinkingLevel === 'default'
                  ? m.console_chat_default()
                  : message.thinkingLevel}
              </span><time datetime={message.createdAt} class="font-technical">{formatLogTime(message.createdAt)}</time>
              {#if usage?.inputTokens !== undefined}<span>
                  {m.console_chat_input_tokens({ count: formatNumber(usage.inputTokens) })}
                </span>{/if}
              {#if usage?.outputTokens !== undefined}<span>
                  {m.console_chat_output_tokens({ count: formatNumber(usage.outputTokens) })}
                </span>{/if}
              {#if usage?.cacheReadTokens !== undefined}<span>
                  {m.console_chat_cache_read_tokens({ count: formatNumber(usage.cacheReadTokens) })}
                </span>{/if}
              {#if usage?.cacheWriteTokens !== undefined}<span>
                  {m.console_chat_cache_write_tokens({ count: formatNumber(usage.cacheWriteTokens) })}
                </span>{/if}
              {#if message.elapsedMs === undefined}
                {#if message.status === 'stopped'}<span role="status">
                    {m.console_chat_stopped()}
                  </span>{:else if message.status === 'incomplete'}<span role="status">
                    {m.console_chat_incomplete()}
                  </span>{/if}
              {/if}
            </div>
          </div>{/if}
      </ConversationMessage>
    {/if}
  </div>
{/snippet}

<svelte:head><title>{title} · Stravia</title></svelte:head>
<section bind:this={surface} class="chat-surface">
  {#if isTauri}<DesktopPortNotice />{/if}
  <header class="flex min-w-0 items-center gap-2">
    <h1 class="min-w-0 flex-1 truncate text-base font-medium" title={heading}>{heading}</h1>
    <div class="flex shrink-0 items-center gap-1">
      {#if chat.projectId}{@render iconAction(m.console_chat_new(), SquarePenIcon, () => void newConversation())}
        <ConsoleChatActions {conversation} />
      {:else}<Button variant="outline" href={resolve(chat.path)}>{m.console_chat_legacy()}</Button>{/if}
    </div>
  </header>
  {#if snapshot.storageError}<p role="alert" class="text-destructive">
      {m.console_chat_storage_error()}
      {localizeBackendErrorMessage(snapshot.storageError)}
    </p>{/if}
  {#if snapshot.loadError || snapshot.catalogError}
    <div role="alert" class="flex flex-col items-start gap-3">
      <p class="text-destructive">{localizeBackendErrorMessage(snapshot.loadError ?? snapshot.catalogError)}</p>
      <Button
        variant="outline"
        onclick={() => void command(() => (snapshot.loadError ? chat.start() : chat.refreshCatalog()))}>
        {m.console_chat_retry()}
      </Button>
    </div>
  {/if}
  {#if snapshot.loading}<div role="status" aria-label={m.console_chat_loading()} class="flex flex-col gap-4">
      <Skeleton class="h-8 w-48" /><Skeleton class="h-32 w-full" />
    </div>
  {:else if snapshot.missingConversation}
    <Empty.Root>
      <Empty.Header>
        <Empty.Description>{m.console_chat_missing_description()}</Empty.Description>
      </Empty.Header><Empty.Content>
        {#if chat.projectId}<Button onclick={() => void newConversation()}>{m.console_chat_start_new()}</Button>{/if}
      </Empty.Content>
    </Empty.Root>
  {:else}
    {#if conversation?.messages.length}
      <VirtualList
        bind:this={messageList}
        items={conversation.messages}
        itemKey={(message: ConsoleMessage) => message.id}
        estimateSize={estimateMessageHeight}
        {scroller}
        row={messageRow}
        endThreshold={follow ? 80 : -1} />
    {:else if !guide && !snapshot.loadError && !snapshot.catalogError}
      <Empty.Root class="flex-1">
        <Empty.Header>
          <Empty.Media><BrandMark class="size-10 text-muted-foreground" /></Empty.Media><Empty.Title
            class="text-2xl font-medium text-balance">
            {m.console_chat_start_prompt()}
          </Empty.Title>
        </Empty.Header>
      </Empty.Root>
    {/if}
    {#if snapshot.readOnlyReason}
      <Alert.Root role="status" class="mt-auto">
        <Alert.Title>{m.console_chat_read_only()}</Alert.Title><Alert.Description>
          <p>{readOnlyText}</p>
          {#if chat.projectId}<Button variant="outline" onclick={() => void newConversation()}>
              {m.console_chat_other_key()}
            </Button>{/if}
        </Alert.Description>
      </Alert.Root>
    {:else if guide}
      <Empty.Root class="mx-auto my-auto w-full max-w-xl" aria-labelledby="chat-setup-title">
        <Empty.Header>
          <Empty.Title><h2 id="chat-setup-title">{guide.title}</h2></Empty.Title><Empty.Description>
            {guide.description}
          </Empty.Description>
        </Empty.Header><Empty.Content>
          <Button href={resolve(guide.href)}>{guide.label}</Button><Button
            variant="ghost"
            onclick={() => void command(() => chat.refreshCatalog())}>
            {m.console_chat_refresh()}
          </Button>
        </Empty.Content>
      </Empty.Root>
    {:else if !snapshot.loadError && !snapshot.catalogError}
      <div class="composer-dock">
        {#if !follow && conversation}<Tooltip.Root>
            <Tooltip.Trigger
              aria-label={m.console_chat_latest()}
              onclick={() => {
                follow = true
                messageList?.scrollToEnd()
              }}
              class={buttonVariants({
                variant: 'outline',
                size: 'icon',
                class: 'jump-latest rounded-full bg-card shadow-md dark:bg-card',
              })}>
              <ArrowDownIcon />
            </Tooltip.Trigger>
            <Tooltip.Content>{m.console_chat_latest()}</Tooltip.Content>
          </Tooltip.Root>{/if}
        <ConsoleChatComposer
          bind:text
          bind:images
          bind:composer
          onsend={send}
          onstop={() => void command(() => chat.stop())} />
      </div>
    {/if}
    {#if generation && (guide || snapshot.catalogError || snapshot.readOnlyReason)}<Button
        variant="outline"
        onclick={() => void command(() => chat.stop())}>
        {m.console_chat_stop()}
      </Button>{/if}
  {/if}
</section>

<style>
.chat-surface {
  display: flex;
  width: 100%;
  max-width: var(--reading-max-width);
  min-width: 0;
  min-height: var(--chat-workspace-height, calc(100svh - 5rem));
  flex-direction: column;
  gap: 1.5rem;
  margin-inline: auto;
}
/* 消息间距由行承担：虚拟化器只量得到行高，量不到外边距。 */
.message-row {
  padding-bottom: 1.5rem;
}
.composer-dock {
  position: sticky;
  bottom: -1rem;
  display: flex;
  width: 100%;
  min-width: 0;
  flex-direction: column;
  gap: 0.5rem;
  margin-top: auto;
  padding-block: 0.75rem max(1rem, env(safe-area-inset-bottom));
  background: var(--background);
}
/* 正文滚到输入区下方时渐隐，而不是被底色硬切。 */
.composer-dock::before {
  position: absolute;
  inset-inline: 0;
  bottom: 100%;
  height: 2.5rem;
  background: linear-gradient(to bottom, transparent, var(--background));
  content: '';
  pointer-events: none;
}
/* 浮在正文上，不占输入区布局，出现与消失时输入框不跳动。 */
.composer-dock :global(.jump-latest) {
  position: absolute;
  bottom: calc(100% + 0.25rem);
  left: 50%;
  z-index: 1;
  translate: -50% 0;
}
</style>
