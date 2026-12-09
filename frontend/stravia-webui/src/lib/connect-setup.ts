import { createContext } from 'svelte'
import type {
  ClaudeModelMappings,
  CliToolId,
  CodeImageOptions,
  CodeLanguage,
  CodeProtocol,
} from '#lib/connect.js'

export interface ConnectDraft {
  tab: 'cli' | 'code' | 'mcp'
  codeLanguage: CodeLanguage
  codeProtocol: CodeProtocol
  codeModelId: string
  codeKeyId: string
  codeImageOptions?: CodeImageOptions
  cliToolId: CliToolId
  cliKeyId: string
  claudeModelIds: Record<keyof ClaudeModelMappings, string>
  mcpKeyId?: string
  mcpSnippetFormat?: 'json' | 'curl'
}

export interface ConnectSetup {
  draft: ConnectDraft | undefined
  createKey: boolean
}

// 由根布局持有，仅在补齐资源期间保留选择 ID，不保存 secret 或写入浏览器存储。
export const [getConnectSetup, setConnectSetup] = createContext<ConnectSetup>()
