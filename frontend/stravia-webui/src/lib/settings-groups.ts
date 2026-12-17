import * as m from '#lib/paraglide/messages.js'
import { adminPath } from './admin-workspace'

/** 系统设置分组按任务排列；个人与设备偏好从个人菜单进入。 */
export const settingsGroups = ['general', 'network', 'data', 'advanced'] as const

export type SettingsGroup = (typeof settingsGroups)[number]

/** 分组显示名；导航与页面标题共用同一份映射。 */
export const settingsGroupLabels = {
  general: m.settings_group_general,
  network: m.settings_group_network,
  data: m.settings_group_data,
  advanced: m.settings_group_advanced,
} as const satisfies Record<SettingsGroup, () => string>

/** 缺省或未知的值显示「通用」；调用方不改写地址。 */
export function resolveSettingsGroup(value: string | null): SettingsGroup {
  return settingsGroups.find((group) => group === value) ?? 'general'
}

/** 指向分组（可选分区锚点）的站内相对地址（交给 `resolve()`），供导航与跨页入口使用。 */
export function settingsGroupHref(group: SettingsGroup, anchor?: string): string {
  return `${adminPath('settings')}?view=${group}${anchor ? `#${anchor}` : ''}`
}
