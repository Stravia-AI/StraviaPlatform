import { test as base, expect } from '@playwright/test'
import { createServer } from 'node:http'
import { once } from 'node:events'
import { spawn } from 'node:child_process'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { stripVTControlCharacters } from 'node:util'
import type { ApiKey, Project } from '../src/lib/types'
import { isolateUpdateCheck, productServerEnv } from './prepare-app'

const test = base.extend<{
  instance: { origin: string; api: <T = unknown>(path: string, method?: string, body?: unknown) => Promise<T> }
}>({
  instance: async ({ context, page }, use) => {
    base.setTimeout(120_000)
    const directory = await mkdtemp(join(tmpdir(), 'stravia-project-keys-'))
    const binary =
      process.env.STRAVIA_BINARY ??
      resolve(
        import.meta.dirname,
        '../../../target/test-artifacts/services',
        process.platform === 'win32' ? 'stravia-server.exe' : 'stravia-server',
      )
    const server = spawn(binary, ['--host', '127.0.0.1', '--port', '0', '--data-dir', directory], {
      cwd: directory,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: productServerEnv(),
    })
    const closed = new Promise<void>((resolve) => server.once('close', () => resolve()))
    try {
      const ready = await new Promise<{ origin: string; token: string }>((resolve, reject) => {
        let logs = ''
        const timeout = setTimeout(() => reject(new Error('Isolated production server did not become ready')), 45_000)
        const receive = (chunk: Buffer) => {
          logs += stripVTControlCharacters(chunk.toString())
          const token = /Stravia setup token:\s*(\S+)/.exec(logs)?.[1]
          const port = /(?:Stravia Server listening|startup listener opened)[^\n]*127\.0\.0\.1:(\d+)/.exec(logs)?.[1]
          if (token && port) {
            clearTimeout(timeout)
            resolve({ origin: `http://127.0.0.1:${port}`, token })
          }
        }
        server.stdout?.on('data', receive)
        server.stderr?.on('data', receive)
        server.once('error', (error) => {
          clearTimeout(timeout)
          reject(error)
        })
        server.once('exit', (code) => {
          clearTimeout(timeout)
          reject(new Error(`Server exited before readiness: ${code}`))
        })
      })
      await isolateUpdateCheck(context)
      await context.addInitScript(() => {
        localStorage.setItem('stravia-locale', 'en-US')
        localStorage.setItem('stravia-sidebar-state', 'expanded')
      })

      await page.goto(`${ready.origin}/setup`)
      const api = async (path: string, method = 'GET', body?: unknown) => {
        // Setup can navigate the document while completing; the shared cookie
        // context keeps fixture preparation independent of that document lifetime.
        const response = await context.request.fetch(`${ready.origin}/api/v1${path}`, {
          method,
          headers: { 'content-type': 'application/json', 'x-stravia-csrf': '1', origin: ready.origin },
          data: body,
        })
        if (!response.ok()) throw new Error(`${method} ${path}: ${response.status()}`)
        return response.status() === 204 ? undefined : (await response.json()).data
      }
      await api('/setup/claim', 'POST', { token: ready.token })
      await api('/setup/complete', 'POST', {
        database: { backend: 'sqlite' },
        username: 'admin',
        password: 'isolated project password',
        client_base_url: ready.origin,
      })
      await page.goto(`${ready.origin}/login`)
      await page.locator('#admin-username').fill('admin')
      await page.locator('input[autocomplete="current-password"]').fill('isolated project password')
      await page.locator('button[type="submit"]').click()
      await expect(page.locator('#admin-username')).toBeHidden()
      await use({ origin: ready.origin, api })
    } finally {
      if (server.exitCode === null) server.kill()
      await closed
      await rm(directory, { recursive: true, force: true })
    }
  },
})

