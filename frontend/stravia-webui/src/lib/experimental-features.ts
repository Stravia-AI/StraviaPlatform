import * as m from '#lib/paraglide/messages.js'

export const EXPERIMENTAL_FEATURES_STORAGE_KEY = 'stravia-experimental-features'

export interface ExperimentalFeatureDefinition {
  readonly id: string
  readonly label: () => string
}

/**
 * 未完成 / 实验性 UI 功能集中注册表（默认隐藏）。
 *
 * 将某功能转为稳定版只需两步：
 * 1. 从下方数组删除对应条目，`ExperimentalFeatureId` 收窄后 TypeScript 会立即标出所有残留门控；
 * 2. 删除被标出的门控判断及对应的路由 `+layout.svelte` `<ExperimentalFeatureGate>`。
 */
export const EXPERIMENTAL_FEATURE_CATALOG = [
  { id: 'workers', label: m.app_shell_nav_workers },
  { id: 'stravia-cli', label: m.connect_stravia_cli },
  { id: 'learn-ee', label: m.settings_about_learn_ee },
] as const satisfies readonly ExperimentalFeatureDefinition[]

export type ExperimentalFeatureId = (typeof EXPERIMENTAL_FEATURE_CATALOG)[number]['id']

export const EXPERIMENTAL_FEATURE_IDS: readonly ExperimentalFeatureId[] = EXPERIMENTAL_FEATURE_CATALOG.map(
  (feature) => feature.id,
)

export function hasExperimentalFeatures(): boolean {
  return EXPERIMENTAL_FEATURE_CATALOG.length > 0
}

export function getExperimentalFeature(id: ExperimentalFeatureId): ExperimentalFeatureDefinition | undefined {
  return EXPERIMENTAL_FEATURE_CATALOG.find((feature) => feature.id === id)
}

export function parseExperimentalFeaturesFlag(raw: string | null | undefined): boolean {
  return raw === 'true'
}

export function readExperimentalFeaturesEnabled(storage?: Pick<Storage, 'getItem'> | null): boolean {
  if (!storage) return false
  try {
    return parseExperimentalFeaturesFlag(storage.getItem(EXPERIMENTAL_FEATURES_STORAGE_KEY))
  } catch {
    return false
  }
}

export function writeExperimentalFeaturesEnabled(
  enabled: boolean,
  storage?: Pick<Storage, 'setItem' | 'removeItem'> | null,
): void {
  if (!storage) return
  try {
    if (enabled) storage.setItem(EXPERIMENTAL_FEATURES_STORAGE_KEY, 'true')
    else storage.removeItem(EXPERIMENTAL_FEATURES_STORAGE_KEY)
  } catch {
    // 隐私模式或存储受限时保持内存态生效，不阻断页面交互。
  }
}
