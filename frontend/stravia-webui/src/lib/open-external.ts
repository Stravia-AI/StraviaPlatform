import { isTauri } from '#lib/admin-client.js'

/** 官网首页，不指向特定发行版或安装包。 */
export const websiteUrl = 'https://www.stravia.cn/'

export async function openExternalUrl(url: string): Promise<void> {
  if (isTauri) {
    const { openUrl } = await import('@tauri-apps/plugin-opener')
    await openUrl(url)
    return
  }

  window.open(url, '_blank', 'noopener,noreferrer')
}
