import * as m from '#lib/paraglide/messages.js'

import { invoke } from '@tauri-apps/api/core'
import { isTauri, nextDesktopPortSeq, syncDesktopServerPort } from '#lib/auth.js'

export type DesktopPortMode = 'fixed' | 'fallback' | 'configError'
export type BindingFailureKind = 'addrInUse' | 'other'
export type OwnerLookupStatus = 'notApplicable' | 'identifying' | 'found' | 'unknown'
export type PortOperationErrorCode = 'invalidPort' | 'bindFailed' | 'storeWriteFailed' | 'noFixedPort'

export interface PortOwner {
  name: string
  pid: number
}

export interface BindingFailure {
  kind: BindingFailureKind
  message: string
}

export interface DesktopPortState {
  currentPort: number
  fixedPort: number | null
  mode: DesktopPortMode
  externalAccess: boolean
  bindingFailure: BindingFailure | null
  ownerLookup: OwnerLookupStatus
  owners: PortOwner[]
  configError: string | null
  candidatePort: number | null
  candidateError: DesktopPortOperationError | null
}

export interface DesktopPortOperationError {
  code: PortOperationErrorCode
  message: string
  bindingFailure: BindingFailure | null
  ownerLookup: OwnerLookupStatus
  owners: PortOwner[]
}

export interface DesktopClientSettings {
  launchAtLogin: boolean
  silentStart: boolean
  lanAddresses: string[]
}

async function invokeDesktop<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri) throw new Error(m.desktop_client_error_desktop_only())
  return invoke<T>(command, args)
}

async function readPortState(command: string, args?: Record<string, unknown>): Promise<DesktopPortState> {
  const seq = nextDesktopPortSeq()
  const state = await invokeDesktop<DesktopPortState>(command, args)
  syncDesktopServerPort(state.currentPort, seq)
  return state
}

async function commitPortState(command: string, args?: Record<string, unknown>): Promise<DesktopPortState> {
  const state = await invokeDesktop<DesktopPortState>(command, args)
  syncDesktopServerPort(state.currentPort)
  return state
}

export function getDesktopPortState(): Promise<DesktopPortState> {
  return readPortState('get_desktop_port_state')
}

export function setDesktopFixedPort(port: number): Promise<DesktopPortState> {
  return commitPortState('set_desktop_fixed_port', { port })
}

export function recheckDesktopFixedPort(): Promise<DesktopPortState> {
  return commitPortState('recheck_desktop_fixed_port')
}

export function setDesktopExternalAccess(enabled: boolean): Promise<DesktopPortState> {
  return commitPortState('set_desktop_external_access', { enabled })
}

export function getDesktopClientSettings(): Promise<DesktopClientSettings> {
  return invokeDesktop('get_desktop_client_settings')
}

export function setDesktopLaunchAtLogin(enabled: boolean): Promise<DesktopClientSettings> {
  return invokeDesktop('set_desktop_launch_at_login', { enabled })
}

export function setDesktopSilentStart(enabled: boolean): Promise<DesktopClientSettings> {
  return invokeDesktop('set_desktop_silent_start', { enabled })
}

export function asDesktopPortOperationError(error: unknown): DesktopPortOperationError | undefined {
  if (!error || typeof error !== 'object') return undefined
  const candidate = error as Partial<DesktopPortOperationError>
  if (typeof candidate.code !== 'string' || typeof candidate.message !== 'string') return undefined
  return {
    code: candidate.code,
    message: candidate.message,
    bindingFailure: candidate.bindingFailure ?? null,
    ownerLookup: candidate.ownerLookup ?? 'notApplicable',
    owners: Array.isArray(candidate.owners) ? candidate.owners : [],
  }
}

export { isTauri }
