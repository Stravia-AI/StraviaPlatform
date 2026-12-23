<script lang="ts">
import { toast } from 'svelte-sonner'
import * as m from '#lib/paraglide/messages.js'
import { redactionError } from '#lib/backend-error.js'
import type { CustomCredentialRule } from '#lib/types.js'
import * as Alert from '#lib/components/ui/alert/index.js'
import * as AlertDialog from '#lib/components/ui/alert-dialog/index.js'

interface Props {
  target: Pick<CustomCredentialRule, 'id' | 'name'> | null
  pending: boolean
  disabled?: boolean
  ondelete: (id: string) => Promise<void | 'warned'>
  focusAfterDelete?: () => void
}

let { target = $bindable(), pending = $bindable(), disabled = false, ondelete, focusAfterDelete }: Props = $props()
let deleted = false
let error = $state('')

function close(): void {
  target = null
  error = ''
}

async function remove(): Promise<void> {
  if (!target || pending || disabled) return
  pending = true
  error = ''
  try {
    const outcome = await ondelete(target.id)
    deleted = true
    if (outcome !== 'warned') toast.success(m.credential_custom_deleted())
    close()
  } catch (cause) {
    error = redactionError(cause)
  } finally {
    pending = false
  }
}
</script>

<AlertDialog.Root
  {pending}
  bind:open={
    () => target !== null,
    (next) => {
      if (!next) close()
    }
  }>
  <AlertDialog.Content
    onCloseAutoFocus={(event: Event) => {
      if (!deleted || !focusAfterDelete) return
      deleted = false
      event.preventDefault()
      focusAfterDelete()
    }}>
    <AlertDialog.Header>
      <AlertDialog.Title>{m.credential_custom_delete_title({ name: target?.name ?? '' })}</AlertDialog.Title>
      <AlertDialog.Description>{m.credential_custom_delete_description()}</AlertDialog.Description>
    </AlertDialog.Header>
    {#if error}
      <Alert.Root variant="destructive" role="alert"><Alert.Description>{error}</Alert.Description></Alert.Root>
    {/if}
    <AlertDialog.Footer>
      <AlertDialog.Cancel>{m.common_cancel()}</AlertDialog.Cancel>
      <AlertDialog.Action {disabled} variant="destructive" onclick={remove}>
        {m.credential_custom_delete()}
      </AlertDialog.Action>
    </AlertDialog.Footer>
  </AlertDialog.Content>
</AlertDialog.Root>
