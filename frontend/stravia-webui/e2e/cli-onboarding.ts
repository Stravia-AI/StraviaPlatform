import { chromium, expect, type Page } from '@playwright/test'
import { execFileSync, spawn } from 'node:child_process'
import { once } from 'node:events'
import { createInterface } from 'node:readline'
import { isolateUpdateCheck } from './prepare-app'

/** 从真实项目接入页核对并执行本机指引，保留隔离 home 中批准的登录供后续验收。 */
export async function onboardCli(
  page: Page,
  origin: string,
  project: { id: string; name: string },
  binary: string,
  home: string,
  locale: string,
  device: boolean,
) {
  const english = locale === 'en-US'
  await page.evaluate((language) => localStorage.setItem('stravia-locale', language), locale)
  await page.goto(`${origin}/account#experimental-features`)
  const experiments = page.locator('#experimental-features-enabled')
  if ((await experiments.getAttribute('aria-checked')) === 'false') await experiments.click()
  await expect(experiments).toHaveAttribute('aria-checked', 'true')
  await page.goto(`${origin}/projects/${project.id}/connect?tab=stravia-cli`)
  const guide = page.getByRole('tabpanel', { name: 'Stravia CLI' })
  await expect(guide).toContainText(project.id)
  // Playwright 强制启用彩色输出；管道按 CLI 的纯文本协议读取 URL 与设备码。
  const options = { cwd: home, env: { ...process.env, HOME: home, USERPROFILE: home, NO_COLOR: '1' } }
  // 只运行已核对的参数，不将页面内容交给 shell。
  async function command(line: string) {
    const text = await guide.getByText(line, { exact: true }).innerText()
    return text.split(' ').slice(1)
  }
  async function run(line: string) {
    return execFileSync(binary, await command(line), { ...options, encoding: 'utf8', timeout: 15_000 })
  }
  expect(await run('stravia --version')).toMatch(/^stravia \d+\./)
  expect(await run('stravia --help')).toContain('login')
  const args = await command(`stravia login ${device ? '--device ' : ''}--instance ${origin}`)
  if (!device) args.push('--no-browser')
  const child = spawn(binary, args, { ...options, timeout: 45_000 })
  const closed = once(child, 'close')
  try {
    const lines = createInterface({ input: child.stderr })
    let url: string | undefined
    let code: string | undefined
    for await (const line of lines) {
      if (line.startsWith(`${origin}/cli/authorize?`)) url = line
      if (line.startsWith('Code: ')) code = line.slice(6)
      if (url && (!device || code)) break
    }
    if (!url) throw new Error('CLI did not provide a local authorization URL')
    const consent = await page.context().newPage()
    await consent.goto(url)
    if (code) {
      await consent.getByRole('textbox', { name: english ? 'Device code' : '设备短码' }).fill(code)
      await consent.getByRole('button', { name: english ? 'Continue' : '继续', exact: true }).click()
    }
    await consent
      .getByRole('combobox', { name: english ? 'Default project for this login' : '本次登录的默认项目' })
      .click()
    await consent.getByRole('option', { name: project.name }).click()
    await consent.getByRole('button', { name: english ? 'Approve' : '批准', exact: true }).click()
    expect((await closed)[0]).toBe(0)
    await consent.close()
  } finally {
    if (child.exitCode === null) child.kill()
    await closed
  }
  expect(JSON.parse(await run('stravia status'))).toMatchObject({
    instance: origin,
    user: { username: 'admin' },
    project: { id: project.id },
    project_source: 'login',
  })
  expect(JSON.parse(await run('stravia tools list --json'))).toMatchObject({
    project_id: project.id,
    tools: expect.arrayContaining([expect.objectContaining({ name: 'StraviaRead' })]),
  })
  expect(JSON.parse(await run('stravia tools describe StraviaRead'))).toMatchObject({
    project_id: project.id,
    tool: { name: 'StraviaRead', input_schema: { required: ['path'] } },
  })
}

// 仅由双库门禁对临时 Server 调用；授权后不导出浏览器会话。
if (import.meta.main) {
  const [origin, id, binary, home] = process.argv.slice(2)
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(origin)) throw new Error('Expected isolated server')
  const browser = await chromium.launch()
  try {
    const context = await browser.newContext()
    await isolateUpdateCheck(context)
    const page = await context.newPage()
    await page.goto(`${origin}/login`)
    await page.locator('#admin-username').fill('admin')
    await page.locator('input[autocomplete="current-password"]').fill('correct horse battery staple')
    await page.locator('button[type="submit"]').click()
    await expect(page.locator('#admin-username')).toBeHidden()
    const project = { id, name: 'CLI project' }
    await onboardCli(page, origin, project, binary, home, 'en-US', false)
    await onboardCli(page, origin, project, binary, home, 'zh-CN', true)
  } finally {
    await browser.close()
  }
}
