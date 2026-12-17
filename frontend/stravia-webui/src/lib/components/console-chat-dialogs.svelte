<script lang="ts">
import type { Snippet } from 'svelte'
import { provideConversationDialogs, type ConversationDialogTarget as Target } from '#lib/console-chat-dialogs.js'
import { afterNavigate, goto } from '$app/navigation'
import { resolve } from '$app/paths'
import { page } from '$app/state'
import { toast } from 'svelte-sonner'
import { getConsoleChat } from '#lib/console-chat.svelte.js'
import { localizeBackendErrorMessage } from '#lib/backend-error.js'
import { DraftGuard } from '#lib/draft-guard.svelte.js'
import * as m from '#lib/paraglide/messages.js'
import DraftDiscardDialog from '#lib/components/draft-discard-dialog.svelte'
import { Button } from '#lib/components/ui/button/index.js'
import { Input } from '#lib/components/ui/input/index.js'
import { Spinner } from '#lib/components/ui/spinner/index.js'
import * as Dialog from '#lib/components/ui/dialog/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'
import * as Field from '#lib/components/ui/field/index.js'

let { children }: { children: Snippet } = $props()
const chat = getConsoleChat()
let target = $state.raw<Target | null>(null)
let renameOpen = $state(false)
let deleteOpen = $state(false)
let title = $state('')
let busy = $state(false)
let error = $state('')
let trigger: HTMLElement | null = null
const changed = $derived(title.trim() !== target?.title)
const guard = new DraftGuard({ dirty: () => renameOpen && changed, busy: () => busy })
const setRenameOpen = guard.openChange((open) => (renameOpen = open))

function prepare(item: Target | null, origin: HTMLElement | null) {
  // Snapshot identity and baseline, not the row or its message history: streaming may reorder the table.
  target = item && { id: item.id, title: item.title }
  trigger = origin
  error = ''
}
provideConversationDialogs({
  rename(item, origin) {
    prepare(item, origin)
    title = item.title
    renameOpen = true
  },
  remove(item, origin) {
    prepare(item, origin)
    deleteOpen = true
  },
})

afterNavigate(({ shallow }) => {
  if (!shallow) {
    renameOpen = false
    deleteOpen = false
    trigger = null
  }
})

function restoreFocus(event: Event) {
  if (trigger?.isConnected) {
    event.preventDefault()
    trigger.focus()
  }
  trigger = null
}

async function rename() {
  if (!target || busy || !title.trim() || !changed) return
  busy = true
  error = ''
  try {
    await chat.rename(target.id, title.trim())
    renameOpen = false
    toast.success(m.console_chat_renamed())
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
  } finally {
    busy = false
  }
}
async function remove() {
  if (busy) return
  busy = true
  error = ''
  const id = target?.id
  try {
    if (id !== undefined) {
      await chat.delete(id)
      chat.drafts.delete(id)
    } else {
      await chat.clearAll()
      chat.drafts.clear()
    }
    deleteOpen = false
    toast.success(m.console_chat_deleted())
  } catch (cause) {
    error = localizeBackendErrorMessage(cause)
    return
  } finally {
    busy = false
  }
  if (id !== undefined && page.url.pathname === chat.path && page.url.searchParams.get('conversation') === id) {
    await goto(resolve(chat.path))
  }
}
</script>

{@render children()}
<Dialog.Root bind:open={() => renameOpen, setRenameOpen}>
  <Dialog.Content showCloseButton={!busy} onCloseAutoFocus={restoreFocus}>
    <Dialog.Header><Dialog.Title>{m.console_chat_rename_title()}</Dialog.Title></Dialog.Header>
    <form
      class="flex flex-col gap-4"
      onsubmit={(event) => {
        event.preventDefault()
        void rename()
      }}>
      <Field.FieldGroup>
        <Field.Field>
          <Field.FieldLabel for="conversation-title">{m.console_chat_title()}</Field.FieldLabel>
          <Input id="conversation-title" bind:value={title} disabled={busy} required />
        </Field.Field>
      </Field.FieldGroup>
      {#if error}<Field.FieldError>{error}</Field.FieldError>{/if}
      <Dialog.Footer>
        <Button type="button" variant="outline" disabled={busy} onclick={() => setRenameOpen(false)}>
          {m.common_cancel()}
        </Button>
        <Button type="submit" disabled={busy || !title.trim() || !changed} aria-busy={busy}>
          {#if busy}<Spinner data-icon="inline-start" />{/if}{m.console_chat_rename()}
        </Button>
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>
<DraftDiscardDialog {guard} />
<AlertDialog.Root bind:open={deleteOpen} pending={busy}>
  <AlertDialog.Content onCloseAutoFocus={restoreFocus}>
    <AlertDialog.Header>
      <AlertDialog.Title>{target ? m.console_chat_delete_title() : m.console_chat_clear_title()}</AlertDialog.Title>
      <AlertDialog.Description>
        {target
          ? m.console_chat_delete_description({ title: target.title })
          : m.console_chat_clear_description({ count: chat.snapshot.conversations.length })}
      </AlertDialog.Description>
    </AlertDialog.Header>
    {#if error}<Field.FieldError>{error}</Field.FieldError>{/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action variant="destructive" onclick={() => void remove()}>
        {target ? m.console_chat_delete() : m.console_chat_clear()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
