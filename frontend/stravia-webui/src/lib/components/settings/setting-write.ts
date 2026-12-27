import { useQueryClient, type QueryKey } from '@tanstack/svelte-query'
import { createSnapshotWriter } from '#lib/snapshot-writer.js'

/** 回读不占用编辑器或保存队列；同一设置仍须等权威快照返回才能再次提交。 */
export function createSettingWrite<Input, Snapshot>(
  queryKey: QueryKey,
  commit: (input: Input, current: Snapshot | undefined) => Promise<Snapshot>,
): (input: Input) => Promise<Snapshot> {
  const write = createSnapshotWriter<Snapshot>(() => queryKey, { detached: true })
  const client = useQueryClient()
  return async (input) => {
    const saved = await write((current) => commit(input, current))
    if (queryKey[0] === 'outbound-proxy-settings')
      void client.invalidateQueries({ queryKey: ['setting', 'update_proxy_mode'] })
    return saved
  }
}
