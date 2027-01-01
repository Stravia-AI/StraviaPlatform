import { isTauri } from '#lib/auth.js'
import type { CapabilitiesResponse } from '#lib/types/capabilities.js'

export type SessionPermission =
  'platform:manage' | 'project:write' | 'provider:manage' | 'observation:read' | 'api_key:read' | 'own_api_key:read'

export function hasPermission(snapshot: CapabilitiesResponse | undefined, permission: SessionPermission): boolean {
  return isTauri || (snapshot?.permissions?.includes(permission) ?? snapshot?.auth_mode === 'single_admin')
}
