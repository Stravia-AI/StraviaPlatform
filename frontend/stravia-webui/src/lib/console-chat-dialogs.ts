import { createContext } from 'svelte'
import type { ConsoleConversation } from '#lib/console-chat-types.js'

/** Stable identity and initial label for the conversation selected in the reader or history. */
export type ConversationDialogTarget = Pick<ConsoleConversation, 'id' | 'title'>

/** Both layouts open the same project-local dialogs. A null removal target means this project's history. */
export const [getConversationDialogs, provideConversationDialogs] = createContext<{
  rename(target: ConversationDialogTarget, trigger: HTMLElement | null): void
  remove(target: ConversationDialogTarget | null, trigger: HTMLElement | null): void
}>()
