/** UI 快照允许显式 null 表示未设置；保留 SDK 的必填字段和可选标记。 */
export type NullableOptional<T> = { [K in keyof T]: undefined extends T[K] ? T[K] | null : T[K] }
