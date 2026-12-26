import { admin, isTauri } from '#lib/admin-client.js'
import * as m from '#lib/paraglide/messages.js'
import type { ConnectClientApplyRequest } from '#lib/connect.js'

/** Planned user-level changes. Downloads are complete files and may contain credentials. */
export interface ConnectClientApplyPlan {
  paths: string[]
  preview: string
  downloads?: { path: string; content: string }[]
}

export interface ConnectClientApplyError {
  code: string
  message: string
  path?: string
}

export async function planConnectClient(
  input: ConnectClientApplyRequest,
  signal?: AbortSignal,
): Promise<ConnectClientApplyPlan> {
  if (!isTauri) return admin.connectClients.preview(input, signal)
  const { invoke } = await import('@tauri-apps/api/core')
  signal?.throwIfAborted()
  const plan = await invoke<ConnectClientApplyPlan>('plan_connect_client', { input })
  signal?.throwIfAborted()
  return plan
}

export function applyConnectClient(input: ConnectClientApplyRequest): Promise<ConnectClientApplyPlan> {
  if (!isTauri) throw new Error('Connect Client Apply is available only in Stravia Desktop')
  return import('@tauri-apps/api/core').then(({ invoke }) =>
    invoke<ConnectClientApplyPlan>('apply_connect_client', { input }),
  )
}

export function asConnectClientApplyError(error: unknown): ConnectClientApplyError {
  if (!isTauri) return { code: 'invalid_input', message: m.connect_apply_plan_failed() }
  if (typeof error === 'object' && error !== null) {
    const candidate = error as Partial<ConnectClientApplyError> & { params?: { path?: unknown } }
    if (typeof candidate.code === 'string' && typeof candidate.message === 'string') {
      const path =
        typeof candidate.path === 'string'
          ? candidate.path
          : typeof candidate.params?.path === 'string'
            ? candidate.params.path
            : undefined
      return { code: candidate.code, message: candidate.message, ...(path !== undefined ? { path } : {}) }
    }
  }
  return { code: 'unknown_error', message: m.connect_apply_plan_failed() }
}
