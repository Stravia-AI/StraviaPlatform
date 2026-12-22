import type { QueryFunctionContext } from '@tanstack/svelte-query'
import { capabilitiesQueryKey } from '#lib/admin-client.js'
import { authenticatedFetch, decodeAdmin } from '#lib/auth.js'
import * as m from '#lib/paraglide/messages.js'
import type { CapabilitiesResponse } from '#lib/types.js'

/** 仅在已认证的管理界面使用；其他认证模式未声明当前用户的全局权限，不能由用户名推断。 */
export function isLocalAdmin(capabilities: CapabilitiesResponse | undefined): boolean {
  return capabilities?.auth_mode === 'single_admin'
}

interface InstanceWindow {
  version: number
  window_seconds: number
  total: number
  limit: number | null
  available: number | null
  earliest_release_at_ms: number | null
}

function count(value: number | null): value is number {
  return value !== null && Number.isSafeInteger(value) && value >= 0
}

/** 仅供本地全局管理员读取。无权限或明确不支持时返回 null，读失败、数据无效或取消时拒绝。 */
export async function readInstanceWindow({ signal, client }: QueryFunctionContext): Promise<InstanceWindow | null> {
  const response = await authenticatedFetch('/instance-window', { signal, cache: 'no-store' })
  if (response.status === 403) {
    await client.invalidateQueries({ queryKey: capabilitiesQueryKey })
    return null
  }
  if (response.status === 404 || response.status === 405) return null
  const data = await decodeAdmin<InstanceWindow | null | undefined>(response)
  // null 会隐藏额度并停轮询；只有明确声明的新版本才视为不兼容。
  if (data && Number.isSafeInteger(data.version) && data.version > 1) return null
  if (data?.version !== 1 || data.window_seconds !== 86_400) {
    throw new Error(m.frontend_error_invalid_admin_json())
  }
  const { total, limit, available, earliest_release_at_ms: release } = data
  const validLimit =
    limit === null
      ? available === null
      : count(limit) &&
        limit > 0 &&
        count(available) &&
        (available === 0 ? total >= limit : total + available === limit)
  const validRelease =
    limit === null || total === 0
      ? release === null
      : release !== null && Number.isSafeInteger(release) && Number.isFinite(new Date(release).getTime())
  if (!count(total) || !validLimit || !validRelease) {
    throw new Error(m.frontend_error_invalid_admin_json())
  }
  return data
}
