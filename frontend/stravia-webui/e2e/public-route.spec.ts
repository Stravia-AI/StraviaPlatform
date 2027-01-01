import { expect, test } from '@playwright/test'
import { resolve } from 'node:path'
import { createServer } from 'vite'

// 发行版不注册公共扩展。只在隔离的本地开发服务器上注入加载失败的扩展。
test('public extension load failures show a page summary and only safe diagnostics', async ({ page }) => {
  test.setTimeout(120_000)
  const server = await createServer({
    resolve: { alias: { '#webui-extensions': resolve(import.meta.dirname, 'public-route-extension.ts') } },
    server: { host: '127.0.0.1', port: 0, hmr: false },
  })
  try {
    await server.listen()
    const origin = server.resolvedUrls!.local[0]
    const adminRequests: string[] = []
    await page.route('**/api/v1/**', (route) => {
      adminRequests.push(route.request().url())
      return route.abort()
    })
    await page.addInitScript(() => localStorage.setItem('stravia-locale', 'en-US'))
    const navigate = async (path: string) => {
      const url = new URL(path, origin).href
      await page.evaluate((href) => {
        const link = document.createElement('a')
        link.href = href
        document.body.append(link)
        link.click()
        link.remove()
      }, url)
      await page.waitForURL(url)
    }
    for (const [kind, detail] of [
      ['error', 'Module unavailable'],
      ['http', 'HTTP 503'],
      ['unknown', null],
      ['url', null],
    ] as const) {
      // 开发模式首次进入需加载未合并的消息模块，后续通过 Kit 在同页导航。
      const url = new URL(kind === 'error' ? '/broken/error/deep/link' : `/broken/${kind}`, origin).href
      if (kind === 'error') {
        await page.goto(url)
        await page.getByRole('alert').waitFor({ timeout: 60_000 })
      } else {
        await navigate(url)
      }
      await expect(page.getByRole('alert')).toHaveText(
        'Part of this page could not be loaded. Check your connection, then reload.',
      )
      await expect(page.locator('body')).not.toContainText(
        /Worker details could not be loaded|private response|private-query/,
      )
      await expect(page.getByRole('navigation')).toHaveCount(0)
      expect(adminRequests).toEqual([])
      const details = page.locator('details')
      if (detail) {
        await expect(details).toHaveJSProperty('open', false)
        await details.getByText('Technical details', { exact: true }).click()
        await expect(details.getByText(detail, { exact: true })).toBeVisible()
      } else {
        await expect(details).toHaveCount(0)
      }
    }
    // 管理启动失败后，经过公开页再次进入登录页应建立全新的启动状态。
    await navigate('/login')
    await expect(page.getByRole('heading', { name: 'Unable to check server startup' })).toBeVisible()
    await navigate('/broken/error')
    await expect(page.getByRole('alert')).toContainText('Part of this page')
    await page.route('**/api/v1/startup', (route) => route.fulfill({ status: 404 }))
    await page.route('**/api/v1/auth/state', (route) =>
      route.fulfill({ json: { mode: 'server', authenticated: false } }),
    )
    await page.route('**/api/v1/auth/refresh', (route) => route.fulfill({ status: 401 }))
    await navigate('/login')
    await expect(page.locator('#admin-password')).toBeVisible()
  } finally {
    await server.close()
  }
})
