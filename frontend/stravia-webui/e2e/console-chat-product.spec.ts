import { expect, test } from '@playwright/test'
import { spawn } from 'node:child_process'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { stripVTControlCharacters } from 'node:util'
import { createServer } from 'node:http'
import { once } from 'node:events'
import { isolateUpdateCheck, productServerEnv } from './prepare-app'

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value))
    throw new Error('Expected an object at the gateway boundary')
  return value as Record<string, unknown>
}
function identifier(value: unknown): string {
  const item = record(value)
  if (typeof item.id !== 'string') throw new Error('Admin creation response omitted its identifier')
  return item.id
}

const imageBytes = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a9l8AAAAASUVORK5CYII=',
  'base64',
)
const imageData = `data:image/png;base64,${imageBytes.toString('base64')}`

// The browser, IndexedDB, admin APIs and Responses gateway are all real. Only
// the isolated local provider is synthetic; no production upstream is contacted.
test('real gateway accepts original images and persisted reasoning replay under the selected Key', async ({
  browser,
}) => {
  test.setTimeout(120_000)
  const directory = await mkdtemp(join(tmpdir(), 'stravia-console-browser-'))
  const binary =
    process.env.STRAVIA_BINARY ??
    resolve(
      import.meta.dirname,
      '../../../target/release',
      process.platform === 'win32' ? 'stravia-server.exe' : 'stravia-server',
    )
  const upstreamRequests: Record<string, unknown>[] = []
  const upstream = createServer((request, response) => {
    if (request.method === 'GET' && request.url?.endsWith('/models')) {
      response.writeHead(200, { 'content-type': 'application/json' })
      response.end(
        JSON.stringify({
          object: 'list',
          data: [{ id: 'synthetic-reasoner', object: 'model', created: 1, owned_by: 'synthetic' }],
        }),
      )
      return
    }
    if (request.method !== 'POST' || !request.url?.endsWith('/responses')) {
      response.writeHead(404)
      response.end()
      return
    }
    let body = ''
    request.on('data', (chunk) => {
      body += chunk.toString()
    })
    request.on('end', () => {
      try {
        const payload = record(JSON.parse(body))
        upstreamRequests.push(payload)
        const turn = upstreamRequests.length
        const text = turn === 1 ? 'First real gateway answer' : 'Second real gateway answer'
        const reasoning = {
          type: 'reasoning',
          id: `reason_${turn}`,
          summary: [{ type: 'summary_text', text: 'Synthetic reasoning summary' }],
          encrypted_content: 'synthetic-opaque-reasoning',
        }
        const message = {
          type: 'message',
          id: `msg_${turn}`,
          status: 'completed',
          role: 'assistant',
          content: [{ type: 'output_text', text, annotations: [] }],
        }
        const result = {
          id: `resp_console_${turn}`,
          object: 'response',
          created_at: Math.floor(Date.now() / 1000),
          status: 'completed',
          model: 'synthetic-reasoner',
          output: [reasoning, message],
          usage: {
            input_tokens: 17,
            output_tokens: 9,
            total_tokens: 26,
            input_tokens_details: { cached_tokens: 5 },
            output_tokens_details: { reasoning_tokens: 3 },
          },
          error: null,
          incomplete_details: null,
          tools: [],
          tool_choice: 'auto',
          parallel_tool_calls: true,
          store: false,
          completed_at: Math.floor(Date.now() / 1000),
          previous_response_id: null,
          instructions: null,
          truncation: 'disabled',
          text: { format: { type: 'text' }, verbosity: 'medium' },
          top_p: 1,
          presence_penalty: 0,
          frequency_penalty: 0,
          top_logprobs: 0,
          temperature: 1,
          reasoning: { effort: null, summary: 'auto' },
          max_output_tokens: null,
          max_tool_calls: null,
          background: false,
          service_tier: 'auto',
          metadata: {},
          safety_identifier: null,
          prompt_cache_key: null,
        }
        const events: Array<Record<string, unknown>> = [
          {
            type: 'response.created',
            response: { ...result, status: 'in_progress', completed_at: null, output: [], usage: null },
          },
        ]
        events.push({ type: 'response.output_item.added', output_index: 0, item: { ...reasoning, summary: [] } })
        events.push({
          type: 'response.reasoning_summary_part.added',
          output_index: 0,
          item_id: reasoning.id,
          summary_index: 0,
          part: { type: 'summary_text', text: '' },
        })
        events.push({
          type: 'response.reasoning_summary_text.delta',
          output_index: 0,
          item_id: reasoning.id,
          summary_index: 0,
          delta: 'Synthetic reasoning summary',
        })
        events.push({
          type: 'response.reasoning_summary_text.done',
          output_index: 0,
          item_id: reasoning.id,
          summary_index: 0,
          text: 'Synthetic reasoning summary',
        })
        events.push({
          type: 'response.reasoning_summary_part.done',
          output_index: 0,
          item_id: reasoning.id,
          summary_index: 0,
          part: reasoning.summary[0],
        })
        events.push({ type: 'response.output_item.done', output_index: 0, item: reasoning })
        events.push({
          type: 'response.output_item.added',
          output_index: 1,
          item: { ...message, status: 'in_progress', content: [] },
        })
        events.push({
          type: 'response.content_part.added',
          output_index: 1,
          content_index: 0,
          item_id: message.id,
          part: { type: 'output_text', text: '', annotations: [] },
        })
        events.push({
          type: 'response.output_text.delta',
          output_index: 1,
          content_index: 0,
          item_id: message.id,
          delta: text,
        })
        events.push({ type: 'response.output_text.done', output_index: 1, content_index: 0, item_id: message.id, text })
        events.push({
          type: 'response.content_part.done',
          output_index: 1,
          content_index: 0,
          item_id: message.id,
          part: message.content[0],
        })
        events.push({ type: 'response.output_item.done', output_index: 1, item: message })
        events.push({ type: 'response.completed', response: result })
        response.writeHead(200, { 'content-type': 'text/event-stream' })
        response.end(
          events
            .map(
              (event, sequence_number) =>
                `event: ${String(event.type)}\ndata: ${JSON.stringify({ ...event, sequence_number })}\n\n`,
            )
            .join(''),
        )
      } catch (error) {
        response.writeHead(500, { 'content-type': 'application/json' })
        response.end(JSON.stringify({ error: { message: String(error) } }))
      }
    })
  })
  upstream.listen(0, '127.0.0.1')
  await once(upstream, 'listening')
  const server = spawn(binary, ['--host', '127.0.0.1', '--port', '0', '--data-dir', directory], {
    cwd: directory,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: productServerEnv(),
  })
  const closed = new Promise<void>((resolve) => server.once('close', () => resolve()))
  const ready = new Promise<{ origin: string; token: string }>((resolve, reject) => {
    let logs = ''
    const timeout = setTimeout(() => reject(new Error(`Isolated server readiness timed out: ${logs}`)), 45_000)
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
  const context = await browser.newContext()
  try {
    const { origin, token } = await ready
    await isolateUpdateCheck(context)
    await context.addInitScript(() => {
      localStorage.setItem('stravia-locale', 'en-US')
      localStorage.setItem('stravia-sidebar-state', 'expanded')
    })
    const page = await context.newPage()
    await page.goto(`${origin}/setup`)
    const api = async (path: string, method = 'GET', body?: unknown): Promise<unknown> => {
      const response = await context.request.fetch(`${origin}/api/v1${path}`, {
        method,
        headers: { 'content-type': 'application/json', 'x-stravia-csrf': '1', origin },
        data: body,
      })
      if (!response.ok()) throw new Error(`${method} ${path}: ${response.status()} ${await response.text()}`)
      return response.status() === 204 ? undefined : record(await response.json()).data
    }
    await api('/setup/claim', 'POST', { token })
    await api('/setup/complete', 'POST', {
      database: { backend: 'sqlite' },
      username: 'admin',
      password: 'isolated console password',
      client_base_url: origin,
    })
    await page.goto(`${origin}/login`)
    await page.locator('#admin-username').fill('admin')
    await page.locator('input[autocomplete="current-password"]').fill('isolated console password')
    await page.locator('button[type="submit"]').click()
    await expect(page).toHaveURL(`${origin}/projects/default`)
    const address = upstream.address()
    if (!address || typeof address === 'string') throw new Error('Local Responses provider has no TCP address')
    const serviceId = identifier(
      await api('/providers', 'POST', {
        name: 'isolated Responses provider',
        source: {
          type: 'custom',
          vendor: 'custom',
          channel: 'default',
          protocol: 'open-responses',
          base_url: `http://127.0.0.1:${address.port}`,
        },
        credential: { type: 'api_key', value: 'synthetic-only' },
        vendor_options: {},
      }),
    )
    await api(`/providers/${serviceId}/models`, 'POST', {
      model_id: 'synthetic-reasoner',
      metadata: { name: 'Synthetic reasoner', modalities: { input: ['text', 'image'], output: ['text'] } },
    })
    const modelId = identifier(
      await api('/models', 'POST', {
        model_id: 'browser-reasoner',
        purpose: 'inference',
        display_name: 'Browser reasoner',
        targets: [{ backend_kind: 'provider', provider_id: serviceId, model: 'synthetic-reasoner' }],
      }),
    )
    const projectId = identifier(
      await api('/projects', 'POST', { name: 'Console ownership', allow_all_models: false, model_ids: [modelId] }),
    )
    const selectedKeyId = identifier(
      await api('/api-keys', 'POST', { name: 'Selected console ownership', project_id: projectId }),
    )
    const otherKeyId = identifier(
      await api('/api-keys', 'POST', { name: 'Unselected ownership', project_id: projectId }),
    )
    const chatPath = origin + '/projects/' + projectId + '/chat'
    await page.goto(chatPath)
    await page.getByRole('combobox', { name: 'API Key', exact: true }).click()
    await page.getByRole('option', { name: 'Selected console ownership', exact: true }).click()
    await page
      .locator('input[type=file]')
      .setInputFiles({ name: 'real-screenshot.png', mimeType: 'image/png', buffer: imageBytes })
    await page.getByRole('textbox', { name: 'Message', exact: true }).fill('First real question')
    const firstResponse = page.waitForResponse((response) => new URL(response.url()).pathname === '/v1/responses')
    await page.getByRole('button', { name: 'Send', exact: true }).click()
    const received = await firstResponse
    const firstWire = await received.text()
    expect(received.status(), received.status() === 200 ? undefined : firstWire).toBe(200)
    await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('First real gateway answer')
    await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Input: 12 tokens')
    await expect(page.getByRole('article', { name: 'Assistant response' })).not.toContainText(
      'synthetic-opaque-reasoning',
    )
    await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0)
    const terminal = firstWire
      .split('\n')
      .filter((line) => line.startsWith('data:') && line.slice(5).trim() !== '[DONE]')
      .map((line) => record(JSON.parse(line.slice(5))))
      .find((event) => event.type === 'response.completed')
    if (!terminal) throw new Error('Gateway omitted the completed response event')
    expect(record(record(terminal.response).usage).input_tokens).toBe(17)
    const firstOutput = record(terminal.response).output
    if (!Array.isArray(firstOutput)) throw new Error('Gateway completed response omitted output items')
    expect(firstOutput.some((item) => record(item).type === 'reasoning')).toBe(true)
    const firstUser = {
      role: 'user',
      content: [
        { type: 'input_text', text: 'First real question' },
        { type: 'input_image', image_url: imageData },
      ],
    }
    const upstreamInput = upstreamRequests[0].input
    expect(JSON.stringify(upstreamInput)).toContain(imageData)
    await page.reload()
    const secondRequest = page.waitForRequest((request) => new URL(request.url()).pathname === '/v1/responses')
    await page.getByRole('textbox', { name: 'Message', exact: true }).fill('Second real question')
    await page.getByRole('button', { name: 'Send', exact: true }).click()
    const replay = record((await secondRequest).postDataJSON())
    expect(replay.input).toEqual([firstUser, ...firstOutput, { role: 'user', content: 'Second real question' }])
    expect(replay).not.toHaveProperty('previous_response_id')
    await expect(page.getByRole('article', { name: 'Assistant response' }).last()).toContainText(
      'Second real gateway answer',
    )
    await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0)
    expect(upstreamRequests).toHaveLength(2)
    const secondUpstream = upstreamRequests[1]
    // Core 可以为同一 Principal/目标将完整回放转换为原生 response 续接。
    if (secondUpstream.previous_response_id) expect(secondUpstream.previous_response_id).toBe('resp_console_1')
    else {
      expect(JSON.stringify(secondUpstream.input)).toContain('synthetic-opaque-reasoning')
      expect(JSON.stringify(secondUpstream.input)).toContain('First real question')
    }
    expect(JSON.stringify(secondUpstream.input)).toContain('Second real question')
    const query = `start_at=${Date.now() - 60_000}&end_at=${Date.now() + 60_000}&limit=30&model=${modelId}`
    await expect
      .poll(async () => {
        const forest = record(await api(`/observations/interactions?${query}&api_key=${selectedKeyId}`))
        if (!Array.isArray(forest.roots)) throw new Error('Observation forest omitted roots')
        const interactions = forest.roots
          .flatMap((root) => {
            const interactions = record(root).interactions
            if (!Array.isArray(interactions)) throw new Error('Observation root omitted interactions')
            return interactions
          })
          .map(record)
        // A new User input normally starts a new Interaction; an exact replay
        // sent within the rapid-continuation window may instead share one.
        // Verify both delivered answers and their accounting independently of
        // the browser reload's incidental timing relative to that boundary.
        // 摘要只引用最新一个可见块；两轮共用一个 Interaction 时，完整可见输出只在详情的 output_text 里。
        const outputText = async (item: Record<string, unknown>): Promise<string> => {
          if (typeof item.id !== 'string') throw new Error('Observation interaction omitted id')
          const detail = record(await api(`/observations/interactions/${item.id}`))
          if (typeof detail.output_text !== 'string') throw new Error('Observation detail omitted output_text')
          return detail.output_text
        }
        const answered = await Promise.all(
          interactions
            .filter((item) => item.status === 'completed')
            .map(async (item) => ({ item, tail: await outputText(item) })),
        )
        const completed = answered
          .filter(
            ({ tail }) => tail.includes('First real gateway answer') || tail.includes('Second real gateway answer'),
          )
          .map(({ item }) => item)
        const tails = answered.map(({ tail }) => tail)
        if (
          !tails.some((tail) => tail.includes('First real gateway answer')) ||
          !tails.some((tail) => tail.includes('Second real gateway answer'))
        )
          return null
        const total = { attempts: 0, inputTokens: 0, outputTokens: 0 }
        for (const item of completed) {
          const usage = record(item.usage)
          const attempts = record(usage.coverage).attempt_count
          const inputTokens = usage.input_tokens
          const outputTokens = usage.output_tokens
          if (typeof attempts !== 'number' || typeof inputTokens !== 'number' || typeof outputTokens !== 'number') {
            return null
          }
          total.attempts += attempts
          total.inputTokens += inputTokens
          total.outputTokens += outputTokens
        }
        return total
      })
      .toEqual({ attempts: 2, inputTokens: 24, outputTokens: 18 })
    const otherForest = record(await api(`/observations/interactions?${query}&api_key=${otherKeyId}`))
    expect(otherForest.roots).toEqual([])

    // Keep one consumed conversation after deleting another so clear-all also
    // proves removal of real local history, rather than an already empty list.
    await page.getByRole('button', { name: 'New conversation', exact: true }).click()
    await page.getByRole('textbox', { name: 'Message', exact: true }).fill('Conversation to delete locally')
    await page.getByRole('button', { name: 'Send', exact: true }).click()
    await expect(page.getByRole('article', { name: 'Assistant response' })).toContainText('Second real gateway answer')
    await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0)
    const statsEnd = Math.floor(Date.now() / 900_000) * 900_000 + 900_000
    const statsQuery = `start_at=${statsEnd - 86_400_000}&end_at=${statsEnd}`
    const expectedUsage = {
      total_requests: 3,
      terminal_request_count: 3,
      failed_request_count: 0,
      upstream_request_count: 3,
      upstream_error_count: 0,
      total_input_tokens: 36,
      total_output_tokens: 27,
      total_cache_read_tokens: 15,
      total_reasoning_tokens: 9,
    }
    await expect
      .poll(async () => {
        const stats = record(await api(`/stats/overview?${statsQuery}`))
        return Object.fromEntries(Object.keys(expectedUsage).map((key) => [key, stats[key]]))
      })
      .toEqual(expectedUsage)
    const baseline = await api(`/stats/overview?${statsQuery}`)
    await page.getByRole('main').getByRole('button', { name: 'Conversation actions', exact: true }).click()
    await page.getByRole('menuitem', { name: 'Delete', exact: true }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Delete', exact: true }).click()
    await expect(page.getByRole('article', { name: 'Your message' })).toHaveCount(0)
    expect(await api(`/stats/overview?${statsQuery}`)).toEqual(baseline)
    await api(`/api-keys/${selectedKeyId}/rebind`, 'POST', { project_id: 'default' })
    await page.goto(origin + '/projects/default/chat?view=history')
    await expect(page.getByRole('main').getByRole('link', { name: 'Start new conversation' })).toBeVisible()
    await expect(page.getByText('First real question')).toHaveCount(0)
    await page.goto(chatPath + '?view=history')
    await page.getByRole('main').getByRole('link', { name: 'First real question', exact: true }).click()
    await expect(page.getByRole('article', { name: 'Assistant response' }).last()).toContainText(
      'Second real gateway answer',
    )
    await expect(page.getByRole('textbox', { name: 'Message', exact: true })).toHaveCount(0)
    await expect(page.getByText('Read-only', { exact: true })).toBeVisible()
    await page.goto(chatPath + '?view=history')
    await expect(page.getByRole('main').getByRole('link', { name: 'First real question', exact: true })).toBeVisible()
    await page.getByRole('main').getByRole('button', { name: 'More actions', exact: true }).click()
    await page.getByRole('menuitem', { name: 'Clear all conversations', exact: true }).click()
    await page.getByRole('alertdialog').getByRole('button', { name: 'Clear all conversations', exact: true }).click()
    // 清空在 IndexedDB 事务提交后才关闭确认框；重载必须等提交完成，否则会读到旧列表。
    await expect(page.getByRole('alertdialog')).toBeHidden()
    await page.reload()
    await expect(
      page.getByRole('main').getByRole('link', { name: 'Start new conversation', exact: true }),
    ).toBeVisible()
    await expect(page.getByRole('main').getByRole('link', { name: 'First real question', exact: true })).toHaveCount(0)
    expect(await api(`/stats/overview?${statsQuery}`)).toEqual(baseline)

    await test.step('disabling a project blocks new requests from its keys without changing the model scope', async () => {
      const key = record(await api('/api-keys', 'POST', { name: 'Admission probe', project_id: projectId }))
      if (typeof key.key !== 'string') throw new Error('Admission probe key not returned')
      await page.goto(`${origin}/admin/projects`)
      const actions = page.getByRole('button', { name: 'More actions for Console ownership' })
      await actions.click()
      await page.getByRole('menuitem', { name: 'Disable project' }).click()
      const row = page.getByRole('row').filter({ has: actions })
      await expect(row).toContainText('Disabled')
      await page.reload()
      await expect(row).toContainText('Disabled')
      const rejected = await context.request.post(`${origin}/v1/responses`, {
        headers: { authorization: `Bearer ${key.key}` },
        data: { model: 'browser-reasoner', input: 'Admission probe' },
      })
      expect(rejected.status()).toBe(403)
      expect(await rejected.json()).toMatchObject({ error: { code: 'permission_denied', message: 'project disabled' } })
      await actions.click()
      await page.getByRole('menuitem', { name: 'Enable project' }).click()
      await expect(row).toContainText('Enabled')
      await page.reload()
      await expect(row).toContainText('Enabled')
      expect(await api(`/projects/${projectId}`)).toMatchObject({ allow_all_models: false, model_ids: [modelId] })
    })
    await test.step('create, enter and delete an empty project without affecting other workspaces', async () => {
      await page.getByRole('button', { name: 'Create project', exact: true }).click()
      const sheet = page.getByRole('dialog')
      await sheet.getByRole('textbox', { name: 'Name', exact: true }).fill('Disposable')
      await sheet.getByRole('button', { name: 'Create project', exact: true }).click()
      await expect(page).toHaveURL(/\/projects\/[^/]+$/)
      const workspace = page.url()
      await expect(page.getByRole('button', { name: 'Switch project: Disposable' })).toBeVisible()
      await page.goto(`${origin}/admin/projects`)
      const actions = page.getByRole('button', { name: 'More actions for Disposable' })
      await actions.click()
      await page.getByRole('menuitem', { name: 'Delete project' }).click()
      const dialog = page.getByRole('alertdialog')
      await expect(dialog).toContainText('permanently removes its workspace')
      const remove = dialog.getByRole('button', { name: 'Delete project' })
      await dialog.getByRole('textbox').fill('Console ownership')
      await expect(remove).toBeDisabled()
      await dialog.getByRole('textbox').fill('Disposable')
      await remove.click()
      await expect(page.getByText('Project deleted', { exact: true })).toBeVisible()
      await expect(actions).toHaveCount(0)
      await page.goto(workspace)
      await expect(page.getByText(/This project is no longer accessible/)).toBeVisible()
      await expect(page.getByRole('link', { name: 'Console ownership', exact: true })).toBeVisible()
      await expect(page.getByText('Disposable', { exact: true })).toHaveCount(0)
    })
    await test.step('allocation distinguishes an empty model list from unrestricted access and enforces project disablement', async () => {
      const key = record(await api('/api-keys', 'POST', { name: 'Allocation probe', project_id: projectId }))
      if (typeof key.key !== 'string') throw new Error('Allocation probe key not returned')
      const headers = { authorization: 'Bearer ' + key.key }
      const probe = () =>
        context.request.post(origin + '/v1/responses', {
          headers,
          data: { model: 'browser-reasoner', input: 'Allocation probe' },
        })
      const directory = '/projects/' + projectId + '/models'
      const otherModels = await api('/projects/default/models')
      await page.goto(origin + '/admin/projects/' + projectId)
      const saveAndReload = async () => {
        await page.getByRole('button', { name: 'Save', exact: true }).click()
        await expect(page.getByText('Project saved', { exact: true })).toBeVisible()
        await page.reload()
      }
      await page.getByRole('combobox', { name: 'Select allowed models' }).click()
      await page.getByText('Browser reasoner', { exact: true }).click()
      await page.keyboard.press('Escape')
      await saveAndReload()
      await expect(page.getByText('No models allowed', { exact: true })).toBeVisible()
      expect(await api(directory)).toEqual([])
      const denied = await probe()
      expect(denied.status()).toBe(403)
      expect(await denied.json()).toMatchObject({
        error: { code: 'permission_denied', message: 'api key not allowed for this model' },
      })
      const allowAll = page.getByRole('switch', { name: 'Allow all models' })
      await allowAll.click()
      await saveAndReload()
      await expect(allowAll).toBeChecked()
      await expect(page.locator('#project-expires')).toHaveCount(0)
      expect(await api(directory)).toContainEqual(expect.objectContaining({ model_id: 'browser-reasoner' }))
      await api('/projects/' + projectId, 'PATCH', { is_enabled: false })
      const disabled = await probe()
      expect(disabled.status()).toBe(403)
      expect(await disabled.json()).toMatchObject({ error: { code: 'permission_denied', message: 'project disabled' } })
      expect(await api('/projects/default/models')).toEqual(otherModels)
    })
  } finally {
    try {
      await context.close()
    } finally {
      try {
        upstream.closeAllConnections()
        if (upstream.listening)
          await new Promise<void>((resolve, reject) => upstream.close((error) => (error ? reject(error) : resolve())))
      } finally {
        if (server.exitCode === null) server.kill()
        await closed
        await rm(directory, { recursive: true, force: true })
      }
    }
  }
})
