import type { QueryKey } from '@tanstack/svelte-query'
import { createSnapshotWriter } from '#lib/snapshot-writer.js'

/**
 * 在组件初始化时为一个设置资源创建写入入口。同一 QueryClient 内按资源排队，
 * 轮到当前操作时才读取已确认快照。提交失败原样抛给发起行，不修改缓存或阻塞下一次提交。
 */
export function createSettingWrite<Input, Snapshot>(
  queryKey: QueryKey,
  commit: (input: Input, current: Snapshot | undefined) => Promise<Snapshot>,
): (input: Input) => Promise<Snapshot> {
  const write = createSnapshotWriter<Snapshot>(() => queryKey)
  return (input) => write((current) => commit(input, current))
}
