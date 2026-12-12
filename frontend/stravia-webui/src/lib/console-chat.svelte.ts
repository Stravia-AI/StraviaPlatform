import { projectPath } from '#lib/project-workspace.js'
import { createContext } from 'svelte'
import { SvelteMap } from 'svelte/reactivity'
import { admin } from '#lib/admin-client.js'
import { ConsoleChatController } from '#lib/console-chat.js'
import { consoleAdminCatalog, fetchResponsesTransport, IndexedDbConversationStore } from '#lib/console-chat-adapters.js'
import { getLocale } from '#lib/paraglide/runtime.js'
import type {
  ConsoleChatControllerOptions,
  ConsoleChatSnapshot,
  ConsoleImageAttachment,
  ConsoleThinkingSelection,
} from '#lib/console-chat-types.js'

export class ConsoleChat {
  readonly projectId: string | null
  readonly path: string
  readonly drafts = new SvelteMap<string | null, { text: string; images: ConsoleImageAttachment[] }>()
  snapshot: ConsoleChatSnapshot
  readonly #controller: ConsoleChatController

  constructor(options: Omit<ConsoleChatControllerOptions, 'onSnapshot'>) {
    this.projectId = options.projectId
    this.path = options.projectId ? projectPath(options.projectId, 'chat') : '/conversations'
    this.#controller = new ConsoleChatController({
      ...options,
      onSnapshot: (snapshot) => {
        this.snapshot = snapshot
      },
    })
    this.snapshot = $state.raw(this.#controller.snapshot)
  }

  start = (): Promise<void> => this.#controller.start()
  newConversation = (): void => this.#controller.newConversation()
  openConversation = (id: string | null): void => this.#controller.openConversation(id)
  selectKey = (id: string | null): void => this.#controller.selectKey(id)
  selectModel = (id: string | null): void => this.#controller.selectModel(id)
  selectThinking = (selection: ConsoleThinkingSelection): void => this.#controller.selectThinking(selection)
  send = (text: string, images?: ConsoleImageAttachment[]): Promise<boolean> => this.#controller.send(text, images)
  stop = (id?: string): Promise<void> => this.#controller.stop(id)
  stopAll = (): Promise<void> => this.#controller.stopAll()
  retry = (): Promise<void> => this.#controller.retry()
  regenerate = (): Promise<void> => this.#controller.regenerate()
  edit = (messageId: string, text: string): Promise<boolean> => this.#controller.edit(messageId, text)
  rename = (id: string, title: string): Promise<void> => this.#controller.rename(id, title)
  delete = (id: string): Promise<void> => this.#controller.delete(id)
  clearAll = (): Promise<void> => this.#controller.clearAll()
  refreshCatalog = (): Promise<void> => this.#controller.refreshCatalog()
  refreshEligibility = (): void => this.#controller.refreshEligibility()
  findConversations = (query: string) => this.#controller.findConversations(query)
  readOnlyReasonFor = (id: string) => this.#controller.readOnlyReasonFor(id)
}

export const [getConsoleChat, setConsoleChat] = createContext<ConsoleChat>()

/** A single layout owns all in-flight requests. Changing the route only changes which controller is displayed. */
export class ConsoleChats {
  readonly store = new IndexedDbConversationStore()
  readonly #projects = new SvelteMap<string | null, ConsoleChat>()

  /** Null selects the unassigned, read-only legacy archive. */
  forProject(id: string | null): ConsoleChat {
    let chat = this.#projects.get(id)
    if (!chat) {
      chat = createConsoleChat(id, this.store)
      this.#projects.set(id, chat)
    }
    return chat
  }
  /** Stop and checkpoint when leaving the document, not when leaving a project. */
  async stopAll(): Promise<void> {
    await Promise.all([...this.#projects.values()].map((chat) => chat.stopAll()))
  }
}
export const [getConsoleChats, setConsoleChats] = createContext<ConsoleChats>()

function createConsoleChat(projectId: string | null, store: IndexedDbConversationStore): ConsoleChat {
  return new ConsoleChat({
    projectId,
    store,
    transport: fetchResponsesTransport,
    catalog: consoleAdminCatalog(projectId),
    generateTitle: async ({ apiKeyId, userMessage, assistantMessage }) => {
      try {
        if (!projectId) return null
        await admin.apiKeys.get(projectId, apiKeyId)
        const result = await admin.platformLlm.generateConversationTitle({
          api_key_id: apiKeyId,
          user_message: userMessage,
          assistant_message: assistantMessage ?? null,
          locale: getLocale(),
        })
        return result.title
      } catch (error) {
        console.debug('Failed to generate conversation title', error)
        return null
      }
    },
  })
}
