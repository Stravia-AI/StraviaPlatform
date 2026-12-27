import { createParser } from 'eventsource-parser'
import { adminSdk } from '#lib/admin-sdk.js'
import { sourceSnapshot, pluginSnapshot, marketSnapshot } from '#lib/plugin-snapshot.js'
import {
  pluginMarketplaceGet,
  pluginMarketplacePreviewInstall,
  pluginMarketplaceRefresh,
  pluginSourceList,
  pluginSourceConfirm,
  pluginSourcePreview,
  pluginSourceDelete,
  pluginSourceUpdate,
  pluginSourceTrustConfirm,
  pluginSourceTrustPreview,
  pluginList,
  pluginConfirm,
  pluginImport,
  pluginUninstall,
  pluginRestore,
} from '#lib/generated/admin/index.js'
import type { ConfirmPluginUpdate, PluginPreview, MarketplaceInstallInput, MarketplaceProgress } from '#lib/types.js'

async function prepareMarketplaceInstall(
  input: MarketplaceInstallInput,
  onProgress: (progress: MarketplaceProgress) => void,
  signal?: AbortSignal,
): Promise<PluginPreview> {
  const { response } = await pluginMarketplacePreviewInstall({
    ...adminSdk,
    body: input,
    signal,
    parseAs: 'stream',
    headers: { Accept: 'text/event-stream' },
  })
  if (!response.body || !response.headers.get('content-type')?.toLowerCase().startsWith('text/event-stream')) {
    throw new Error('Expected marketplace preview event stream')
  }
  const reader = response.body.getReader()
  let preview: PluginPreview | undefined
  const parser = createParser({
    onEvent({ event, data }) {
      const payload: unknown = JSON.parse(data)
      if (event === 'progress') onProgress(payload as MarketplaceProgress)
      else if (event === 'preview') preview = payload as PluginPreview
      else if (event === 'error') {
        const detail = payload as { code?: string; message?: string }
        const error = new Error(detail.message ?? 'Marketplace preparation failed') as Error & { code?: string }
        error.code = detail.code
        throw error
      }
    },
  })
  const decoder = new TextDecoder()
  try {
    while (true) {
      const chunk = await reader.read()
      signal?.throwIfAborted()
      parser.feed(decoder.decode(chunk.value, { stream: !chunk.done }))
      if (chunk.done) break
    }
    // 只有空行结束的事件才完整，EOF 不补发未完成的预览。
    if (!preview) throw new Error('Marketplace preview stream ended without a preview')
    return preview
  } finally {
    await reader.cancel().catch(() => {})
    reader.releaseLock()
  }
}

export const pluginSources = {
  list: async () => sourceSnapshot((await pluginSourceList(adminSdk)).data.data),
  preview: async (body: { url: string; fingerprint?: string | null }) =>
    (await pluginSourcePreview({ ...adminSdk, body })).data.data,
  confirm: async (body: { preview_id: string }) => (await pluginSourceConfirm({ ...adminSdk, body })).data.data,
  update: async (source_id: string, body: { enabled?: boolean; include_prerelease?: boolean; auto_update?: boolean }) =>
    (await pluginSourceUpdate({ ...adminSdk, path: { source_id }, body })).data.data,
  delete: async (source_id: string) => {
    await pluginSourceDelete({ ...adminSdk, path: { source_id } })
  },
  trustPreview: async (source_id: string) =>
    (await pluginSourceTrustPreview({ ...adminSdk, path: { source_id } })).data.data,
  trustConfirm: async (source_id: string, body: { preview_id: string }) =>
    (await pluginSourceTrustConfirm({ ...adminSdk, path: { source_id }, body })).data.data,
}

export const pluginMarketplace = {
  get: async () => marketSnapshot((await pluginMarketplaceGet(adminSdk)).data.data),
  refresh: async (body: { source_id?: string | null }) =>
    (await pluginMarketplaceRefresh({ ...adminSdk, body })).data.data,
  previewInstall: async (body: MarketplaceInstallInput) =>
    (await pluginMarketplacePreviewInstall({ ...adminSdk, body })).data.data,
  prepareInstall: prepareMarketplaceInstall,
}

export const vendorPlugins = {
  list: async () => pluginSnapshot((await pluginList(adminSdk)).data.data),
  import: async (file: File) =>
    (
      await pluginImport({
        ...adminSdk,
        body: file,
        bodySerializer: null,
        headers: {
          'Content-Type': file.name.toLowerCase().endsWith('.wasm.zst') ? 'application/zstd' : 'application/wasm',
        },
      })
    ).data.data,
  confirm: async (body: ConfirmPluginUpdate) => (await pluginConfirm({ ...adminSdk, body })).data.data,
  restoreBuiltin: async (vendor_id: string) => (await pluginRestore({ ...adminSdk, path: { vendor_id } })).data.data,
  uninstall: async (vendor_id: string) => {
    await pluginUninstall({ ...adminSdk, path: { vendor_id } })
  },
}