test('Connect downloads the selected client extension and a private configuration from the real server', async ({
  page,
  instance: { origin, api },
}) => {
  const service = await api<{ id: string }>('/providers', 'POST', {
    name: 'Local provider',
    source: {
      type: 'custom',
      vendor: 'custom',
      channel: 'default',
      protocol: 'open-responses',
      base_url: 'http://127.0.0.1:9',
    },
    credential: { type: 'none' },
    vendor_options: {},
  })
  await api('/providers/' + service.id + '/models', 'POST', {
    model_id: 'chat',
    metadata: { name: 'Chat', modalities: { input: ['text'], output: ['text'] } },
  })
  await api('/models/bind', 'POST', { backend_kind: 'provider', provider_id: service.id, model: 'chat' })
  const key = await api<ApiKey>('/api-keys', 'POST', { name: 'Local client', project_id: 'default' })
  await page.goto(origin + '/projects/default/connect')
  for (const [label, path] of [
    ['Pi', '~/.pi/agent/'],
    ['DeepSeek Harness', '~/.dsh/'],
    ['OpenCode', '~/.config/opencode/'],
    ['OpenClaw', '~/.openclaw/'],
    ['Hermes Agent', '~/.hermes/'],
  ]) {
    await page.locator('#cli-tool').click()
    await page.getByRole('option', { name: label, exact: true }).click()
    await expect(page.getByText(path + 'stravia.json', { exact: true })).toBeVisible()
    await expect(page.getByRole('switch', { name: 'Stravia image generation' })).toBeDisabled()
    await expect(page.getByRole('switch', { name: 'Stravia web search' })).toBeDisabled()
    const preview = page.locator('pre.route-code-plane').first()
    await expect(preview).not.toContainText(key.key)
    await expect(preview).not.toContainText('compactionModel')
    const supportsCompaction = label === 'Pi' || label === 'DeepSeek Harness'
    const compaction = page.getByLabel('Preferred compaction model', { exact: true })
    if (supportsCompaction) {
      await compaction.click()
      await page.getByRole('option', { name: /Chat/i }).click()
      await expect(preview).toContainText('compactionModel')
    } else {
      await expect(compaction).toHaveCount(0)
    }
    await page
      .getByText(/View extension source/)
      .first()
      .click()
    await expect(page.locator('pre.route-code-plane').nth(1)).toBeVisible()
    const pending = page.waitForEvent('download')
    await page.getByRole('button', { name: 'Download stravia.json', exact: true }).click()
    const download = await pending
    expect(download.suggestedFilename()).toBe('stravia.json')
    const settings = JSON.parse(await readFile(await download.path(), 'utf8'))
    expect(settings).toMatchObject({ host: origin, apiKey: key.key, webSearch: false, imageGeneration: false })
    if (supportsCompaction) expect(settings.compactionModel).toBe('chat')
    else expect(settings).not.toHaveProperty('compactionModel')
  }
})

