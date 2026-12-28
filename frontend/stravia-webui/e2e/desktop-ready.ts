import { $, browser } from '@wdio/globals'

import type { DesktopStartupState } from '../src/lib/desktop-startup.js'

export async function waitForDesktopAdmin() {
  await browser.tauri.switchWindow('main')
  let previous = ''
  let failure = ''
  await browser.waitUntil(
    async () => {
      if (await $('nav a[data-sidebar="menu-button"][href="/admin"]').isExisting()) return true
      // 恢复窗口仍有有效 WebDriver 会话，但不会出现管理导航。只回传启动阶段和错误码。
      const state = await browser.tauri.execute(async ({ core }) => {
        const { status, stage, error } = await core.invoke<DesktopStartupState>('get_desktop_startup_state')
        return { status, stage, code: error?.code }
      })
      const summary = `${state.status} stage=${state.stage} code=${state.code ?? 'none'}`
      if (summary !== previous) {
        process.stderr.write(`[desktop-startup] ${summary}\n`)
        previous = summary
      }
      if (state.status === 'failed') failure = summary
      return Boolean(failure)
    },
    { timeout: 180_000, timeoutMsg: 'Desktop admin navigation did not appear' },
  )
  if (failure) throw new Error(`Desktop startup ${failure}`)
}
