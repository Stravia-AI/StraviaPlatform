import { pendingProviderWrites, verifyProviderSnapshot, workerNeedsVerification } from '#lib/admin-client.js'
import { useQueryClient, type QueryKey, type QueryClient } from '@tanstack/svelte-query'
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
  const scope = String(queryKey[0])
  if (!['setting', 'artifact-settings', 'outbound-proxy-settings'].includes(scope))
    return (input) => write((current) => commit(input, current))
  const client = useQueryClient()
  return (input) => write((current) => commitSetting(client, scope, queryKey[1], () => commit(input, current)))
}

// 进入队列前尚未开始核实的保存也必须在实际提交时检查；不可等待可能一直挂起的 GET。
export async function commitSetting<T>(
  client: QueryClient,
  scope: string,
  key: unknown,
  commit: () => Promise<T>,
): Promise<T> {
  const id = typeof key === 'string' ? key : ''
  if (pendingProviderWrites(client, scope).has(id)) throw new Error('Settings refresh required')
  try {
    const saved = await commit()
    if (scope === 'outbound-proxy-settings')
      void client.invalidateQueries({ queryKey: ['setting', 'update_proxy_mode'] })
    return saved
  } catch (error) {
    if (
      workerNeedsVerification(error) ||
      (error && typeof error === 'object' && 'status' in error && error.status === 409)
    ) {
      // 只核实此次写入的资源。关闭编辑器不等待回读，排队的下一次写入也不能使用旧快照。
      void verifyProviderSnapshot(client, scope, id)
    }
    throw error
  }
}
