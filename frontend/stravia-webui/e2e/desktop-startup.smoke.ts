import { readFile } from 'node:fs/promises'
import { join } from 'node:path'

import { $, browser, expect } from '@wdio/globals'

import en from '../messages/en-US.json' with { type: 'json' }
import zh from '../messages/zh-CN.json' with { type: 'json' }
import type { DesktopStartupState } from '../src/lib/desktop-startup'

describe('Desktop startup recovery', () => {
  it('retains a usable recovery window without opening or replacing failed storage', async () => {
    await browser.tauri.switchWindow('main')
    const surface = $('div[data-testid="desktop-startup"]')
    await expect(surface).toHaveAttribute('data-status', 'failed')
    await expect(surface).toBeDisplayed()
    const state = await browser.tauri.execute(({ core }) =>
      core.invoke<DesktopStartupState>('get_desktop_startup_state'),
    )
    expect(state.status).toBe('failed')
    // data/db/gateway.db 会先作为旧版 SQLite 升级源校验，失败时尚未启动 Gateway。
    const database = process.env.STRAVIA_DESKTOP_E2E_STARTUP_FAILURE === 'database'
    expect(state.stage).toBe(database ? 'database_upgrade' : 'data_directory')
    expect(state.error?.code).toBe(database ? 'unsupported' : 'data_directory')
    await expect($('a[href="/admin/providers"]')).not.toExist()
    expect(new URL(await browser.getUrl()).pathname).not.toBe('/login')
    await expect(surface.$('button[data-testid="startup-restart"]')).toBeEnabled()
    await expect(surface.$('button[data-testid="startup-exit"]')).toBeEnabled()
    if (!state.error || !state.logPath) throw new Error('Missing startup failure diagnostics')
    const messages = (await $('html').getAttribute('lang')) === 'zh-CN' ? zh : en
    const recovery = surface.$('main section[aria-labelledby="desktop-startup-title"]')
    const alert = recovery.$('[role="alert"]')
    await expect(alert).toHaveText(expect.stringContaining(messages.desktop_startup_failed_title))
    if (database) {
      // 升级失败直接提供日志和脱敏报告，不展示原始技术详情。
      await expect(alert).toHaveText(expect.stringContaining(messages.desktop_startup_upgrade_unsupported))
      await expect(alert).toHaveText(expect.stringContaining(messages.desktop_startup_upgrade_safe))
      await expect(recovery.$('details')).not.toExist()
      await expect(recovery.$('button[data-testid="startup-copy"]')).not.toExist()
      expect(state.error.reportPath).toBeTruthy()
      const report = recovery.$(`button=${messages.desktop_startup_upgrade_export}`)
      await expect(report).toBeEnabled()
      await report.click()
    } else {
      await expect(alert).toHaveText(expect.stringContaining(messages.desktop_startup_failure_data_directory))
      await expect(alert).toHaveText(expect.stringContaining(messages.desktop_startup_failed_action))
      await recovery.$('details > summary').click()
      const details = recovery.$('details pre')
      await expect(details).toHaveText(expect.stringContaining(state.error.details))
      await expect(details).toHaveText(expect.stringContaining(state.logPath))
      const copy = recovery.$('button[data-testid="startup-copy"]')
      await expect(copy).toBeEnabled()
      await copy.click()
    }
    await expect(recovery.$(`button=${messages.desktop_startup_open_logs}`)).toBeEnabled()

    const runRoot = process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT
    if (!runRoot) throw new Error('Missing isolated desktop test root')
    const fixture = join(runRoot, 'data', ...(database ? ['db'] : []), 'gateway.db')
    expect(await readFile(fixture, 'utf8')).toBe('startup-recovery-fixture: preserve this data')
    const diagnostic = await readFile(state.logPath, 'utf8')
    expect(diagnostic).toContain(`ERROR code=${state.error.code} details=`)
    await browser.refresh()
    const restoredSurface = $('div[data-testid="desktop-startup"]')
    await expect(restoredSurface).toHaveAttribute('data-status', 'failed')
    await expect(restoredSurface.$('button[data-testid="startup-restart"]')).toBeEnabled()
  })
})
