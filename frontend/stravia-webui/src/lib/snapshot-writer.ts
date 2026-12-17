import { createMutation, hashKey, useQueryClient, type QueryKey } from '@tanstack/svelte-query'

/**
 * 在组件初始化期间创建。返回的提交函数按查询键串行执行写入，失败只拒绝当前调用。
 * 写入完整配置时应在回调内读取最新缓存；分区写入则捕获提交时的输入。响应替换整个快照。
 */
export function createSnapshotWriter<T>(key: () => QueryKey) {
  type Write = (current: T | undefined) => Promise<T>
  const client = useQueryClient()
  const mutation = createMutation(() => {
    const queryKey = key()
    return {
      mutationKey: queryKey,
      scope: { id: hashKey(queryKey) },
      // 桌面或本地服务在浏览器报告离线时仍可用，不挂起写入和离开守卫。
      networkMode: 'always' as const,
      mutationFn: async (write: Write) => {
        const snapshot = await write(client.getQueryData<T>(queryKey))
        // 先前发出的读取不能回滚保存结果。
        await client.cancelQueries({ queryKey, exact: true })
        client.setQueryData(queryKey, snapshot)
        return snapshot
      },
    }
  })
  return (write: Write) => mutation.mutateAsync(write)
}
