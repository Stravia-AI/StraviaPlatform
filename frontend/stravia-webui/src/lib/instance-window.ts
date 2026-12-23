import type { QueryFunctionContext } from '@tanstack/svelte-query'
import { capabilitiesQueryKey } from '#lib/admin-client.js'
import { adminSdk } from '#lib/admin-sdk.js'
import { readReport, validReportObject } from '#lib/report-response.js'
import { systemInstanceWindow, type WindowStatus } from '#lib/generated/admin/index.js'
import * as m from '#lib/paraglide/messages.js'
import type { CapabilitiesResponse } from '#lib/types.js'

/** 仅在已认证的管理界面使用；其他认证模式未声明当前用户的全局权限，不能由用户名推断。 */
export function isLocalAdmin(capabilities: CapabilitiesResponse | undefined): boolean {
  return capabilities?.auth_mode === 'single_admin'
}

function count(value: number | null): value is number {
  return value !== null && Number.isSafeInteger(value) && value >= 0
}

/** 仅供本地全局管理员读取。无权限或明确不支持时返回 null，读失败、数据无效或取消时拒绝。 */
export async function readInstanceWindow({ signal, client }: QueryFunctionContext): Promise<WindowStatus | null> {
  let data: WindowStatus
  try {
    data = await readReport(systemInstanceWindow({ ...adminSdk, signal, cache: 'no-store' }), validReportObject)
  } catch (error) {
    const status = error instanceof Error && 'status' in error ? error.status : undefined
    if (status === 403) await client.invalidateQueries({ queryKey: capabilitiesQueryKey })
    if (status === 403 || status === 404 || status === 405) return null
    throw error
  }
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
