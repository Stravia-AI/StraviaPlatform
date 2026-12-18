import { createContext } from 'svelte'
import { parseEnumParam } from './url-query-state'
import type {
  ClaudeModelMappings,
  CliToolId,
  CodeImageOptions,
  CodeLanguage,
  CodeProtocol,
  OmpSettings,
} from '#lib/connect.js'

/** 项目切换和旧书签只保留已注册的接入页签；cli 是原有的第三方客户端页。 */
export const CONNECT_TABS = ['cli', 'code', 'stravia-cli'] as const

/** 从 URL 选择接入方式，缺失或未知时返回默认的第三方客户端页签。 */
export function connectTab(query: Pick<URLSearchParams, 'get'>) {
  return parseEnumParam(query, 'tab', CONNECT_TABS, 'cli')
}

/** Non-secret choices held while visiting setup resources in the originating project. */
export interface ConnectDraft {
  projectId: string
  tab: (typeof CONNECT_TABS)[number]
  codeLanguage: CodeLanguage
  codeProtocol: CodeProtocol
  codeModelId: string
  codeKeyId: string
  codeImageOptions?: CodeImageOptions
  cliToolId: CliToolId
  cliKeyId: string
  ompSettings?: OmpSettings
  claudeModelIds: Record<keyof ClaudeModelMappings, string>
}

export interface ConnectSetup {
  draft: ConnectDraft | undefined
  createKey: boolean
}

// 由根布局持有，仅在补齐资源期间保留选择 ID，不保存 secret 或写入浏览器存储。
export const [getConnectSetup, setConnectSetup] = createContext<ConnectSetup>()