test('project keys stay in their workspace; editing and failed saves preserve permissions and drafts', async ({
  page,
  instance: ready,
}) => {
  const { api } = ready
  const team: Project = await api('/projects', 'POST', { name: 'Engineering' })
  const project = ready.origin + '/projects/' + team.id
  await page.goto(project + '/connect')
  await page.locator('#cli-tool').click()
  await page.getByRole('option', { name: 'OpenCode', exact: true }).click()
  await page.getByRole('button', { name: 'Create an API Key', exact: true }).click()
  await expect(page).toHaveURL(project + '/api-keys')
  const editor = page.getByRole('dialog')
  await expect(editor.getByRole('combobox', { name: 'Project' })).toHaveCount(0)
  const name = editor.getByLabel('Name', { exact: true })
  await name.fill('Shared client')
  const recall = editor.getByRole('switch', { name: 'History recall' })
  await recall.click()
  const save = editor.getByRole('button', { name: 'Save API Key' })
  await save.click()
  await editor.getByRole('button', { name: 'Done' }).click()
  expect(await api('/api-keys?project_id=default')).toEqual([])
  const [created]: ApiKey[] = await api('/api-keys?project_id=' + team.id)
  expect(created).toMatchObject({ name: 'Shared client', project_id: team.id, history_recall_enabled: true })
  await page.getByRole('link', { name: 'Continue setup', exact: true }).click()
  await expect(page).toHaveURL(project + '/connect')
  await expect(page.locator('#cli-tool')).toContainText('OpenCode')
  await expect(page.getByRole('button', { name: 'Write configuration' })).toHaveCount(0)
  await api('/api-keys', 'POST', { name: 'Shared client' })
  await api('/api-keys', 'POST', { name: 'Reserved', project_id: team.id })
  await page.goto(project + '/api-keys')
  await page.getByRole('button', { name: 'Shared client', exact: true }).click()
  await expect(recall).toBeChecked()
  await name.fill('Reserved')
  await page.keyboard.press('Escape')
  await page.getByRole('button', { name: 'Keep editing' }).click()
  await expect(name).toHaveValue('Reserved')
  await save.click()
  await expect(page.getByText('An API Key named Reserved already exists.')).toBeVisible()
  await expect(name).toHaveValue('Reserved')
  await name.fill('Updated')
  await save.click()
  await page.getByRole('button', { name: 'Updated', exact: true }).click()
  await expect(name).toHaveValue('Updated')
  await expect(recall).toBeChecked()
  expect(await api('/api-keys/' + created.id + '?project_id=' + team.id)).toMatchObject({
    name: 'Updated',
    history_recall_enabled: true,
  })
  await page.goto(ready.origin + '/projects/default/api-keys')
  await expect(page.getByRole('button', { name: 'Shared client', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Updated', exact: true })).toHaveCount(0)
})

test('global key moves preserve historical requests and spend and change admission for subsequent calls', async ({
  page,
  context,
  instance: { origin, api },
}) => {
  const provider = createServer((request, response) => {
    request.resume()
    response.writeHead(200, { 'content-type': 'application/json' })
    response.end(
      JSON.stringify(
        request.method === 'GET'
          ? { object: 'list', data: [{ id: 'synthetic', object: 'model', created: 1, owned_by: 'synthetic' }] }
          : {
              id: 'synthetic-completion',
              object: 'chat.completion',
              created: 1,
              model: 'synthetic',
              choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }],
              usage: { prompt_tokens: 10, completion_tokens: 1, total_tokens: 11 },
            },
      ),
    )
  })
  provider.listen(0, '127.0.0.1')
  await once(provider, 'listening')
  try {
    const address = provider.address()
    if (!address || typeof address === 'string') throw new Error('Local provider has no TCP address')
    const service = await api<{ id: string }>('/providers', 'POST', {
      name: 'Local provider',
      source: {
        type: 'custom',
        vendor: 'custom',
        channel: 'default',
        protocol: 'openai-compatible',
        base_url: 'http://127.0.0.1:' + address.port,
      },
      credential: { type: 'api_key', value: 'synthetic-only' },
      vendor_options: {},
    })
    await api('/providers/' + service.id + '/models', 'POST', {
      model_id: 'synthetic',
      metadata: { name: 'Local model', modalities: { input: ['text'], output: ['text'] } },
    })
    const model = (id: string, amount: string) =>
      api<{ id: string }>('/models', 'POST', {
        model_id: id,
        purpose: 'inference',
        display_name: id,
        targets: [{ backend_kind: 'provider', provider_id: service.id, model: 'synthetic' }],
        billing: { mode: 'per_call', amount, currency: 'usd' },
      })
    const before = await model('before-move', '0.25')
    const after = await model('after-move', '0.50')
    const source: Project = await api('/projects', 'POST', {
      name: 'Source',
      rpm_limit: 20,
      spend_limit: '10',
      allow_all_models: false,
      model_ids: [before.id],
    })
    const target: Project = await api('/projects', 'POST', {
      name: 'Destination',
      allow_all_models: false,
      model_ids: [after.id],
    })
    await api(`/projects/${source.id}/features/web-search`, 'PUT', {
      mode: 'override',
      config: { enabled: false, backend: null },
    })
    await api('/api-keys', 'POST', { name: 'Reserved', project_id: target.id })
    await page.goto(origin + '/admin/api-keys')
    await page.getByRole('button', { name: 'Create API Key' }).click()
    const editor = page.getByRole('dialog')
    const owner = editor.locator('#api-key-project')
    const name = editor.getByLabel('Name', { exact: true })
    const recall = editor.getByRole('switch', { name: 'History recall' })
    const save = editor.getByRole('button', { name: 'Save API Key' })
    await owner.click()
    await page.getByRole('option', { name: 'Source' }).click()
    await name.fill('Mobile')
    await recall.click()
    await save.click()
    await editor.getByRole('button', { name: 'Done' }).click()
    const [created]: ApiKey[] = await api('/api-keys?project_id=' + source.id)
    const keyIn = (id: string) => api('/api-keys/' + created.id + '?project_id=' + id)
    const ask = async (model: string) =>
      (
        await context.request.post(origin + '/v1/chat/completions', {
          headers: { Authorization: 'Bearer ' + created.key },
          data: { model, messages: [{ role: 'user', content: model }] },
        })
      ).status()
    const spend = async (project: Project) => Number((await api<Project>('/projects/' + project.id)).spend?.spent)
    const history = async (project: Project) => {
      type Root = { interactions: { id: string; status: string }[] }
      const forest = await api<{ roots: Root[] }>(
        '/observations/interactions?project_id=' +
          project.id +
          '&start_at=' +
          (Date.now() - 60000) +
          '&end_at=' +
          (Date.now() + 60000),
      )
      return forest.roots.flatMap((root) =>
        root.interactions.filter((item) => item.status === 'completed').map((item) => item.id),
      )
    }
    expect(await ask('before-move')).toBe(200)
    await expect.poll(() => spend(source)).toBe(0.25)
    await expect.poll(() => history(source)).toHaveLength(1)
    const original = await history(source)
    await test.step('old project tabs and filtered key bookmarks retain allocations, access and billed history', async () => {
      const path = '/projects/' + source.id
      await page.goto(origin + path + '?view=features')
      await expect(page.getByRole('link', { name: /Web search/ })).toContainText('Disabled')
      await page.goto(origin + path + '?view=api-keys')
      await expect(page.getByRole('button', { name: 'Mobile', exact: true })).toBeVisible()
      await page.goto(origin + '/api-keys?project_id=' + source.id)
      await expect(page).toHaveURL(origin + '/admin/api-keys?project_id=' + source.id)
      await expect(page.getByRole('button', { name: 'Mobile', exact: true })).toBeVisible()
      await expect(page.getByRole('button', { name: 'Reserved', exact: true })).toHaveCount(0)
      const retained = await api<Project>(path)
      expect(retained).toMatchObject({ id: source.id, rpm_limit: 20, allow_all_models: false, model_ids: [before.id] })
      expect(Number(retained.spend_limit)).toBe(10)
      expect(Number(retained.spend?.spent)).toBe(0.25)
      expect(await api(path + '/effective-config')).toMatchObject({
        web_search: { mode: 'override', effective: { enabled: false } },
      })
      expect(await keyIn(source.id)).toMatchObject({ id: created.id, history_recall_enabled: true })
      expect(await history(source)).toEqual(original)
      await page.goto(origin + '/admin/api-keys')
    })
    await page.getByRole('button', { name: 'Mobile', exact: true }).click()
    await name.fill('Reserved')
    await save.click()
    await expect(editor).toBeHidden()
    expect(await keyIn(source.id)).toMatchObject({ name: 'Reserved', history_recall_enabled: true })
    await page
      .getByRole('row')
      .filter({ hasText: 'Source' })
      .getByRole('button', { name: 'Reserved', exact: true })
      .click()
    await owner.click()
    await page.getByRole('option', { name: 'Destination' }).click()
    await save.click()
    const move = page.getByRole('alertdialog', { name: 'Move API Key?' })
    const confirm = move.getByRole('button', { name: 'Move API Key' })
    await confirm.click()
    await expect(move.getByRole('alert')).toContainText('An API Key named Reserved already exists.')
    await expect(confirm).toBeEnabled()
    expect(await keyIn(source.id)).toMatchObject({ history_recall_enabled: true })
    await move.getByRole('button', { name: 'Cancel' }).click()
    await expect(name).toHaveValue('Reserved')
    await expect(owner).toHaveText('Destination')
    await name.fill('Moved')
    await save.click()
    await confirm.click()
    await expect(editor).toBeHidden()
    await page.reload()
    await page.getByRole('button', { name: 'Moved', exact: true }).click()
    await expect(owner).toHaveText('Destination')
    await expect(recall).not.toBeChecked()
    expect(await api('/api-keys?project_id=' + source.id)).toEqual([])
    expect(await keyIn(target.id)).toMatchObject({ history_recall_enabled: false, name: 'Moved' })
    expect(await ask('before-move')).toBe(403)
    expect(await ask('after-move')).toBe(200)
    await expect.poll(() => spend(target)).toBe(0.5)
    expect(await spend(source)).toBe(0.25)
    await expect.poll(() => history(target)).toHaveLength(1)
    expect(await history(target)).not.toEqual(original)
    expect(await history(source)).toEqual(original)
  } finally {
    provider.closeAllConnections()
    provider.close()
  }
})
